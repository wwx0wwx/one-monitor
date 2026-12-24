//! SQLite storage. A single writer connection behind a mutex: at a handful of
//! nodes reporting every few seconds, every statement here is sub-millisecond.
//! Reads go through a small pool of further connections: in WAL mode they run
//! beside the writer without blocking it, so a dashboard chart no longer holds
//! up the agents' reports (the single-connection design this grew out of did).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use anyhow::{Context, Result};
use chrono::{Datelike, Local, NaiveDate, Utc};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::info;

/// A string an agent reported, cut down to what may be shown. Control
/// characters break the panel's rows, and the characters markup is made of are
/// dropped because the value reaches a theme from a machine nobody has vouched
/// for: a theme that sets it as HTML would otherwise run a node's script in the
/// hub's origin, beside the administrator's session. No real OS name, kernel,
/// CPU model or host name contains any of them. `chars()` rather than bytes, so
/// the cut falls on a character boundary.
pub fn reported_text(raw: &str, max: usize) -> String {
    raw.chars().filter(|c| !c.is_control() && !matches!(c, '<' | '>' | '"' | '\'')).take(max).collect()
}

/// How many read connections the pool holds. Chart windows are the widest
/// queries the panel makes; four keep several of them from queueing behind one
/// another, without spending a per-connection page cache on more.
const READERS: usize = 4;

/// In-memory traffic row for one node, mirroring `traffic` + `node.traffic_reset_day`.
#[derive(Clone, Debug)]
struct TrafficRow {
    boot_id: String,
    last_rx: i64,
    last_tx: i64,
    total_rx: i64,
    total_tx: i64,
    month_rx: i64,
    month_tx: i64,
    month_start: String,
    day_rx: i64,
    day_tx: i64,
    day_start: String,
    reset_day: u32,
    dirty: bool,
}

#[derive(Clone, Debug)]
struct MetricSample {
    node_id: i64,
    ts: i64,
    cpu: f64,
    mem_used: i64,
    swap_used: i64,
    disk_used: i64,
    net_rx: i64,
    net_tx: i64,
    tcp: i64,
    udp: i64,
    procs: i64,
}

#[derive(Clone, Copy, Debug)]
struct PingSample {
    node_id: i64,
    task_id: i64,
    ts: i64,
    latency: i64,
}

/// Coalesces high-frequency telemetry writes (`traffic`, `last_seen`, `metric`,
/// `ping_record`) in memory so hot agent reports touch zero SQLite locks and
/// disk writes land in periodic single transactions.
///
/// Lock order across `Db`: `flush_lock` -> `write` -> `telemetry`. Never inverted.
#[derive(Default)]
struct TelemetryBuffer {
    traffic: HashMap<i64, TrafficRow>,
    seen: HashMap<i64, i64>,
    metrics: HashMap<i64, Vec<MetricSample>>,
    metric_count: usize,
    pings: HashMap<i64, Vec<PingSample>>,
    ping_count: usize,
    /// Cached active `(node_id, task_id)` pairs so `insert_ping` validates in O(1).
    active_ping_pairs: Option<HashSet<(i64, i64)>>,
}

/// Emergency backstop: if a burst (or a tight test loop) buffers this many rows
/// before the background flusher ticks, trigger an immediate flush so RAM stays
/// strictly bounded.
const MAX_BUFFERED_METRICS: usize = 8_000;
const MAX_BUFFERED_PINGS: usize = 20_000;

pub struct Db {
    write: Mutex<Connection>,
    /// The pool, absent for a private `:memory:` database where a second
    /// connection would see no tables at all.
    readers: Option<Vec<Mutex<Connection>>>,
    /// Round-robin cursor over the pool. Wrapping is harmless: it only picks
    /// which connection the next read takes.
    cursor: AtomicUsize,
    /// Serializes telemetry buffer flushes against history chart reads (`metrics`
    /// and `ping_records`) so the boundary between flushed SQLite rows and
    /// in-memory pending rows is atomic with zero double-counting or gaps.
    flush_lock: RwLock<()>,
    telemetry: Mutex<TelemetryBuffer>,
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
-- 8 MiB of page cache. The whole working set of a few hundred nodes fits, so
-- the read paths stop going back to the filesystem.
PRAGMA cache_size = -8192;
-- Without these the WAL grows to whatever the busiest minute needed and never
-- gives the space back: a hub is a long-running process on a small VPS.
-- 1024 pages (~4 MiB) aligns with batched telemetry flushes without churning
-- checkpoints mid-transaction.
PRAGMA wal_autocheckpoint = 1024;
PRAGMA journal_size_limit = 4194304;

CREATE TABLE IF NOT EXISTS setting (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS node (
  id            INTEGER PRIMARY KEY,
  name          TEXT    NOT NULL,
  -- The agent's credential, in the clear: the panel shows a node's install
  -- command whenever it is asked, so it has to be able to read it back.
  token         TEXT    NOT NULL UNIQUE,
  sort          INTEGER NOT NULL DEFAULT 0,
  public        INTEGER NOT NULL DEFAULT 0,
  price         REAL    NOT NULL DEFAULT 0,
  currency      TEXT    NOT NULL DEFAULT 'USD',
  billing_cycle TEXT    NOT NULL DEFAULT 'monthly',
  expires_at    TEXT,
  remark        TEXT    NOT NULL DEFAULT '',
  traffic_limit INTEGER NOT NULL DEFAULT 0,
  traffic_mode  TEXT    NOT NULL DEFAULT 'sum',
  traffic_reset_day INTEGER NOT NULL DEFAULT 1,
  hostname TEXT NOT NULL DEFAULT '', os TEXT NOT NULL DEFAULT '',
  kernel   TEXT NOT NULL DEFAULT '', arch TEXT NOT NULL DEFAULT '',
  virt     TEXT NOT NULL DEFAULT '', cpu_name TEXT NOT NULL DEFAULT '',
  cpu_cores INTEGER NOT NULL DEFAULT 0, mem_total INTEGER NOT NULL DEFAULT 0,
  swap_total INTEGER NOT NULL DEFAULT 0, disk_total INTEGER NOT NULL DEFAULT 0,
  agent_version TEXT NOT NULL DEFAULT '', ip TEXT NOT NULL DEFAULT '',
  ipv4 TEXT NOT NULL DEFAULT '', ipv6 TEXT NOT NULL DEFAULT '',
  -- ISO 3166-1 alpha-2, looked up from `ip` once per address. Empty until the
  -- lookup answers, and empty is what a node whose country nobody could tell
  -- stays: the public page just leaves the badge off.
  country TEXT NOT NULL DEFAULT '',
  -- Survives the disconnection it describes, unlike the in-memory live entry:
  -- an offline node's page is exactly where "since when" is worth reading.
  last_seen INTEGER NOT NULL DEFAULT 0,
  -- Opt-in, as the operator decides which machines are worth an alert.
  notify INTEGER NOT NULL DEFAULT 0,
  -- Renewal is per machine like the alert it can trigger: only a node opted in
  -- here has its expiry date rolled forward while it keeps reporting.
  auto_renew INTEGER NOT NULL DEFAULT 0,
  -- `last_seen` as of the offline alert, zero while none is outstanding. Stored
  -- rather than held in memory so that a hub restart neither repeats the alert
  -- nor loses the recovery that pairs with it.
  down_since INTEGER NOT NULL DEFAULT 0,
  -- Semicolon-separated badges the public page shows on the card, komari style:
  -- "dedicated;16v;32g;16T". Operator-supplied and public by intent.
  tag TEXT NOT NULL DEFAULT '',
  -- Filter dimension for the panel and the public page. Named `node_group`
  -- because `group` is reserved in SQL. Empty means no group.
  node_group TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL
);

-- Monotonic byte counters that survive both agent reboots and hub restarts.
CREATE TABLE IF NOT EXISTS traffic (
  node_id  INTEGER PRIMARY KEY REFERENCES node(id) ON DELETE CASCADE,
  boot_id  TEXT    NOT NULL DEFAULT '',
  last_rx  INTEGER NOT NULL DEFAULT 0,
  last_tx  INTEGER NOT NULL DEFAULT 0,
  total_rx INTEGER NOT NULL DEFAULT 0,
  total_tx INTEGER NOT NULL DEFAULT 0,
  month_rx INTEGER NOT NULL DEFAULT 0,
  month_tx INTEGER NOT NULL DEFAULT 0,
  month_start TEXT NOT NULL DEFAULT '',
  day_rx INTEGER NOT NULL DEFAULT 0,
  day_tx INTEGER NOT NULL DEFAULT 0,
  day_start TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS metric (
  node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
  ts      INTEGER NOT NULL,
  cpu REAL NOT NULL,
  mem_used INTEGER NOT NULL, swap_used INTEGER NOT NULL, disk_used INTEGER NOT NULL,
  net_rx INTEGER NOT NULL, net_tx INTEGER NOT NULL,
  tcp INTEGER NOT NULL, udp INTEGER NOT NULL, procs INTEGER NOT NULL,
  PRIMARY KEY (node_id, ts)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS ping_task (
  id       INTEGER PRIMARY KEY,
  name     TEXT    NOT NULL,
  target   TEXT    NOT NULL,
  interval INTEGER NOT NULL DEFAULT 60,
  retired_at INTEGER NOT NULL DEFAULT 0,
  successor INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS ping_node (
  task_id INTEGER NOT NULL REFERENCES ping_task(id) ON DELETE CASCADE,
  node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
  PRIMARY KEY (task_id, node_id)
);

-- Key order follows the only query there is: one node, one time window,
-- every probe. With task_id ahead of ts SQLite can seek to the node and no
-- further, then scans every record it ever kept -- see the migration in open().
CREATE TABLE IF NOT EXISTS ping_record (
  node_id INTEGER NOT NULL, task_id INTEGER NOT NULL,
  ts INTEGER NOT NULL, latency INTEGER NOT NULL,
  PRIMARY KEY (node_id, ts, task_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS session (
  token_hash TEXT    PRIMARY KEY,
  -- The address the sign-in came from, shown beside the session so the
  -- operator can tell their own logins from someone else's. Empty on sessions
  -- issued before the column existed, and on a hub whose proxy header the
  -- deployment does not trust.
  ip         TEXT    NOT NULL DEFAULT '',
  expires_at INTEGER NOT NULL
);
"#;

/// Schema revision this build expects, stamped into `PRAGMA user_version`.
/// Increment it and add a `migrate_to_N` when the schema changes under a
/// database already in service.
const SCHEMA_VERSION: i64 = 8;

/// The earlier of two timestamps, either of which may stand for no row at all.
fn earliest(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    }
}

/// Adds a column older databases lack. A duplicate column indicates the
/// migration has already run; every other error must propagate.
fn add_column(conn: &Connection, table: &str, column: &str) -> Result<()> {
    match conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column}"), []) {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().contains("duplicate column name") => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// True when `table`'s stored DDL contains `needle`, which is how a migration
/// determines the shape of the database it inherited.
fn schema_mentions(conn: &Connection, table: &str, needle: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name=?1 AND sql LIKE ?2",
        params![table, format!("%{needle}%")],
        |r| r.get::<_, i64>(0),
    )? > 0)
}

/// One table's column names. `table` is always a [`TABLES`] entry rather than
/// caller-supplied, which is why it can be formatted into the pragma.
fn columns_of(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map([], |r| r.get::<_, String>(1))?;
    Ok(names.collect::<Result<_, _>>()?)
}

/// Everything accumulated before a version was recorded. Runs once, on a
/// database predating the stamp.
fn migrate_to_1(conn: &Connection) -> Result<()> {
    for column in [
        "day_rx INTEGER NOT NULL DEFAULT 0",
        "day_tx INTEGER NOT NULL DEFAULT 0",
        "day_start TEXT NOT NULL DEFAULT ''",
    ] {
        add_column(conn, "traffic", column)?;
    }
    for column in [
        "ipv4 TEXT NOT NULL DEFAULT ''",
        "ipv6 TEXT NOT NULL DEFAULT ''",
        "last_seen INTEGER NOT NULL DEFAULT 0",
    ] {
        add_column(conn, "node", column)?;
    }
    // The column held a sha256 of the token and now holds the token itself.
    // Databases predating the change retain digests no agent can present, so
    // those nodes require a new token issued from the panel.
    if schema_mentions(conn, "node", "token_hash")? {
        conn.execute("ALTER TABLE node RENAME COLUMN token_hash TO token", [])?;
        info!("renamed node.token_hash to node.token; existing nodes need a fresh token");
    }
    // Reordering a key requires rebuilding the table; CREATE TABLE IF NOT EXISTS
    // leaves an existing one untouched. The old order placed task_id between the
    // node and the timestamp, so the chart query scanned a node's entire history
    // to answer for one hour of it: 42 ms against 0.8 ms at a month of
    // retention.
    if schema_mentions(conn, "ping_record", "(node_id, task_id, ts)")? {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE ping_record_rekeyed (
               node_id INTEGER NOT NULL, task_id INTEGER NOT NULL,
               ts INTEGER NOT NULL, latency INTEGER NOT NULL,
               PRIMARY KEY (node_id, ts, task_id)
             ) WITHOUT ROWID;
             INSERT INTO ping_record_rekeyed SELECT * FROM ping_record;
             DROP TABLE ping_record;
             ALTER TABLE ping_record_rekeyed RENAME TO ping_record;
             COMMIT;",
        )?;
        info!("rebuilt ping_record on a key the latency chart can seek");
    }
    Ok(())
}

/// `metric.load1` was written on every history row and read by nothing: the card
/// draws the live `load` array from the report, and no chart draws load from
/// history. Dropping it recovers 21% of what the five unread columns cost, and
/// it is the only one the hub can lose without also losing a figure the UI
/// displays.
///
/// The column is `NOT NULL` with no default, so this migration is mandatory:
/// without it every metric insert this build makes violates the constraint.
fn migrate_to_2(conn: &Connection) -> Result<()> {
    if schema_mentions(conn, "metric", "load1")? {
        conn.execute("ALTER TABLE metric DROP COLUMN load1", [])?;
        info!("dropped metric.load1; nothing read it");
    }
    Ok(())
}

fn migrate_to_3(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "country TEXT NOT NULL DEFAULT ''")
}

fn migrate_to_4(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "notify INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "node", "down_since INTEGER NOT NULL DEFAULT 0")
}

fn migrate_to_5(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "tag TEXT NOT NULL DEFAULT ''")?;
    add_column(conn, "node", "node_group TEXT NOT NULL DEFAULT ''")
}

fn migrate_to_6(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "auto_renew INTEGER NOT NULL DEFAULT 0")
}

fn migrate_to_7(conn: &Connection) -> Result<()> {
    add_column(conn, "session", "ip TEXT NOT NULL DEFAULT ''")
}

/// Brings a database already in service up to `SCHEMA_VERSION` and stamps it.
/// `from` is its current version, so a fresh file passes `SCHEMA_VERSION` and
/// receives only the stamp.
///
/// Restoring a backup also arrives here: the copy carries its own version and
/// requires the same migrations a restart would have run.
fn migrate(conn: &Connection, from: i64) -> Result<()> {
    if from < 1 {
        migrate_to_1(conn)?;
    }
    if from < 2 {
        migrate_to_2(conn)?;
    }
    if from < 3 {
        migrate_to_3(conn)?;
    }
    if from < 4 {
        migrate_to_4(conn)?;
    }
    if from < 5 {
        migrate_to_5(conn)?;
    }
    if from < 6 {
        migrate_to_6(conn)?;
    }
    if from < 7 {
        migrate_to_7(conn)?;
    }
    if from < 8 {
        add_column(conn, "ping_task", "retired_at INTEGER NOT NULL DEFAULT 0")?;
        add_column(conn, "ping_task", "successor INTEGER NOT NULL DEFAULT 0")?;
    }
    conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    Ok(())
}

/// Legacy display keys that used to live directly in `setting` for the
/// `komari-likely` theme before theme settings moved to `theme_config:<short>`.
const LEGACY_THEME_KEYS: &[&str] = &[
    "bg_enabled",
    "bg_desktop",
    "bg_mobile",
    "bg_opacity",
    "bg_blur",
    "bg_fit",
    "bg_position",
    "card_opacity",
    "card_blur",
    "content_width",
    "logo_url",
    "cost_public",
    "show_busiest",
    "show_swap",
    "show_speed",
    "show_billing",
    "ip_capsule",
    "expiring_group",
    "region_group",
    "flags_cdn",
    "fx_api",
];

/// Packs any pre-v1.8.0 theme display keys into `theme_config:komari-likely`
/// without overwriting an existing config, then deletes the legacy keys.
/// Idempotent and zero-cost once migrated.
fn migrate_legacy_theme_settings(conn: &Connection) -> Result<()> {
    let mut legacy = serde_json::Map::new();
    for key in LEGACY_THEME_KEYS {
        if let Some(value) = conn
            .query_row("SELECT value FROM setting WHERE key=?1", [key], |r| r.get::<_, String>(0))
            .optional()?
        {
            legacy.insert((*key).to_owned(), serde_json::Value::String(value));
        }
    }
    if legacy.is_empty() {
        return Ok(());
    }
    let has_new = conn
        .query_row("SELECT 1 FROM setting WHERE key='theme_config:komari-likely'", [], |r| r.get::<_, i64>(0))
        .optional()?
        .is_some();
    if !has_new {
        conn.execute(
            "INSERT INTO setting (key, value) VALUES ('theme_config:komari-likely', ?1)",
            [serde_json::Value::Object(legacy).to_string()],
        )?;
    } else {
        tracing::warn!(
            "found {} legacy theme setting key(s) alongside existing theme_config:komari-likely; \
             keeping the newer theme_config and removing the legacy keys",
            legacy.len()
        );
    }
    for key in LEGACY_THEME_KEYS {
        conn.execute("DELETE FROM setting WHERE key=?1", [key])?;
    }
    Ok(())
}

/// Every table a backup must carry before this build will restore it.
const TABLES: [&str; 8] =
    ["setting", "node", "traffic", "metric", "ping_task", "ping_node", "ping_record", "session"];

/// The row a backup carries with a checksum of its own contents, kept in
/// `setting` because that is the one table every backup has had since the
/// first schema.
///
/// `PRAGMA integrity_check` reads a file's structure: pages linked as they
/// declare, indexes agreeing with their rows. A value changed in place leaves
/// all of that intact -- one bit flipped on the disk a backup was kept on, a
/// row edited with the sqlite3 shell -- and a restore went ahead and replaced
/// the live database with it. This is the other half: every row of every table,
/// hashed, and the hash stored beside the rows it describes. Written into the
/// copy at backup; held to at restore, before a page is copied; never kept in
/// the live database. A backup from a build before this one carries none, and
/// is taken on its structure alone, as it always was.
pub const CHECKSUM_KEY: &str = "backup_checksum";

/// Internal setting storing per-node month-end billing anchor days (`29..=31`)
/// so auto-renewal preserves e.g. Jan 31 → Feb 28 → Mar 31 → Apr 30 → May 31
/// without requiring a database schema migration.
const RENEW_ANCHORS_KEY: &str = "renew_anchor_days";

fn read_renew_anchors(conn: &Connection) -> Result<HashMap<i64, u32>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM setting WHERE key=?1", [RENEW_ANCHORS_KEY], |r| r.get(0))
        .optional()?;
    Ok(raw.and_then(|s| serde_json::from_str::<HashMap<i64, u32>>(&s).ok()).unwrap_or_default())
}

fn sync_renew_anchor(conn: &Connection, id: i64, anchor_day: Option<u32>) -> Result<()> {
    let normalized = anchor_day.filter(|&d| (29..=31).contains(&d));
    let mut anchors = read_renew_anchors(conn)?;
    let changed = match normalized {
        Some(day) => anchors.insert(id, day) != Some(day),
        None => anchors.remove(&id).is_some(),
    };
    if !changed {
        return Ok(());
    }
    if anchors.is_empty() {
        conn.execute("DELETE FROM setting WHERE key=?1", [RENEW_ANCHORS_KEY])?;
    } else {
        let encoded = serde_json::to_string(&anchors)?;
        conn.execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![RENEW_ANCHORS_KEY, encoded],
        )?;
    }
    Ok(())
}

fn expiry_anchor_day(expires_at: Option<&str>) -> Option<u32> {
    expires_at.and_then(|s| s.parse::<NaiveDate>().ok()).map(|d| d.day()).filter(|&d| d >= 29)
}

/// Every table [`content_checksum`] reads, with the order its rows are read
/// in: the primary key, so that the reading at backup and the reading at
/// restore walk the rows the same way however the pages are laid out. The same
/// eight tables as [`TABLES`]; a test holds the two together.
const CHECKSUM_ORDER: [(&str, &str); TABLES.len()] = [
    ("setting", "key"),
    ("node", "id"),
    ("traffic", "node_id"),
    ("metric", "node_id, ts"),
    ("ping_task", "id"),
    ("ping_node", "task_id, node_id"),
    ("ping_record", "node_id, ts, task_id"),
    ("session", "token_hash"),
];

/// A backup whose rows no longer hash to the checksum it was taken with.
///
/// A type of its own so that the panel can tell this refusal from every other:
/// it is the one the operator may overrule -- a damaged file can still be the
/// only copy there is -- where a file that is not a hub database at all is not
/// something to be talked out of.
#[derive(Debug)]
pub struct ChecksumMismatch;

impl std::fmt::Display for ChecksumMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the backup's contents do not match the checksum it was taken with: \
             the file has changed since it was made -- a damaged copy, or an edited one"
        )
    }
}

impl std::error::Error for ChecksumMismatch {}

#[derive(Debug)]
pub struct MissingPingTask;

impl std::fmt::Display for MissingPingTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no such ping task")
    }
}

impl std::error::Error for MissingPingTask {}

#[derive(Debug)]
pub struct DuplicateNodeName;

impl std::fmt::Display for DuplicateNodeName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "服务器名称已存在，请换一个名称")
    }
}

impl std::error::Error for DuplicateNodeName {}

/// sha256 of every row of every table but [`CHECKSUM_KEY`] itself, each value
/// tagged by its type and length and followed by a separator, so that no two
/// different contents feed the hash the same bytes.
///
/// Reads the whole file. Both callers already do, and run off the runtime.
///
/// Rows are encoded into a buffer that reaches the hash [`HASH_BUFFER`] at a
/// time. Feeding each value to the hash on its own meant four calls per value,
/// which over a database of 2.2M history rows (90 MB) cost about seven seconds
/// on each side of a backup on a two-core machine; buffered, about three and a
/// half -- beside the two the copy itself takes. The bytes hashed are the same
/// either way, so a backup taken by either build verifies on the other. What
/// remains is why the panel allows these two routes far longer than the
/// others; see the test that pins the digest below.
/// One value on its way to the hash. Through the buffer while it is small;
/// from where SQLite holds it, a piece at a time, when it is not. A backup is
/// a file the operator chose, but a hand-made one may hold a value of any
/// size, and copying it whole into the buffer first doubled what the hub kept
/// in memory for it -- against a unit file that allows 256 MiB. The bytes reach
/// the hash in the same order either way, so the checksum does not move.
fn feed(hash: &mut Sha256, buf: &mut Vec<u8>, value: &[u8]) {
    if value.len() <= HASH_BUFFER {
        buf.extend_from_slice(value);
        return;
    }
    hash.update(&*buf);
    buf.clear();
    for piece in value.chunks(HASH_BUFFER) {
        hash.update(piece);
    }
}

fn content_checksum(conn: &Connection) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buf = Vec::with_capacity(HASH_BUFFER + 16);
    for (table, order) in CHECKSUM_ORDER {
        let sql = if table == "setting" {
            format!("SELECT * FROM {table} WHERE key <> '{CHECKSUM_KEY}' ORDER BY {order}")
        } else {
            format!("SELECT * FROM {table} ORDER BY {order}")
        };
        let mut stmt = conn.prepare(&sql)?;
        let columns = stmt.column_count();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            for column in 0..columns {
                match row.get_ref(column)? {
                    ValueRef::Null => buf.push(0),
                    ValueRef::Integer(v) => {
                        buf.push(1);
                        buf.extend_from_slice(&v.to_le_bytes());
                    }
                    ValueRef::Real(v) => {
                        buf.push(2);
                        buf.extend_from_slice(&v.to_le_bytes());
                    }
                    ValueRef::Text(v) => {
                        buf.push(3);
                        buf.extend_from_slice(&(v.len() as u64).to_le_bytes());
                        feed(&mut hash, &mut buf, v);
                    }
                    ValueRef::Blob(v) => {
                        buf.push(4);
                        buf.extend_from_slice(&(v.len() as u64).to_le_bytes());
                        feed(&mut hash, &mut buf, v);
                    }
                }
                // Where one value ends, whatever either holds.
                buf.push(0xff);
            }
            if buf.len() >= HASH_BUFFER {
                hash.update(&buf);
                buf.clear();
            }
        }
    }
    hash.update(&buf);
    Ok(hex::encode(hash.finalize()))
}

/// How much of the encoded rows is gathered before it is hashed; see
/// [`content_checksum`].
const HASH_BUFFER: usize = 64 * 1024;

/// The checksum a backup records of itself, when it records one that can be
/// read: `None` for a backup from before there was one, and for a file whose
/// `setting` table has no `value` column to read it from. That is not a hub
/// backup, which the schema comparison in `examine_backup` refuses while naming
/// what it lacks -- rather than this lookup failing first on a missing column.
fn recorded_checksum(conn: &Connection) -> Result<Option<String>> {
    let columns = columns_of(conn, "setting")?;
    if !columns.contains("key") || !columns.contains("value") {
        return Ok(None);
    }
    Ok(conn.query_row("SELECT value FROM setting WHERE key=?1", [CHECKSUM_KEY], |r| r.get(0)).optional()?)
}

/// One node's stored configuration and last known facts.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Node {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub public: bool,
    #[serde(default)]
    pub sort: i64,
    #[serde(default)]
    pub price: f64,
    #[serde(default = "usd")]
    pub currency: String,
    #[serde(default = "monthly")]
    pub billing_cycle: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub remark: String,
    /// Monthly allowance in bytes; 0 means unmetered.
    #[serde(default)]
    pub traffic_limit: i64,
    /// How the allowance is counted: sum, max, up or down.
    #[serde(default = "sum")]
    pub traffic_mode: String,
    #[serde(default = "one")]
    pub traffic_reset_day: u32,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub kernel: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub virt: String,
    #[serde(default)]
    pub cpu_name: String,
    #[serde(default)]
    pub cpu_cores: i64,
    #[serde(default)]
    pub mem_total: i64,
    #[serde(default)]
    pub swap_total: i64,
    #[serde(default)]
    pub disk_total: i64,
    #[serde(default)]
    pub agent_version: String,
    #[serde(default)]
    pub ip: String,
    /// Reported by the agent from its own interfaces, unlike `ip`, which is
    /// merely the address the agent's connection originated from.
    #[serde(default)]
    pub ipv4: String,
    #[serde(default)]
    pub ipv6: String,
    /// ISO 3166-1 alpha-2 for `ip`, uppercase, or empty when unknown. Public: it
    /// appears on the status page beside the node's name.
    #[serde(default)]
    pub country: String,
    /// Unix seconds of the node's last report, written once a minute alongside
    /// the metric row. Zero for a node that has never reported.
    #[serde(default)]
    pub last_seen: i64,
    /// Whether going offline and coming back are announced. See `notify`.
    #[serde(default)]
    pub notify: bool,
    /// Whether an expiry date past due rolls forward whole billing cycles while
    /// the node keeps reporting. Off by default: renewal is the operator's call
    /// per machine, since a node that outlived its plan is as likely to deserve
    /// a new expiry date entered by hand.
    #[serde(default)]
    pub auto_renew: bool,
    #[serde(default)]
    pub down_since: i64,
    /// What the agent authenticates with. Readable so the panel can display an
    /// install command on demand; it never leaves the admin view.
    #[serde(default)]
    pub token: String,
    /// Semicolon-separated badges for the public card, e.g.
    /// "dedicated;16v;32g;16T". Public by intent.
    #[serde(default)]
    pub tag: String,
    /// Filter dimension for the panel and the public page; empty means none.
    #[serde(default, rename = "group")]
    pub node_group: String,
}

/// Omitted settings stay unchanged. An explicit null clears the expiry date.
#[derive(Deserialize, Default)]
pub struct NodePatch {
    #[serde(default)]
    pub carry_month: bool,
    pub traffic: Option<TrafficPatch>,
    pub name: Option<String>,
    pub sort: Option<i64>,
    pub public: Option<bool>,
    pub price: Option<f64>,
    pub currency: Option<String>,
    pub billing_cycle: Option<String>,
    #[serde(default, deserialize_with = "expiry_patch")]
    pub expires_at: Option<Option<String>>,
    pub remark: Option<String>,
    pub traffic_limit: Option<i64>,
    pub traffic_mode: Option<String>,
    pub traffic_reset_day: Option<u32>,
    pub notify: Option<bool>,
    pub auto_renew: Option<bool>,
    pub tag: Option<String>,
    #[serde(default, rename = "group")]
    pub node_group: Option<String>,
}

fn expiry_patch<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Deserialize, Default)]
pub struct TrafficPatch {
    pub total_rx: Option<i64>,
    pub total_tx: Option<i64>,
    pub month_rx: Option<i64>,
    pub month_tx: Option<i64>,
}

fn load_all_traffic(conn: &Connection) -> Result<HashMap<i64, TrafficRow>> {
    let mut stmt = conn.prepare(
        "SELECT t.node_id, t.boot_id, t.last_rx, t.last_tx, t.total_rx, t.total_tx,
                t.month_rx, t.month_tx, t.month_start, t.day_rx, t.day_tx, t.day_start,
                n.traffic_reset_day
         FROM traffic t JOIN node n ON n.id = t.node_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            TrafficRow {
                boot_id: r.get(1)?,
                last_rx: r.get(2)?,
                last_tx: r.get(3)?,
                total_rx: r.get(4)?,
                total_tx: r.get(5)?,
                month_rx: r.get(6)?,
                month_tx: r.get(7)?,
                month_start: r.get(8)?,
                day_rx: r.get(9)?,
                day_tx: r.get(10)?,
                day_start: r.get(11)?,
                reset_day: r.get(12)?,
                dirty: false,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
}

fn load_one_traffic(conn: &Connection, node_id: i64) -> Result<Option<TrafficRow>> {
    Ok(conn
        .prepare_cached(
            "SELECT t.boot_id, t.last_rx, t.last_tx, t.total_rx, t.total_tx,
                    t.month_rx, t.month_tx, t.month_start, t.day_rx, t.day_tx, t.day_start,
                    n.traffic_reset_day
             FROM traffic t JOIN node n ON n.id = t.node_id WHERE t.node_id=?1",
        )?
        .query_row([node_id], |r| {
            Ok(TrafficRow {
                boot_id: r.get(0)?,
                last_rx: r.get(1)?,
                last_tx: r.get(2)?,
                total_rx: r.get(3)?,
                total_tx: r.get(4)?,
                month_rx: r.get(5)?,
                month_tx: r.get(6)?,
                month_start: r.get(7)?,
                day_rx: r.get(8)?,
                day_tx: r.get(9)?,
                day_start: r.get(10)?,
                reset_day: r.get(11)?,
                dirty: false,
            })
        })
        .optional()?)
}

fn sql_i128(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<i128> {
    match row.get_ref(idx)? {
        ValueRef::Integer(i) => Ok(i128::from(i)),
        ValueRef::Real(f) => Ok(f as i128),
        ValueRef::Null => Ok(0),
        other => Err(rusqlite::Error::InvalidColumnType(idx, format!("{idx}"), other.data_type())),
    }
}
fn usd() -> String {
    "USD".into()
}
fn monthly() -> String {
    "monthly".into()
}
fn sum() -> String {
    "sum".into()
}
fn one() -> u32 {
    1
}

#[derive(Serialize, Debug, Clone, Default)]
pub struct Traffic {
    #[serde(skip)]
    pub observed: (i64, i64),
    pub total_rx: i64,
    pub total_tx: i64,
    pub month_rx: i64,
    pub month_tx: i64,
    pub month_start: String,
    pub day_rx: i64,
    pub day_tx: i64,
}

impl Traffic {
    /// Current billing-period bytes counted under `traffic_mode`.
    pub fn month_used(&self, mode: &str) -> i64 {
        match mode {
            "up" => self.month_tx,
            "down" => self.month_rx,
            "max" => self.month_rx.max(self.month_tx),
            _ => self.month_rx.saturating_add(self.month_tx),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PingTask {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    pub target: String,
    #[serde(default)]
    pub interval: i64,
    #[serde(default)]
    pub nodes: Vec<i64>,
}

/// A scheduled but unmeasured round, separate from an attempted connection.
pub const SKIPPED_PROBE: i64 = -2;

#[derive(Default, Serialize)]
pub struct ProbeStats {
    pub planned: i64,
    pub measured: i64,
    pub failed: i64,
    pub skipped: i64,
    pub sum_ms: f64,
}

type PingHistory = (Vec<serde_json::Value>, serde_json::Value, HashMap<i64, ProbeStats>);

/// Restricts the database to its owner.
///
/// It is the credential store: node tokens in the clear, the GitHub client
/// secret, the password hash. SQLite creates it under the umask, which at a
/// default 022 is world-readable, and the WAL and shm files hold the same rows.
///
/// Best effort: a filesystem without Unix modes still works.
fn restrict(path: &str) {
    for file in [path.to_owned(), format!("{path}-wal"), format!("{path}-shm")] {
        own_only(&file);
    }
}

/// One file, owner-only.
fn own_only(file: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
    }
}

/// A new, empty file only its owner may read or write.
fn create_private(file: &str) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(file)?;
    Ok(())
}

/// The `main` database's path as SQLite reports it, empty for `:memory:`.
/// Queried rather than cached so there is a single answer to which file is
/// open.
fn main_file(conn: &Connection) -> String {
    conn.query_row("PRAGMA database_list", [], |r| r.get(2)).unwrap_or_default()
}

fn bytes_of(file: &str) -> i64 {
    std::fs::metadata(file).map(|m| m.len() as i64).unwrap_or(0)
}

/// One pooled read connection: the same tuning the writer carries, so a reader
/// that meets a checkpoint waits out the busy timeout rather than failing, and
/// keeps its own page cache of the rows the charts revisit.
fn reader(path: &str) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA cache_size = -8192;",
    )?;
    Ok(conn)
}

/// Bytes the database occupies. The WAL is included: committed rows remain there
/// until a checkpoint folds them into the main file, so the two together are what
/// an operator sees on disk.
fn on_disk(file: &str) -> i64 {
    bytes_of(file) + bytes_of(&format!("{file}-wal"))
}

/// The rows behind the latency chart: one node's probe results over a window,
/// bucketed and in time order. Everything the chart draws is folded out of them
/// in [`close_bucket`].
///
/// The key is `(node_id, ts, task_id)`, so this is a seek and the rows emerge
/// sorted without a sorter, which is what allows the fold to hold one bucket at
/// a time. Asking SQLite for the summary instead cost three sorts of the whole
/// window -- two window passes and a GROUP BY -- against this single scan: on a
/// week of four probes, 284 ms against 54 ms, all of it holding the connection
/// the agents write through.
///
/// A constant because the query plan is asserted against it in
/// `rekeying_ping_record_keeps_the_rows_and_lets_the_chart_query_seek`.
const PING_ROWS: &str = "SELECT ts/?3, task_id, latency FROM ping_record
     WHERE node_id=?1 AND ts>=?2
           AND task_id IN (SELECT task_id FROM ping_node WHERE node_id=?1)
     ORDER BY ts";

impl Db {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        // Queried before CREATE TABLE runs: a file with no tables receives the
        // current schema directly rather than the history of how it was reached.
        let fresh = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table'", [], |r| r.get::<_, i64>(0))?
            == 0;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(version <= SCHEMA_VERSION, "database schema {version} is newer than this hub");
        conn.execute_batch(SCHEMA)?;
        restrict(path);
        migrate(&conn, if fresh { SCHEMA_VERSION } else { version })?;
        migrate_legacy_theme_settings(&conn)?;
        // The retention window was one setting until it split in two. Both
        // halves start from the old value so an upgrade keeps the window the
        // operator chose; a fresh database writes nothing and reads defaults.
        if conn.query_row("SELECT COUNT(*) FROM setting WHERE key='retention_days'", [], |r| {
            r.get::<_, i64>(0)
        })? > 0
        {
            for key in ["retention_metrics_days", "retention_ping_days"] {
                let missing = conn
                    .query_row("SELECT COUNT(*) FROM setting WHERE key=?1", [key], |r| r.get::<_, i64>(0))?
                    == 0;
                if missing {
                    conn.execute(
                        "INSERT INTO setting (key, value)
                         SELECT ?1, value FROM setting WHERE key='retention_days'",
                        [key],
                    )?;
                }
            }
        }
        // The pool opens only against a file: a `:memory:` database is private
        // to the connection that created it, which in practice means a test.
        let mut pool = Vec::with_capacity(READERS);
        if path != ":memory:" {
            for _ in 0..READERS {
                pool.push(Mutex::new(reader(path)?));
            }
        }
        let readers = (!pool.is_empty()).then_some(pool);
        let traffic = load_all_traffic(&conn)?;
        Ok(Self {
            write: Mutex::new(conn),
            readers,
            cursor: AtomicUsize::new(0),
            flush_lock: RwLock::new(()),
            telemetry: Mutex::new(TelemetryBuffer { traffic, ..Default::default() }),
        })
    }

    /// Whether the telemetry buffer has grown large enough to warrant an
    /// immediate background flush.
    pub fn telemetry_needs_flush(&self) -> bool {
        let buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        buf.metric_count >= MAX_BUFFERED_METRICS || buf.ping_count >= MAX_BUFFERED_PINGS
    }

    /// Flushes dirty telemetry rows to SQLite in a single `BEGIN IMMEDIATE`
    /// transaction. When `include_history` is false, only `traffic` and
    /// `last_seen` are written (tiny ~4-page flush every 60s); when true,
    /// buffered `metric` and `ping_record` rows are also committed so 5-minute
    /// clusters for the same node hit the same B-tree leaf page once.
    pub fn flush_telemetry(&self, include_history: bool) -> Result<usize> {
        let _flush_guard = self.flush_lock.write().unwrap_or_else(|e| e.into_inner());
        let (dirty_traffic, seen_rows, metric_rows, ping_rows) = {
            let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            let mut dirty_traffic = Vec::new();
            for (&id, row) in buf.traffic.iter_mut() {
                if row.dirty {
                    dirty_traffic.push((id, row.clone()));
                    row.dirty = false;
                }
            }
            let seen_rows: Vec<(i64, i64)> = buf.seen.drain().collect();
            let (metric_rows, ping_rows) = if include_history {
                let mut metrics = Vec::with_capacity(buf.metric_count);
                for (_, list) in buf.metrics.drain() {
                    metrics.extend(list);
                }
                buf.metric_count = 0;
                let mut pings = Vec::with_capacity(buf.ping_count);
                for (_, list) in buf.pings.drain() {
                    pings.extend(list);
                }
                buf.ping_count = 0;
                (metrics, pings)
            } else {
                (Vec::new(), Vec::new())
            };
            (dirty_traffic, seen_rows, metric_rows, ping_rows)
        };

        let total = dirty_traffic.len() + seen_rows.len() + metric_rows.len() + ping_rows.len();
        if total == 0 {
            return Ok(0);
        }

        let write_result = (|| -> Result<()> {
            let mut conn = self.conn();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if !dirty_traffic.is_empty() {
                let mut stmt = tx.prepare_cached(
                    "UPDATE traffic SET boot_id=?2, last_rx=?3, last_tx=?4, total_rx=?5, total_tx=?6,
                                        month_rx=?7, month_tx=?8, month_start=?9, day_rx=?10, day_tx=?11,
                                        day_start=?12 WHERE node_id=?1",
                )?;
                for (id, r) in &dirty_traffic {
                    stmt.execute(params![
                        id,
                        r.boot_id,
                        r.last_rx,
                        r.last_tx,
                        r.total_rx,
                        r.total_tx,
                        r.month_rx,
                        r.month_tx,
                        r.month_start,
                        r.day_rx,
                        r.day_tx,
                        r.day_start,
                    ])?;
                }
            }
            if !seen_rows.is_empty() {
                let mut stmt =
                    tx.prepare_cached("UPDATE node SET last_seen=MAX(last_seen, ?2) WHERE id=?1")?;
                for (id, ts) in &seen_rows {
                    stmt.execute(params![id, ts])?;
                }
            }
            if !metric_rows.is_empty() {
                let mut stmt = tx.prepare_cached(
                    "INSERT OR REPLACE INTO metric
                     (node_id, ts, cpu, mem_used, swap_used, disk_used, net_rx, net_tx, tcp, udp, procs)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                )?;
                for m in &metric_rows {
                    // Only skip foreign-key violations (e.g. concurrent node deletion);
                    // propagate real I/O or disk-full errors so the whole batch rolls back.
                    match stmt.execute(params![
                        m.node_id,
                        m.ts,
                        m.cpu,
                        m.mem_used,
                        m.swap_used,
                        m.disk_used,
                        m.net_rx,
                        m.net_tx,
                        m.tcp,
                        m.udp,
                        m.procs,
                    ]) {
                        Ok(_) => {}
                        Err(rusqlite::Error::SqliteFailure(err, _))
                            if err.code == rusqlite::ErrorCode::ConstraintViolation => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            if !ping_rows.is_empty() {
                let mut stmt = tx.prepare_cached(
                    "INSERT OR REPLACE INTO ping_record (node_id, task_id, ts, latency)
                     SELECT ?1, ?2, ?3, ?4
                     WHERE EXISTS (SELECT 1 FROM ping_node JOIN ping_task ON id=task_id WHERE task_id = ?2 AND node_id = ?1 AND retired_at=0)",
                )?;
                for p in &ping_rows {
                    stmt.execute(params![p.node_id, p.task_id, p.ts, p.latency])?;
                }
            }
            tx.commit()?;
            Ok(())
        })();

        if let Err(e) = write_result {
            // Put rows back so a transient disk/lock error drops zero telemetry.
            let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            for (id, _) in dirty_traffic {
                if let Some(cur) = buf.traffic.get_mut(&id) {
                    cur.dirty = true;
                }
            }
            for (id, ts) in seen_rows {
                buf.seen.entry(id).and_modify(|v| *v = (*v).max(ts)).or_insert(ts);
            }
            for m in metric_rows {
                if buf.traffic.contains_key(&m.node_id) {
                    let list = buf.metrics.entry(m.node_id).or_default();
                    if !list.iter().any(|x| x.ts == m.ts) {
                        list.push(m);
                        buf.metric_count += 1;
                    }
                }
            }
            for p in ping_rows {
                if buf.traffic.contains_key(&p.node_id) {
                    let list = buf.pings.entry(p.node_id).or_default();
                    if !list.iter().any(|x| x.task_id == p.task_id && x.ts == p.ts) {
                        list.push(p);
                        buf.ping_count += 1;
                    }
                }
            }
            return Err(e);
        }

        Ok(total)
    }

    /// Flushes a single node's dirty traffic row into SQLite before an admin
    /// mutation (`update_node` / `set_traffic`) modifies it directly in SQL.
    fn flush_node_traffic(&self, conn: &Connection, node_id: i64) -> Result<()> {
        let snapshot = {
            let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            buf.traffic.get_mut(&node_id).and_then(|r| {
                if r.dirty {
                    r.dirty = false;
                    Some(r.clone())
                } else {
                    None
                }
            })
        };
        if let Some(r) = snapshot {
            conn.prepare_cached(
                "UPDATE traffic SET boot_id=?2, last_rx=?3, last_tx=?4, total_rx=?5, total_tx=?6,
                                    month_rx=?7, month_tx=?8, month_start=?9, day_rx=?10, day_tx=?11,
                                    day_start=?12 WHERE node_id=?1",
            )?
            .execute(params![
                node_id,
                r.boot_id,
                r.last_rx,
                r.last_tx,
                r.total_rx,
                r.total_tx,
                r.month_rx,
                r.month_tx,
                r.month_start,
                r.day_rx,
                r.day_tx,
                r.day_start,
            ])?;
        }
        Ok(())
    }

    fn reload_node_traffic(&self, conn: &Connection, node_id: i64) -> Result<()> {
        let loaded = load_one_traffic(conn, node_id)?;
        let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        match loaded {
            Some(row) => {
                buf.traffic.insert(node_id, row);
            }
            None => {
                buf.traffic.remove(&node_id);
            }
        }
        Ok(())
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.write.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A connection for a statement that only reads.
    ///
    /// WAL mode lets these run alongside the writer, so the wide chart queries
    /// stop queueing behind every agent report. Round-robin over the pool; with
    /// no pool the writer stands in, which is the `:memory:` test case and
    /// exactly the behaviour the pool replaced.
    fn read(&self) -> std::sync::MutexGuard<'_, Connection> {
        let Some(pool) = &self.readers else { return self.conn() };
        let at = self.cursor.fetch_add(1, Ordering::Relaxed) % pool.len();
        pool[at].lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- settings ----

    pub fn checked_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .read()
            .query_row("SELECT value FROM setting WHERE key=?1", [key], |row| row.get(0))
            .optional()?)
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.checked_setting(key).unwrap_or_else(|e| {
            tracing::warn!("failed to read setting {key}: {e}");
            None
        })
    }

    /// Change a panel form and, when rotating the password, replace every
    /// session inside the same transaction. False means another form won.
    pub fn apply_settings(
        &self,
        writes: &[(String, String)],
        expected: Option<&str>,
        session: Option<(&str, i64, &str)>,
    ) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if let Some(expected) = expected {
            let version: Option<String> = tx
                .query_row("SELECT value FROM setting WHERE key='settings_revision'", [], |r| r.get(0))
                .optional()?;
            if expected != version.as_deref().unwrap_or("0") {
                return Ok(false);
            }
        }
        for (key, value) in writes {
            tx.execute("INSERT INTO setting(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![key,value])?;
        }
        if let Some((hash, expires, ip)) = session {
            tx.execute("DELETE FROM session", [])?;
            tx.execute(
                "INSERT INTO session(token_hash,expires_at,ip) VALUES(?1,?2,?3)",
                params![hash, expires, ip],
            )?;
        }
        tx.execute("INSERT OR REPLACE INTO setting(key,value) VALUES('settings_revision',lower(hex(randomblob(16))))",[])?;
        tx.commit()?;
        Ok(true)
    }

    pub fn consume_totp(&self, step: i64) -> Result<bool> {
        Ok(self.conn().execute(
            "INSERT INTO setting(key,value) VALUES('totp_last_step',?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE CAST(setting.value AS INTEGER) < ?1",
            [step],
        )? == 1)
    }

    /// Every setting as it stands, by key: for the callers that read most of
    /// the table at once, where one query beats one per key. Small by design --
    /// a setting is a word or a link, never a document.
    pub fn all_settings(&self) -> Result<HashMap<String, String>> {
        let conn = self.read();
        let mut stmt = conn.prepare("SELECT key, value FROM setting")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Atomically replaces a theme config row in `setting` when `expected_rev`
    /// (if provided) matches the SHA-256 hex digest of the stored JSON (or
    /// `"{}"` when absent). Returns `Ok(Some(new_rev))` on commit, or
    /// `Ok(None)` on conflict so concurrent tabs cannot silently overwrite each
    /// other.
    pub fn set_theme_config(
        &self,
        key: &str,
        value: &str,
        expected_rev: Option<&str>,
    ) -> Result<Option<String>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if let Some(expected) = expected_rev {
            let current = tx
                .query_row("SELECT value FROM setting WHERE key=?1", [key], |r| r.get::<_, String>(0))
                .optional()?
                .unwrap_or_else(|| "{}".into());
            let current_rev = crate::auth::sha256(&current);
            if expected != "*" && !expected.eq_ignore_ascii_case(&current_rev) {
                return Ok(None);
            }
        }
        tx.execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        tx.commit()?;
        Ok(Some(crate::auth::sha256(value)))
    }

    /// The id for a new row of `table`: one past every id this hub has ever
    /// issued, deleted rows included. SQLite's default reissues the highest id
    /// once its row is deleted, and state the hub keeps by id -- the offline
    /// sweep's absence and return times, a traffic tier, an editor opened
    /// before the delete -- would silently pass to whatever row lands there
    /// next. The high mark lives in `setting`, so a backup carries it; without
    /// one, as after an upgrade from a build that kept none, the table's own
    /// highest id stands in.
    ///
    /// `table` reaches SQL by interpolation, which the rest of this file
    /// avoids: it is compiled in at the two call sites and validated against
    /// `ID_TABLES` below, never caller-supplied data.
    fn next_id(tx: &rusqlite::Transaction<'_>, table: &str) -> Result<i64> {
        let id = Self::issued(tx, table)? + 1;
        tx.execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![format!("{table}_id_issued"), id.to_string()],
        )?;
        Ok(id)
    }

    /// The highest id `table` has issued, by its high mark or its rows.
    fn issued(conn: &rusqlite::Connection, table: &str) -> Result<i64> {
        debug_assert!(Self::ID_TABLES.contains(&table), "an interpolated table name must be one of the two");
        Ok(conn.query_row(
            &format!(
                "SELECT MAX(COALESCE((SELECT CAST(value AS INTEGER) FROM setting WHERE key = ?1), 0),
                              (SELECT COALESCE(MAX(id), 0) FROM {table}))"
            ),
            [format!("{table}_id_issued")],
            |r| r.get(0),
        )?)
    }

    /// The tables whose ids come from [`Self::next_id`]; the closed set an
    /// interpolated table name is allowed to name.
    const ID_TABLES: [&str; 2] = ["node", "ping_task"];

    // ---- nodes ----

    pub fn nodes(&self) -> Result<Vec<Node>> {
        let mut list = {
            let conn = self.read();
            let mut stmt = conn.prepare("SELECT * FROM node ORDER BY sort, id")?;
            let rows = stmt.query_map([], |r| Ok(row_to_node(r)))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        for n in &mut list {
            if let Some(&ts) = buf.seen.get(&n.id) {
                n.last_seen = n.last_seen.max(ts);
            }
        }
        Ok(list)
    }

    pub fn node(&self, id: i64) -> Result<Option<Node>> {
        let mut item = self
            .read()
            .query_row("SELECT * FROM node WHERE id = ?1", [id], |r| Ok(row_to_node(r)))
            .optional()?;
        if let Some(n) = &mut item {
            let buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&ts) = buf.seen.get(&n.id) {
                n.last_seen = n.last_seen.max(ts);
            }
        }
        Ok(item)
    }

    /// Creates a node and returns its id.
    ///
    /// Both rows or neither: `accumulate` reads the `traffic` row on every
    /// report, so a node lacking one cannot report.
    fn name_exists(tx: &rusqlite::Transaction<'_>, name: &str, exclude: Option<i64>) -> Result<bool> {
        let taken: i64 = match exclude {
            Some(id) => tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM node WHERE lower(name)=lower(?1) AND id!=?2)",
                params![name, id],
                |r| r.get(0),
            )?,
            None => {
                tx.query_row("SELECT EXISTS(SELECT 1 FROM node WHERE lower(name)=lower(?1))", [name], |r| {
                    r.get(0)
                })?
            }
        };
        Ok(taken != 0)
    }

    pub fn create_node(&self, n: &Node, token: &str) -> Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if Self::name_exists(&tx, &n.name, None)? {
            anyhow::bail!(DuplicateNodeName);
        }
        // Named rather than rowid-assigned: a fresh id must not be one a deleted
        // node wore, since in-memory state is keyed by it.
        let id = Self::next_id(&tx, "node")?;
        tx.execute(
            // A new node belongs at the end. The caller sends sort 0, which would
            // tie with whatever the last reorder placed first.
            "INSERT INTO node (id, name, token, sort, public, price, currency, billing_cycle,
                               expires_at, remark, traffic_limit, traffic_mode, traffic_reset_day,
                               tag, node_group, notify, auto_renew, created_at)
             VALUES (?1,?2,?3,(SELECT COALESCE(MAX(sort),-1)+1 FROM node),?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            params![
                id,
                n.name,
                token,
                n.public,
                n.price,
                n.currency,
                n.billing_cycle,
                n.expires_at,
                n.remark,
                n.traffic_limit,
                n.traffic_mode,
                n.traffic_reset_day,
                n.tag,
                n.node_group,
                n.notify,
                n.auto_renew,
                Utc::now().timestamp()
            ],
        )?;
        tx.execute("INSERT INTO traffic (node_id) VALUES (?1)", [id])?;
        if n.billing_cycle != "once" {
            if let Some(day) = expiry_anchor_day(n.expires_at.as_deref()) {
                sync_renew_anchor(&tx, id, Some(day))?;
            }
        }
        tx.commit()?;
        self.reload_node_traffic(&conn, id)?;
        Ok(id)
    }

    /// Registers a node atomically under one write transaction, appending `-2`..`-99`
    /// (or a random suffix) if `base_name` is already taken so concurrent batch
    /// installs never race into duplicate names.
    pub fn register_node(&self, base_name: &str, token: &str, fallback_suffix: &str) -> Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let chosen = if !Self::name_exists(&tx, base_name, None)? {
            base_name.to_owned()
        } else {
            let mut picked = None;
            for n in 2..100 {
                let suffix = format!("-{n}");
                let cand = base_name.chars().take(64 - suffix.len()).collect::<String>() + &suffix;
                if !Self::name_exists(&tx, &cand, None)? {
                    picked = Some(cand);
                    break;
                }
            }
            picked.unwrap_or_else(|| format!("unnamed-{fallback_suffix}"))
        };
        let node: Node = serde_json::from_value(serde_json::json!({ "name": chosen }))?;
        let id = Self::next_id(&tx, "node")?;
        tx.execute(
            "INSERT INTO node (id, name, token, sort, public, price, currency, billing_cycle,
                               expires_at, remark, traffic_limit, traffic_mode, traffic_reset_day,
                               tag, node_group, notify, auto_renew, created_at)
             VALUES (?1,?2,?3,(SELECT COALESCE(MAX(sort),-1)+1 FROM node),?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            params![
                id,
                node.name,
                token,
                node.public,
                node.price,
                node.currency,
                node.billing_cycle,
                node.expires_at,
                node.remark,
                node.traffic_limit,
                node.traffic_mode,
                node.traffic_reset_day,
                node.tag,
                node.node_group,
                node.notify,
                node.auto_renew,
                Utc::now().timestamp()
            ],
        )?;
        tx.execute("INSERT INTO traffic (node_id) VALUES (?1)", [id])?;
        tx.commit()?;
        self.reload_node_traffic(&conn, id)?;
        Ok(id)
    }

    /// How many nodes were created at or after `ts`. Bounds what one registration
    /// window can add; see `api::REGISTER_LIMIT`.
    pub fn nodes_created_since(&self, ts: i64) -> Result<i64> {
        Ok(self.read().query_row("SELECT COUNT(*) FROM node WHERE created_at >= ?1", [ts], |r| r.get(0))?)
    }

    /// Records that the node reported. Buffered in memory and persisted by
    /// `flush_telemetry` in a single batch transaction rather than one
    /// autocommit per node per minute.
    pub fn touch_seen(&self, id: i64, ts: i64) -> Result<()> {
        let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        buf.seen.entry(id).and_modify(|v| *v = (*v).max(ts)).or_insert(ts);
        Ok(())
    }

    /// False when no node has this id.
    pub fn update_node(&self, id: i64, n: &NodePatch) -> Result<bool> {
        let mut conn = self.conn();
        if n.traffic_reset_day.is_some() || n.traffic.is_some() {
            self.flush_node_traffic(&conn, id)?;
        }
        let tx = conn.transaction()?;
        if let Some(name) = &n.name {
            if Self::name_exists(&tx, name, Some(id))? {
                anyhow::bail!(DuplicateNodeName);
            }
        }
        let today = Local::now().date_naive();
        if let Some(day) = n.traffic_reset_day {
            if let Some(old) = tx
                .query_row("SELECT traffic_reset_day FROM node WHERE id=?1", [id], |r| r.get::<_, u32>(0))
                .optional()?
            {
                if day != old {
                    let new_period = period_start(today, day).to_string();
                    if n.carry_month {
                        let old_period = period_start(today, old).to_string();
                        tx.execute(
                            "UPDATE traffic
                                SET month_rx = CASE WHEN month_start = ?3 THEN month_rx ELSE 0 END,
                                    month_tx = CASE WHEN month_start = ?3 THEN month_tx ELSE 0 END,
                                    month_start = ?2
                              WHERE node_id = ?1",
                            params![id, new_period, old_period],
                        )?;
                    } else {
                        // Persist the zeroed state immediately under `new_period` so an
                        // offline node switched back to its old reset day (or two reset
                        // days clamping to the same short-month date) cannot resurrect
                        // prior-period usage.
                        tx.execute(
                            "UPDATE traffic SET month_rx = 0, month_tx = 0, month_start = ?2 WHERE node_id = ?1",
                            params![id, new_period],
                        )?;
                    }
                }
            }
        }
        let found = tx.execute(
            "UPDATE node SET name=COALESCE(?2,name), sort=COALESCE(?3,sort), public=COALESCE(?4,public),
                             price=COALESCE(?5,price), currency=COALESCE(?6,currency),
                             billing_cycle=COALESCE(?7,billing_cycle),
                             expires_at=CASE WHEN ?8 THEN ?9 ELSE expires_at END,
                             remark=COALESCE(?10,remark), traffic_limit=COALESCE(?11,traffic_limit),
                             traffic_mode=COALESCE(?12,traffic_mode),
                             traffic_reset_day=COALESCE(?13,traffic_reset_day),
                             notify=COALESCE(?14,notify), tag=COALESCE(?15,tag),
                             node_group=COALESCE(?16,node_group),
                             auto_renew=CASE WHEN COALESCE(?7,billing_cycle)='once' THEN 0 ELSE COALESCE(?17,auto_renew) END
             WHERE id=?1",
            params![
                id,
                n.name,
                n.sort,
                n.public,
                n.price,
                n.currency,
                n.billing_cycle,
                n.expires_at.is_some(),
                n.expires_at.as_ref().and_then(|v| v.as_deref()),
                n.remark,
                n.traffic_limit,
                n.traffic_mode,
                n.traffic_reset_day,
                n.notify,
                n.tag,
                n.node_group,
                n.auto_renew
            ],
        )?;
        if found > 0 && (n.expires_at.is_some() || n.billing_cycle.as_deref() == Some("once")) {
            let new_anchor = if n.billing_cycle.as_deref() == Some("once") {
                None
            } else {
                expiry_anchor_day(n.expires_at.as_ref().and_then(|v| v.as_deref()))
            };
            sync_renew_anchor(&tx, id, new_anchor)?;
        }
        if let Some(patch) = &n.traffic {
            Self::apply_traffic(&tx, id, patch, today)?;
        }
        tx.commit()?;
        if found > 0 && (n.traffic_reset_day.is_some() || n.traffic.is_some()) {
            self.reload_node_traffic(&conn, id)?;
        }
        Ok(found > 0)
    }

    pub fn renew_anchors(&self) -> Result<HashMap<i64, u32>> {
        read_renew_anchors(&self.read())
    }

    pub fn set_expiry(&self, id: i64, date: &str, anchor_day: Option<u32>) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("UPDATE node SET expires_at=?2 WHERE id=?1", params![id, date])?;
        sync_renew_anchor(&tx, id, anchor_day)?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_down_since(&self, id: i64, ts: i64) -> Result<()> {
        self.conn().execute("UPDATE node SET down_since=?2 WHERE id=?1", params![id, ts])?;
        Ok(())
    }

    pub fn reorder_nodes(&self, ids: &[i64], expected: Option<&[i64]>) -> Result<()> {
        let unique: HashSet<_> = ids.iter().collect();
        if unique.len() != ids.len() {
            anyhow::bail!("node order contains duplicates");
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if let Some(expected) = expected {
            let mut query = tx.prepare("SELECT id FROM node ORDER BY sort,id")?;
            let current =
                query.query_map([], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            anyhow::ensure!(current == expected, "节点顺序已变更，请刷新后重试");
        }
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM node", [], |r| r.get(0))?;
        if count as usize != ids.len() {
            anyhow::bail!("node order must include every node");
        }
        for (sort, id) in ids.iter().enumerate() {
            if tx.execute("UPDATE node SET sort=?2 WHERE id=?1", params![id, sort as i64])? != 1 {
                anyhow::bail!("node order contains an unknown node");
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// False when no node has this id.
    pub fn delete_node(&self, id: i64) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        // `ping_record` carries no foreign key -- it is WITHOUT ROWID and keyed
        // for the chart query -- so it is cleared explicitly. SQLite reassigns a
        // deleted node's id to the next node created, which would otherwise
        // inherit the removed machine's latency chart.
        tx.execute("DELETE FROM ping_record WHERE node_id = ?1", [id])?;
        let deleted = tx.execute("DELETE FROM node WHERE id = ?1", [id])? > 0;
        sync_renew_anchor(&tx, id, None)?;
        tx.commit()?;
        {
            let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            buf.traffic.remove(&id);
            buf.seen.remove(&id);
            if let Some(removed) = buf.metrics.remove(&id) {
                buf.metric_count = buf.metric_count.saturating_sub(removed.len());
            }
            if let Some(removed) = buf.pings.remove(&id) {
                buf.ping_count = buf.ping_count.saturating_sub(removed.len());
            }
            buf.active_ping_pairs = None;
        }
        Ok(deleted)
    }

    /// Replaces a node's token, which immediately locks out the old one. False
    /// when no node has this id.
    pub fn reset_token(&self, id: i64, token: &str) -> Result<bool> {
        Ok(self.conn().execute("UPDATE node SET token=?2 WHERE id=?1", params![id, token])? > 0)
    }

    pub fn node_by_token(&self, token: &str) -> Result<Option<i64>> {
        Ok(self.read().query_row("SELECT id FROM node WHERE token = ?1", [token], |r| r.get(0)).optional()?)
    }

    /// Stores the slow-changing facts an agent sends on connect, and reports
    /// whether the node still requires a country lookup.
    ///
    /// A new address invalidates the previous country, so the two move together in
    /// one statement: `SET` reads the row as it was, so the comparison is against
    /// the stored address rather than the one being written.
    pub fn save_facts(&self, id: i64, f: &serde_json::Value, ip: &str) -> Result<bool> {
        // The same rule `api::agent_register` applies to the name it receives:
        // these values come from an unvouched machine, control characters break
        // the panel's rows, markup characters reach themes that render them as
        // HTML, and the length must be bounded. Six of them -- os,
        // kernel, arch, virt, cpu_name, agent_version -- go straight into the
        // anonymous public frame, which is rebuilt and pushed to every viewer
        // every two seconds, so without a ceiling one node would determine that
        // frame's size. 128 rather than 64: a real PRETTY_NAME runs to about 60
        // characters and a CPU model to about 50.
        let s = |k: &str| reported_text(f.get(k).and_then(|v| v.as_str()).unwrap_or(""), 128);
        let n = |k: &str| f.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
        let conn = self.conn();
        conn.execute(
            "UPDATE node SET hostname=?2, os=?3, kernel=?4, arch=?5, virt=?6, cpu_name=?7,
                             cpu_cores=?8, mem_total=?9, swap_total=?10, disk_total=?11,
                             agent_version=?12, ip=?13, ipv4=?14, ipv6=?15,
                             country=CASE WHEN ip=?13 THEN country ELSE '' END
             WHERE id=?1",
            params![
                id,
                s("hostname"),
                s("os"),
                s("kernel"),
                s("arch"),
                s("virt"),
                s("cpu_name"),
                n("cpu_cores"),
                n("mem_total"),
                n("swap_total"),
                n("disk_total"),
                s("agent_version"),
                ip,
                s("ipv4"),
                s("ipv6")
            ],
        )?;
        Ok(conn.query_row("SELECT country = '' FROM node WHERE id=?1", [id], |r| r.get(0))?)
    }

    pub fn replace_countries(
        &self,
        source: &str,
        rows: Vec<(i64, String, String)>,
    ) -> Result<(usize, usize)> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let chosen: String =
            tx.query_row("SELECT value FROM setting WHERE key='geoip_provider'", [], |r| r.get(0))?;
        anyhow::ensure!(chosen == source, "来源已改变，请刷新页面");
        let (mut hits, mut misses) = (0, 0);
        for (id, ip, code) in rows {
            let changed =
                tx.execute("UPDATE node SET country=?1 WHERE id=?2 AND ip=?3", params![code, id, ip])?;
            if code.is_empty() {
                misses += changed;
            } else {
                hits += changed;
            }
        }
        tx.commit()?;
        Ok((hits, misses))
    }

    /// Records the country a lookup returned, unless the node moved to another
    /// address while the lookup was outstanding. This is the same rule
    /// `save_facts` encodes in its `CASE`: the country belongs to the address it
    /// was asked about, so a late answer for an address the node has left is not
    /// an answer about the node. Kept apart from the panel's own writes:
    /// `update_node` never touches this column.
    pub fn set_country(&self, id: i64, cc: &str, ip: &str) -> Result<()> {
        self.conn().execute("UPDATE node SET country=?2 WHERE id=?1 AND ip=?3", params![id, cc, ip])?;
        Ok(())
    }

    // ---- traffic ----

    /// Every node's counters in one query, because the node list renders a row per
    /// node and a query per node would queue the agents' writes behind it.
    ///
    /// The period counters are gated on the period they were written for. They
    /// restart lazily in `accumulate`, on the node's next report, so a node
    /// offline since before a boundary still holds the previous period's bytes on
    /// disk. This is the only reader, so the rule lives in one place.
    pub fn all_traffic(&self) -> HashMap<i64, Traffic> {
        let today = Local::now().date_naive();
        let day = today.to_string();
        let current = |stored: &str, now: &str, rx: i64, tx: i64| {
            if !stored.is_empty() && stored >= now {
                (rx, tx)
            } else {
                (0, 0)
            }
        };
        let buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        buf.traffic
            .iter()
            .map(|(&node_id, r)| {
                let period = period_start(today, r.reset_day).to_string();
                let (month_rx, month_tx) = current(&r.month_start, &period, r.month_rx, r.month_tx);
                let (day_rx, day_tx) = current(&r.day_start, &day, r.day_rx, r.day_tx);
                let month_start =
                    if r.month_start.as_str() > period.as_str() { r.month_start.clone() } else { period };
                (
                    node_id,
                    Traffic {
                        observed: (0, 0),
                        total_rx: r.total_rx,
                        total_tx: r.total_tx,
                        month_rx,
                        month_tx,
                        month_start,
                        day_rx,
                        day_tx,
                    },
                )
            })
            .collect()
    }

    /// Folds one report's raw kernel counters into the node's running totals.
    ///
    /// Updated purely in memory (zero SQLite locks on the hot agent path) and
    /// flushed in one batched transaction by `flush_telemetry`. Because the
    /// agent's `/proc/net/dev` counter is monotonic under `boot_id`, even an
    /// ungraceful hub crash recovers 100% of unflushed bytes upon reconnect.
    pub fn accumulate(&self, node_id: i64, boot_id: &str, counters: Option<(i64, i64)>) -> Result<Traffic> {
        self.accumulate_on(node_id, boot_id, counters, Local::now().date_naive())
    }

    fn accumulate_on(
        &self,
        node_id: i64,
        boot_id: &str,
        counters: Option<(i64, i64)>,
        today: NaiveDate,
    ) -> Result<Traffic> {
        let missing =
            !self.telemetry.lock().unwrap_or_else(|e| e.into_inner()).traffic.contains_key(&node_id);
        if missing {
            let conn = self.read();
            let _ = self.reload_node_traffic(&conn, node_id);
        }
        let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        let state = buf.traffic.get_mut(&node_id).ok_or(rusqlite::Error::QueryReturnedNoRows)?;

        let (d_rx, d_tx) = match counters {
            None => (0, 0),
            Some(_) if state.boot_id.is_empty() || state.boot_id != boot_id => {
                if !state.boot_id.is_empty() {
                    info!("node {node_id} reports a new boot; re-aligning");
                }
                (0, 0)
            }
            Some((rx, tx)) => {
                ((rx.saturating_sub(state.last_rx)).max(0), (tx.saturating_sub(state.last_tx)).max(0))
            }
        };
        let total_rx = state.total_rx.saturating_add(d_rx);
        let total_tx = state.total_tx.saturating_add(d_tx);
        let mut month_rx = state.month_rx.saturating_add(d_rx);
        let mut month_tx = state.month_tx.saturating_add(d_tx);
        let mut day_rx = state.day_rx.saturating_add(d_rx);
        let mut day_tx = state.day_tx.saturating_add(d_tx);

        let period = period_start(today, state.reset_day).to_string();
        let active_month_start = if state.month_start.is_empty() || period > state.month_start {
            month_rx = d_rx;
            month_tx = d_tx;
            period
        } else if period < state.month_start {
            tracing::warn!(
                "node {node_id}: local date {today} precedes stored month_start {}; keeping current period",
                state.month_start
            );
            state.month_start.clone()
        } else {
            state.month_start.clone()
        };
        let today_str = today.to_string();
        let active_day_start = if state.day_start.is_empty() || today_str > state.day_start {
            day_rx = d_rx;
            day_tx = d_tx;
            today_str
        } else if today_str < state.day_start {
            tracing::warn!(
                "node {node_id}: local date {today} precedes stored day_start {}; keeping current day",
                state.day_start
            );
            state.day_start.clone()
        } else {
            state.day_start.clone()
        };

        if let Some((rx, tx)) = counters {
            state.boot_id.clear();
            state.boot_id.push_str(boot_id);
            state.last_rx = rx;
            state.last_tx = tx;
            state.total_rx = total_rx;
            state.total_tx = total_tx;
            state.month_rx = month_rx;
            state.month_tx = month_tx;
            state.month_start = active_month_start.clone();
            state.day_rx = day_rx;
            state.day_tx = day_tx;
            state.day_start = active_day_start;
            state.dirty = true;
        }
        Ok(Traffic {
            observed: (d_rx, d_tx),
            total_rx,
            total_tx,
            month_rx,
            month_tx,
            month_start: active_month_start,
            day_rx,
            day_tx,
        })
    }

    pub fn set_traffic(&self, node_id: i64, p: &TrafficPatch) -> Result<bool> {
        let conn = self.conn();
        self.flush_node_traffic(&conn, node_id)?;
        let ok = Self::apply_traffic(&conn, node_id, p, Local::now().date_naive())?;
        if ok {
            self.reload_node_traffic(&conn, node_id)?;
        }
        Ok(ok)
    }

    fn apply_traffic(
        conn: &Connection,
        node_id: i64,
        p: &TrafficPatch,
        today: chrono::NaiveDate,
    ) -> Result<bool> {
        let Some(reset_day): Option<u32> = conn
            .query_row("SELECT traffic_reset_day FROM node WHERE id=?1", [node_id], |r| r.get(0))
            .optional()?
        else {
            return Ok(false);
        };
        let period = period_start(today, reset_day).to_string();
        conn.execute(
            "UPDATE traffic SET total_rx=COALESCE(?2,total_rx), total_tx=COALESCE(?3,total_tx),
                 month_rx=COALESCE(?4,CASE WHEN month_start=?6 THEN month_rx ELSE 0 END),
                 month_tx=COALESCE(?5,CASE WHEN month_start=?6 THEN month_tx ELSE 0 END), month_start=?6
             WHERE node_id=?1",
            params![node_id, p.total_rx, p.total_tx, p.month_rx, p.month_tx, period],
        )?;
        Ok(true)
    }

    // ---- metrics ----

    pub fn insert_metric(&self, node_id: i64, ts: i64, m: &serde_json::Value) -> Result<()> {
        let f = |k: &str| m.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let n = |k: &str| m.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
        let sample = MetricSample {
            node_id,
            ts,
            cpu: f("cpu"),
            mem_used: n("mem_used"),
            swap_used: n("swap_used"),
            disk_used: n("disk_used"),
            net_rx: n("net_rx"),
            net_tx: n("net_tx"),
            tcp: n("tcp"),
            udp: n("udp"),
            procs: n("procs"),
        };
        let should_flush = {
            let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            let list = buf.metrics.entry(node_id).or_default();
            if let Some(existing) = list.iter_mut().find(|x| x.ts == ts) {
                *existing = sample;
            } else {
                list.push(sample);
                buf.metric_count += 1;
            }
            buf.metric_count >= MAX_BUFFERED_METRICS
        };
        if should_flush {
            self.flush_telemetry(true)?;
        }
        Ok(())
    }

    /// History for one node, thinned to one sample every `step` seconds.
    /// Transparently merges flushed SQLite buckets with unflushed in-memory
    /// samples under `flush_lock` so charts stay 0-second real-time even while
    /// SQLite commits are batched every 5 minutes.
    pub fn metrics(&self, node_id: i64, since: i64, step: i64) -> Result<Vec<serde_json::Value>> {
        #[derive(Default)]
        struct Acc {
            count: i64,
            cpu: f64,
            mem_used: i128,
            swap_used: i128,
            disk_used: i128,
            net_rx: i128,
            net_tx: i128,
            tcp: i128,
            udp: i128,
            procs: i128,
        }
        let _read_guard = self.flush_lock.read().unwrap_or_else(|e| e.into_inner());
        let mut buckets: BTreeMap<i64, Acc> = BTreeMap::new();
        {
            let conn = self.read();
            let mut stmt = conn.prepare_cached(
                "SELECT ts/?3, COUNT(*), SUM(cpu), SUM(mem_used), SUM(swap_used), SUM(disk_used),
                        SUM(net_rx), SUM(net_tx), SUM(tcp), SUM(udp), SUM(procs)
                 FROM metric WHERE node_id=?1 AND ts>=?2 GROUP BY ts/?3 ORDER BY ts/?3",
            )?;
            let mut rows = stmt.query(params![node_id, since, step])?;
            while let Some(r) = rows.next()? {
                let b = r.get::<_, i64>(0)?;
                let entry = buckets.entry(b).or_default();
                entry.count += r.get::<_, i64>(1)?;
                entry.cpu += r.get::<_, f64>(2)?;
                entry.mem_used += sql_i128(r, 3)?;
                entry.swap_used += sql_i128(r, 4)?;
                entry.disk_used += sql_i128(r, 5)?;
                entry.net_rx += sql_i128(r, 6)?;
                entry.net_tx += sql_i128(r, 7)?;
                entry.tcp += sql_i128(r, 8)?;
                entry.udp += sql_i128(r, 9)?;
                entry.procs += sql_i128(r, 10)?;
            }
        }
        {
            let buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pending) = buf.metrics.get(&node_id) {
                for m in pending {
                    if m.ts < since {
                        continue;
                    }
                    let entry = buckets.entry(m.ts / step).or_default();
                    entry.count += 1;
                    entry.cpu += m.cpu;
                    entry.mem_used += i128::from(m.mem_used);
                    entry.swap_used += i128::from(m.swap_used);
                    entry.disk_used += i128::from(m.disk_used);
                    entry.net_rx += i128::from(m.net_rx);
                    entry.net_tx += i128::from(m.net_tx);
                    entry.tcp += i128::from(m.tcp);
                    entry.udp += i128::from(m.udp);
                    entry.procs += i128::from(m.procs);
                }
            }
        }
        Ok(buckets
            .into_iter()
            .filter(|(_, b)| b.count > 0)
            .map(|(bucket, b)| {
                let c_f = b.count as f64;
                let c_i = i128::from(b.count);
                serde_json::json!({
                    "ts": bucket * step,
                    "cpu": b.cpu / c_f,
                    "mem_used": (b.mem_used / c_i) as i64,
                    "disk_used": (b.disk_used / c_i) as i64,
                    "net_rx": (b.net_rx / c_i) as i64,
                    "net_tx": (b.net_tx / c_i) as i64,
                    "swap_used": (b.swap_used / c_i) as i64,
                    "tcp": (b.tcp as f64 / c_f).round() as i64,
                    "udp": (b.udp as f64 / c_f).round() as i64,
                    "procs": (b.procs as f64 / c_f).round() as i64,
                    "minutes": b.count,
                })
            })
            .collect())
    }

    /// History is keyed by node first, so each statement names its node and the
    /// plan is a seek on the primary key. A cutoff on `ts` alone can only be a
    /// scan of the whole table, on the one connection every report writes
    /// through: measured at 46 s over 20 million rows, against 5 ms this way.
    const PRUNE_BATCH: i64 = 5_000;
    const PRUNE_METRIC: &str = "DELETE FROM metric WHERE node_id = ?1 AND ts < ?2";
    const PRUNE_PING: &str = "DELETE FROM ping_record WHERE node_id = ?1 AND ts < ?2";
    const PRUNE_METRIC_PIVOT: &str =
        "SELECT ts FROM metric WHERE node_id = ?1 AND ts < ?2 ORDER BY ts LIMIT 1 OFFSET ?3";
    const PRUNE_METRIC_CHUNK: &str = "DELETE FROM metric WHERE node_id = ?1 AND ts <= ?2";
    const PRUNE_PING_PIVOT: &str =
        "SELECT ts FROM ping_record WHERE node_id = ?1 AND ts < ?2 ORDER BY ts LIMIT 1 OFFSET ?3";
    const PRUNE_PING_CHUNK: &str = "DELETE FROM ping_record WHERE node_id = ?1 AND ts <= ?2";

    /// A node's first history row, by the same seek.
    const OLDEST_METRIC: &str = "SELECT ts FROM metric WHERE node_id = ?1 ORDER BY ts LIMIT 1";
    const OLDEST_PING: &str = "SELECT ts FROM ping_record WHERE node_id = ?1 ORDER BY ts LIMIT 1";

    /// Every node's id, in order. The history tables are keyed by node first, so
    /// whatever spans the history goes node by node rather than by a scan of it.
    fn node_ids(&self, conn: &Connection) -> Result<Vec<i64>> {
        let mut stmt = conn.prepare("SELECT id FROM node ORDER BY id")?;
        let ids = stmt.query_map([], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
        Ok(ids)
    }

    /// Where the history begins: the earliest row over both pruned tables. What
    /// the data page holds against the retention window, so it has to be the
    /// truth over every node -- by one seek per node and table, not by a scan.
    fn oldest_history(&self, conn: &Connection) -> Result<Option<i64>> {
        let mut metric = conn.prepare(Self::OLDEST_METRIC)?;
        let mut ping = conn.prepare(Self::OLDEST_PING)?;
        let mut oldest = None;
        for id in self.node_ids(conn)? {
            let first = |stmt: &mut rusqlite::Statement<'_>| -> Result<Option<i64>> {
                Ok(stmt.query_row([id], |r| r.get(0)).optional()?)
            };
            oldest = earliest(oldest, first(&mut metric)?);
            oldest = earliest(oldest, first(&mut ping)?);
        }
        Ok(oldest)
    }

    /// Deletes expired rows for one node in bounded chunks, releasing the single
    /// write connection between batches so live agent reports, admin edits, and
    /// graceful shutdown are never blocked for seconds during a large cleanup.
    fn prune_table_batched(
        &self,
        node_id: i64,
        cutoff: i64,
        pivot_sql: &str,
        chunk_sql: &str,
        tail_sql: &str,
        stop: &dyn Fn() -> bool,
    ) -> Result<usize> {
        let mut removed = 0;
        loop {
            if stop() {
                break;
            }
            let (deleted, done) = {
                let conn = self.conn();
                let pivot: Option<i64> = conn
                    .prepare_cached(pivot_sql)?
                    .query_row(params![node_id, cutoff, Self::PRUNE_BATCH - 1], |r| r.get(0))
                    .optional()?;
                match pivot {
                    Some(ts) => (conn.prepare_cached(chunk_sql)?.execute(params![node_id, ts])?, false),
                    None => (conn.prepare_cached(tail_sql)?.execute(params![node_id, cutoff])?, true),
                }
            };
            removed += deleted;
            if done || deleted == 0 {
                break;
            }
            std::thread::yield_now();
        }
        Ok(removed)
    }

    /// Drops history beyond each retention window. Traffic totals live in their own
    /// table precisely so history can be pruned freely.
    ///
    /// Node by node and chunk by chunk, each statement a primary-key seek
    /// (`PRUNE_METRIC`, `PRUNE_PING`, and their pivot/chunk pairs). A node's
    /// metrics go with the node (`ON DELETE CASCADE`, foreign keys on), so every
    /// metric has its node among the ids. `ping_record` has no foreign key, and
    /// `delete_node` clears it with the node. The count is what the two
    /// statements removed.
    pub fn prune(&self, keep_metrics: i64, keep_ping: i64) -> Result<usize> {
        self.prune_until(keep_metrics, keep_ping, || false)
    }

    /// Like [`Self::prune`], stopping cleanly between batches when `stop()`
    /// turns true (e.g. during graceful hub shutdown).
    pub fn prune_until(&self, keep_metrics: i64, keep_ping: i64, stop: impl Fn() -> bool) -> Result<usize> {
        let _ = self.flush_telemetry(true);
        let now = Utc::now().timestamp();
        let ids = {
            let conn = self.read();
            self.node_ids(&conn)?
        };
        let (cut_metrics, cut_ping) = (now - keep_metrics * 86_400, now - keep_ping * 86_400);
        let mut removed = 0;
        for id in ids {
            if stop() {
                return Ok(removed);
            }
            removed += self.prune_table_batched(
                id,
                cut_metrics,
                Self::PRUNE_METRIC_PIVOT,
                Self::PRUNE_METRIC_CHUNK,
                Self::PRUNE_METRIC,
                &stop,
            )?;
            if stop() {
                return Ok(removed);
            }
            removed += self.prune_table_batched(
                id,
                cut_ping,
                Self::PRUNE_PING_PIVOT,
                Self::PRUNE_PING_CHUNK,
                Self::PRUNE_PING,
                &stop,
            )?;
        }
        if !stop() {
            self.conn().execute("DELETE FROM ping_task WHERE retired_at>0 AND retired_at<?1", [cut_ping])?;
        }
        Ok(removed)
    }

    // ---- ping ----

    pub fn ping_tasks(&self) -> Result<Vec<PingTask>> {
        let conn = self.read();
        let mut stmt =
            conn.prepare("SELECT id, name, target, interval FROM ping_task WHERE retired_at=0 ORDER BY id")?;
        let tasks: Vec<PingTask> = stmt
            .query_map([], |r| {
                Ok(PingTask {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    target: r.get(2)?,
                    interval: r.get(3)?,
                    nodes: Vec::new(),
                })
            })?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        let mut stmt = conn.prepare("SELECT node_id FROM ping_node WHERE task_id=?1")?;
        tasks
            .into_iter()
            .map(|mut t| {
                t.nodes = stmt.query_map([t.id], |r| r.get(0))?.collect::<Result<_, _>>()?;
                Ok(t)
            })
            .collect()
    }

    /// The maximum number of probes one node may be assigned.
    ///
    /// The agent enforces the same limit: `MAX_PING_TASKS` in that repository
    /// caps the list it will run, since a compromised or buggy hub could
    /// otherwise ask a node for hundreds of outbound connects per second. That
    /// cap is a defence and remains, but on its own it truncates silently,
    /// leaving one line in the node's journal while the hub continues pushing
    /// probes that never run and drawing charts that stay empty.
    ///
    /// The hub knows the total, so the hub issues the refusal. The two must stay
    /// in step; the agent's copy is the backstop rather than the message.
    const MAX_PROBES_PER_NODE: i64 = 64;

    /// The assignments are replaced wholesale, so they run in one transaction:
    /// failing between the delete and the inserts would unassign every node from
    /// a probe the panel still lists them under.
    pub fn save_ping_task(&self, t: &PingTask) -> Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let retarget = if t.id > 0 {
            let before: Option<String> = tx
                .query_row("SELECT target FROM ping_task WHERE id=?1 AND retired_at=0", [t.id], |row| {
                    row.get(0)
                })
                .optional()?;
            before.ok_or(MissingPingTask)? != t.target
        } else {
            false
        };
        let id = if t.id > 0 && !retarget {
            tx.execute(
                "UPDATE ping_task SET name=?2, interval=?3 WHERE id=?1",
                params![t.id, t.name, t.interval],
            )?;
            t.id
        } else {
            let id = Self::next_id(&tx, "ping_task")?;
            tx.execute(
                "INSERT INTO ping_task (id, name, target, interval) VALUES (?1,?2,?3,?4)",
                params![id, t.name, t.target, t.interval],
            )?;
            if retarget {
                // Old samples and late reports keep their original identity.
                // Every previous generation points directly at the current one.
                tx.execute(
                    "UPDATE ping_task SET retired_at=?1 WHERE id=?2",
                    params![Utc::now().timestamp(), t.id],
                )?;
                tx.execute(
                    "UPDATE ping_task SET successor=?1 WHERE id=?2 OR successor=?2",
                    params![id, t.id],
                )?;
            }
            id
        };
        tx.execute("DELETE FROM ping_node WHERE task_id=?1", [id])?;
        let mut seen = std::collections::HashSet::with_capacity(t.nodes.len());
        for &node in &t.nodes {
            if !seen.insert(node) {
                continue;
            }
            // The foreign key is the check; naming the node turns SQLite's
            // "FOREIGN KEY constraint failed" into something the panel can show.
            tx.execute("INSERT INTO ping_node (task_id, node_id) VALUES (?1,?2)", params![id, node])
                .with_context(|| format!("服务器 {node} 不存在"))?;
        }
        // Removing a node also withdraws its historical labels and series.
        tx.execute(
            "DELETE FROM ping_node WHERE task_id IN (SELECT id FROM ping_task WHERE successor=?1)
            AND node_id NOT IN (SELECT node_id FROM ping_node WHERE task_id=?1)",
            [id],
        )?;
        // Queried from the table after the rows are in rather than counted from
        // the request: an update replaces this task's own assignments, so
        // arithmetic on the way in would have to subtract them again. The
        // transaction makes this atomic with the write, and bailing here rolls it
        // back.
        let crowded: Option<i64> = tx
            .query_row(
                "SELECT node_id FROM ping_node JOIN ping_task ON id=task_id WHERE retired_at=0 GROUP BY node_id HAVING COUNT(*) > ?1 LIMIT 1",
                [Self::MAX_PROBES_PER_NODE],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(node) = crowded {
            anyhow::bail!(
                "服务器 {node} 会被分配超过 {} 个探测任务，agent 最多只跑这么多，多出来的会被静默丢掉",
                Self::MAX_PROBES_PER_NODE
            );
        }
        tx.commit()?;
        self.telemetry.lock().unwrap_or_else(|e| e.into_inner()).active_ping_pairs = None;
        Ok(id)
    }

    /// Assigns one node to every existing probe, for the setting that puts new
    /// servers into the latency queue automatically.
    ///
    /// Guarded by the same per-node ceiling `save_ping_task` enforces: a hub
    /// with more probes than an agent will run keeps the newest server out
    /// rather than silently overrunning the agent's backstop. The caller pushes
    /// the new list to the agents.
    pub fn assign_node_to_all_ping_tasks(&self, node_id: i64) -> Result<()> {
        let conn = self.conn();
        let tasks: i64 =
            conn.query_row("SELECT COUNT(*) FROM ping_task WHERE retired_at=0", [], |r| r.get(0))?;
        if tasks > Self::MAX_PROBES_PER_NODE {
            anyhow::bail!(
                "已有 {tasks} 个探测任务，超过 agent 单服务器上限 {}，新服务器未自动加入",
                Self::MAX_PROBES_PER_NODE
            );
        }
        conn.execute(
            "INSERT OR IGNORE INTO ping_node (task_id, node_id) SELECT id, ?1 FROM ping_task WHERE retired_at=0",
            [node_id],
        )?;
        self.telemetry.lock().unwrap_or_else(|e| e.into_inner()).active_ping_pairs = None;
        Ok(())
    }

    pub fn delete_ping_task(&self, id: i64) -> Result<()> {
        self.flush_telemetry(true)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM ping_record WHERE task_id IN (SELECT id FROM ping_task WHERE id=?1 OR successor=?1)",
            [id],
        )?;
        tx.execute("DELETE FROM ping_task WHERE id=?1 OR successor=?1", [id])?;
        tx.commit()?;
        self.telemetry.lock().unwrap_or_else(|e| e.into_inner()).active_ping_pairs = None;
        Ok(())
    }

    /// The task list pushed to one agent.
    ///
    /// Ordered, because the agent keeps the first [`Self::MAX_PROBES_PER_NODE`]
    /// as its backstop against a hub requesting hundreds. Unordered, a list at
    /// that boundary could yield a different subset on each push, restarting half
    /// the timers each time; `save_ping_task` prevents reaching that boundary,
    /// and this makes the backstop deterministic should a database arrive there
    /// by another route.
    pub fn ping_tasks_for(&self, node_id: i64) -> Result<Vec<serde_json::Value>> {
        let conn = self.read();
        let mut stmt = conn.prepare(
            "SELECT t.id, t.target, t.interval FROM ping_task t
             JOIN ping_node n ON n.task_id = t.id WHERE n.node_id = ?1 AND t.retired_at=0 ORDER BY t.id",
        )?;
        let rows = stmt.query_map([node_id], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, i64>(0)?, "target": r.get::<_, String>(1)?,
                "interval": r.get::<_, i64>(2)?
            }))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Probe names keyed by id, for labelling one node's latency chart. Names
    /// only: targets and node assignments remain behind `Admin`.
    ///
    /// Restricted to the probes assigned to that node, the only ones its chart
    /// has samples to label. A probe name is operator-supplied text that
    /// routinely carries a hostname or a customer, and the rest of the table
    /// belongs to nodes this caller may not be able to see.
    pub fn ping_task_names(&self, node_id: i64) -> Result<serde_json::Value> {
        let conn = self.read();
        let mut stmt = conn.prepare(
            "SELECT id, CASE WHEN retired_at>0 THEN name || '（旧线路，' || datetime(retired_at,'unixepoch') || ' UTC 切换）' ELSE name END FROM ping_task WHERE id IN (SELECT task_id FROM ping_node WHERE node_id=?1)",
        )?;
        let rows = stmt.query_map([node_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut names = serde_json::Map::new();
        for row in rows {
            let (id, name) = row?;
            names.insert(id.to_string(), serde_json::json!(name));
        }
        Ok(serde_json::Value::Object(names))
    }

    /// Files one probe result, and only under a probe this node is assigned. A
    /// result for anything else is dropped rather than treated as an error, since
    /// the agent can do nothing useful with the distinction.
    /// The assignment is tested inside the statement because that is the only
    /// place it is atomic with the write: `ping_record` carries no foreign key,
    /// being WITHOUT ROWID and keyed for the chart query. Two cases arrive
    /// without an assignment. A result already in flight when the panel deleted
    /// its probe, which would otherwise land after `delete_ping_task` swept the
    /// history and be inherited by whichever probe SQLite assigns the id to next.
    /// And a node token in the wrong hands: every other write an agent can cause
    /// is bounded -- one `metric` row per node per minute, one `traffic` row per
    /// node -- while `task_id` is chosen by the reporter, making this the one
    /// write whose row count would otherwise be unbounded.
    ///
    /// The chart's `task_id IN (assignments)` filter hides both afterwards, but
    /// does not prevent the write, its storage, or the id being reused.
    pub fn insert_ping(&self, node_id: i64, task_id: i64, ts: i64, latency: i64) -> Result<()> {
        // Validate assignment against the cached active `(node_id, task_id)` set
        // without touching SQLite on the hot path. Never hold `telemetry` across
        // a SQLite read so lock ordering stays strictly acyclic.
        let need_load = self.telemetry.lock().unwrap_or_else(|e| e.into_inner()).active_ping_pairs.is_none();
        if need_load {
            let pairs = {
                let conn = self.read();
                let mut stmt = conn.prepare(
                    "SELECT n.node_id, n.task_id FROM ping_node n
                     JOIN ping_task t ON t.id = n.task_id WHERE t.retired_at = 0",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?;
                rows
            };
            let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if buf.active_ping_pairs.is_none() {
                buf.active_ping_pairs = Some(pairs);
            }
        }
        let should_flush = {
            let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if !buf.active_ping_pairs.as_ref().is_some_and(|s| s.contains(&(node_id, task_id))) {
                return Ok(());
            }
            let sample = PingSample { node_id, task_id, ts, latency };
            let list = buf.pings.entry(node_id).or_default();
            if let Some(existing) = list.iter_mut().find(|x| x.task_id == task_id && x.ts == ts) {
                *existing = sample;
            } else {
                list.push(sample);
                buf.ping_count += 1;
            }
            buf.ping_count >= MAX_BUFFERED_PINGS
        };
        if should_flush {
            self.flush_telemetry(true)?;
        }
        Ok(())
    }

    pub fn ping_records(&self, node_id: i64, since: i64, step: i64) -> Result<PingHistory> {
        let _read_guard = self.flush_lock.read().unwrap_or_else(|e| e.into_inner());
        let mut merged: Vec<(i64, i64, i64)> = Vec::new();
        let mut assigned: HashSet<i64> = HashSet::new();
        {
            let conn = self.read();
            let mut assign_stmt = conn.prepare_cached("SELECT task_id FROM ping_node WHERE node_id=?1")?;
            for row in assign_stmt.query_map([node_id], |r| r.get::<_, i64>(0))? {
                assigned.insert(row?);
            }
            let mut stmt = conn.prepare_cached(PING_ROWS)?;
            let mut rows = stmt.query(params![node_id, since, step])?;
            while let Some(row) = rows.next()? {
                merged.push((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?));
            }
        }
        {
            let buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pending) = buf.pings.get(&node_id) {
                let mut added = false;
                for p in pending {
                    if p.ts >= since && assigned.contains(&p.task_id) {
                        merged.push((p.ts / step, p.task_id, p.latency));
                        added = true;
                    }
                }
                if added {
                    merged.sort_by_key(|&(b, _, _)| b);
                }
            }
        }
        let mut out = Vec::new();
        let mut open: Vec<(i64, Vec<i64>, i64)> = Vec::new();
        let mut totals: HashMap<i64, ProbeStats> = HashMap::new();
        let mut bucket = 0;
        for (b, task, latency) in merged {
            if b != bucket {
                close_bucket(&mut out, &mut open, bucket * step);
                bucket = b;
            }
            let seen = totals.entry(task).or_default();
            seen.planned += 1;
            if latency == SKIPPED_PROBE {
                seen.skipped += 1;
                continue;
            }
            seen.measured += 1;
            let probe = match open.iter().position(|(id, ..)| *id == task) {
                Some(at) => &mut open[at],
                None => {
                    open.push((task, Vec::new(), 0));
                    open.last_mut().expect("just pushed")
                }
            };
            if latency < 0 {
                probe.2 += 1;
                seen.failed += 1;
            } else {
                seen.sum_ms += latency as f64;
                probe.1.push(latency);
            }
        }
        close_bucket(&mut out, &mut open, bucket * step);
        let loss: serde_json::Map<String, serde_json::Value> = totals
            .iter()
            .filter(|(_, stats)| stats.failed > 0)
            .map(|(task, stats)| {
                (task.to_string(), serde_json::json!(100.0 * stats.failed as f64 / stats.measured as f64))
            })
            .collect();
        Ok((out, serde_json::Value::Object(loss), totals))
    }

    // ---- the database file itself ----

    /// The file this connection is open on, empty for `:memory:`.
    pub fn file(&self) -> String {
        main_file(&self.read())
    }

    /// The retention window for server metrics, in days. Stored as text by the
    /// data page, so a missing or unparsable value falls back to the default
    /// rather than erroring.
    pub fn retention_metrics_days(&self) -> i64 {
        self.get("retention_metrics_days").and_then(|v| v.parse::<i64>().ok()).unwrap_or(7).clamp(1, 3_650)
    }

    /// The same window for latency history; the two are pruned separately.
    pub fn retention_ping_days(&self) -> i64 {
        self.get("retention_ping_days").and_then(|v| v.parse::<i64>().ok()).unwrap_or(7).clamp(1, 3_650)
    }

    /// What the panel's data page reads: how much space the file occupies, how
    /// much of that is free pages awaiting a `VACUUM`, and how far back the
    /// history actually reaches.
    ///
    /// `oldest` against `retention` is the one pair here that can indicate a
    /// fault: history older than the window means `prune` has not been running.
    pub fn stats(&self) -> Result<serde_json::Value> {
        let _ = self.flush_telemetry(true);
        // Before acquiring the connection: a guard on a plain Mutex must not be
        // taken twice by one thread, and the retention reads take one too.
        let (retention_metrics, retention_ping) = (self.retention_metrics_days(), self.retention_ping_days());
        let conn = self.read();
        let file = main_file(&conn);
        let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let free_pages: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        // Pruned at different cutoffs now, so the earlier of the two marks where
        // history begins. Node by node, each a seek: over the whole table it
        // would be a scan of all of it, as the counts below are -- the one thing
        // on this page that has to read every row, and the reason the panel
        // gives this request the database's own time.
        let oldest = self.oldest_history(&conn)?;
        let mut rows = serde_json::Map::new();
        for table in TABLES {
            let n: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
            rows.insert(table.to_owned(), serde_json::json!(n));
        }
        Ok(serde_json::json!({
            "path": file,
            "size": bytes_of(&file),
            "wal": bytes_of(&format!("{file}-wal")),
            "free": free_pages * page_size,
            "oldest": oldest,
            "retention": retention_metrics,
            "retention_ping": retention_ping,
            "rows": rows,
        }))
    }

    /// Writes a consistent copy of the live database to `dest`, which must not
    /// already exist.
    ///
    /// `VACUUM INTO` is SQLite's own mechanism for this: one statement, a single
    /// read transaction, and a compacted copy with free pages already dropped. It
    /// reads the whole file, so the caller runs it off the runtime -- every other
    /// statement here is sub-millisecond, this one is not.
    pub fn backup_into(&self, dest: &str) -> Result<()> {
        self.flush_telemetry(true)?;
        // A second connection to the same file. `VACUUM INTO` only reads, and WAL
        // allows it to read a consistent snapshot while the agents continue
        // writing through the first -- exporting is the one heavy operation here
        // that need not block them. A fresh connection inherits none of the
        // PRAGMAs in SCHEMA, so the busy timeout must be set again or a
        // checkpoint racing this read returns SQLITE_BUSY immediately.
        let reader = Connection::open(self.file())?;
        reader.busy_timeout(std::time::Duration::from_secs(5))?;
        // Created empty and owner-only before SQLite writes a byte into it:
        // `VACUUM INTO` takes an existing empty file and keeps its mode. Left
        // to the statement, the copy would come into being under the umask --
        // readable by every user at the usual 022 -- and stay that way through
        // the whole checksum pass below, in a directory anyone may walk where
        // the deployment is not the installer's.
        create_private(dest)?;
        reader.execute("VACUUM INTO ?1", [dest])?;
        // The copy records a checksum of its own contents, which `check_backup`
        // holds it to at restore; see `CHECKSUM_KEY`. Computed over the copy
        // and not the live file, so the hash describes exactly the rows being
        // handed out, and written into the copy alone: the live database never
        // carries it, and each backup computes its own. The copy `VACUUM INTO`
        // writes is in rollback mode, so this leaves a single file behind --
        // no -wal beside it for the download to miss.
        let copy = Connection::open(dest)?;
        copy.busy_timeout(std::time::Duration::from_secs(5))?;
        let checksum = content_checksum(&copy)?;
        copy.execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![CHECKSUM_KEY, checksum],
        )?;
        Ok(())
    }

    /// Rebuilds the file, reclaiming the pages deleted history left behind.
    /// Returns the bytes recovered.
    ///
    /// SQLite's constraints on `VACUUM`, and why they hold here: it cannot run
    /// inside a transaction or with a live statement on the connection (there is
    /// one connection, and this call owns it); it requires roughly as much free
    /// disk as the database itself, and a failure rolls back leaving the original
    /// untouched; and it can renumber rowids, which nothing here keys on, since
    /// `metric` and `ping_record` are WITHOUT ROWID and every other table
    /// declares its own primary key.
    ///
    /// In WAL mode the rewrite lands in the WAL first, so without the checkpoint
    /// the file on disk grows rather than shrinking.
    pub fn vacuum(&self) -> Result<i64> {
        self.flush_telemetry(true)?;
        let conn = self.conn();
        let file = main_file(&conn);
        let before = on_disk(&file);
        conn.execute_batch("VACUUM")?;
        // Best effort: the space is already reclaimed within the database, and a
        // checkpoint that cannot run now does not constitute a failed vacuum.
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok((before - on_disk(&file)).max(0))
    }

    /// What a file must satisfy before a single page of it is copied over the
    /// live database. Restore is the one operation here that destroys data, and
    /// the file behind it originates from a disk this hub knows nothing about.
    ///
    /// **Writes to `src`.** The migrations an older backup requires run here, on
    /// the upload, rather than after copying: everything that can fail does so
    /// while the live database is still untouched. The caller owns that file and
    /// deletes it in either case.
    pub fn check_backup(&self, src: &str) -> Result<()> {
        self.examine_backup(src, false)
    }

    /// [`Db::check_backup`] for an operator who has seen the backup fail the
    /// checksum it was taken with and asked for the restore regardless. That
    /// one gate stands open; every other in it still shuts.
    pub fn check_backup_insisting(&self, src: &str) -> Result<()> {
        self.examine_backup(src, true)
    }

    fn examine_backup(&self, src: &str, insist: bool) -> Result<()> {
        // Read-write rather than read-only: a plain copy of a running hub's
        // database is in WAL mode, and SQLite cannot open such a file read-only
        // without its -shm companion.
        let candidate = Connection::open(src)?;
        let health: String = candidate
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(|e| anyhow::anyhow!("not a readable SQLite database: {e}"))?;
        if health != "ok" {
            anyhow::bail!("the file is a damaged database: {health}");
        }
        // Pages are copied verbatim, so whatever schema the file carries becomes
        // the schema this hub runs its statements against. A view or trigger
        // where a table belongs would route every subsequent write through
        // externally supplied code.
        let plotted: i64 = candidate.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('view', 'trigger')",
            [],
            |r| r.get(0),
        )?;
        if plotted > 0 {
            anyhow::bail!("the file carries views or triggers, which a hub backup never does");
        }
        for table in TABLES {
            let found: i64 = candidate.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |r| r.get(0),
            )?;
            if found == 0 {
                anyhow::bail!("the file is not a hub backup: no {table} table");
            }
        }
        let version: i64 = candidate.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            anyhow::bail!(
                "the backup is from a newer hub (schema {version}, this one reads {SCHEMA_VERSION}); upgrade first"
            );
        }
        // The online backup API refuses a page size change while the destination
        // is in WAL mode; an explicit message is clearer than SQLITE_READONLY.
        let theirs: i64 = candidate.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let ours: i64 = self.conn().query_row("PRAGMA page_size", [], |r| r.get(0))?;
        if theirs != ours {
            anyhow::bail!("the backup uses a {theirs}-byte page, this database uses {ours}");
        }
        // Read and checked before the migrations below touch an older file:
        // the checksum describes the file as it was taken, which is the file
        // the operator is holding. A backup that carries none is from a build
        // before there was one, and the rest of this function is its whole
        // examination. A checksum read failure must abort recovery.
        if !insist {
            if let Some(recorded) = recorded_checksum(&candidate)? {
                if content_checksum(&candidate)? != recorded {
                    return Err(anyhow::Error::new(ChecksumMismatch));
                }
            }
        }
        // Brought up to this build's schema here, on the upload. Run after the
        // copy instead, a failed migration would leave the hub on a database it
        // could not use while reporting a failure to the panel -- the one
        // arrangement in which the restore has failed and the original data is
        // also gone.
        migrate(&candidate, version)?;
        // The migration lands in a -wal beside a backup taken from a running hub.
        // Checkpointed here so the copy below reads a single file.
        let _ = candidate.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));

        // Table names are not a schema. Pages are copied verbatim, so the columns
        // the file carries become the ones this hub's statements run against, and
        // eight correctly named tables holding the wrong columns pass every gate
        // above while leaving the database unusable.
        //
        // Compared against a database this build creates for itself, so there is
        // no second column list to keep in step with `SCHEMA`. Names are compared
        // as sets rather than as stored DDL: a migrated old backup reaches the
        // same columns through `ALTER TABLE`, whose text never matches a fresh
        // `CREATE TABLE`. Extra columns are ignored.
        let reference = Connection::open_in_memory()?;
        reference.execute_batch(SCHEMA)?;
        migrate(&reference, SCHEMA_VERSION)?;
        for table in TABLES {
            let want = columns_of(&reference, table)?;
            let got = columns_of(&candidate, table)?;
            let mut missing: Vec<&str> = want.difference(&got).map(String::as_str).collect();
            if !missing.is_empty() {
                missing.sort_unstable();
                anyhow::bail!("the file's {table} table is missing {}", missing.join(", "));
            }
        }
        migrate_legacy_theme_settings(&candidate)?;
        let _ = candidate.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok(())
    }

    /// Copies a checked backup over the live database page by page through
    /// SQLite's online backup API: the destination retains its file, permissions
    /// and journal mode, and a partial failure rolls back rather than leaving
    /// half a database behind.
    ///
    /// Call [`Db::check_backup`] first, as it is what brings `src` to this
    /// build's schema. Once the copy has been made the live database is the
    /// backup's, and this returns `Ok` whatever the small bookkeeping after it
    /// manages: a `Err` here would tell the caller that nothing was restored.
    /// Like the other two, this reads and writes the whole file and belongs off
    /// the runtime.
    pub fn restore_from(&self, src: &str) -> Result<()> {
        let _flush_guard = self.flush_lock.write().unwrap_or_else(|e| e.into_inner());
        let mut conn = self.conn();
        // The ids this database has already issued, read before the backup's
        // setting table replaces it: an id handed out after the backup was
        // taken may still be named by in-memory state, and the restored
        // high mark must not fall behind it.
        let current: Vec<(&'static str, i64)> = Self::ID_TABLES
            .iter()
            .map(|&table| Ok((table, Self::issued(&conn, table)?)))
            .collect::<Result<_>>()?;
        conn.restore(rusqlite::MAIN_DB, src, None::<fn(rusqlite::backup::Progress)>)?;
        // From here on the live database is the backup's. Whatever the
        // bookkeeping below does, that is what the caller must hear: reported
        // as a failure, a restore that had in fact happened left the caller
        // skipping what must follow one -- old sessions and agents cleared --
        // and the operator free to try again onto a database already replaced.
        let bookkeeping = || -> Result<()> {
            for (table, mark) in current {
                let restored = Self::issued(&conn, table)?;
                let kept = restored.max(mark);
                if kept != restored {
                    conn.execute(
                        "INSERT INTO setting (key, value) VALUES (?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        params![format!("{table}_id_issued"), kept.to_string()],
                    )?;
                }
            }
            // What the copy said about itself stopped being true of this database
            // at the first write after the copy, and nothing here reads it: each
            // backup computes its own. Removed so that a plain file copy of this
            // database -- taken outside the panel, never checksummed -- is not
            // refused as changed when it is restored.
            conn.execute("DELETE FROM setting WHERE key=?1", [CHECKSUM_KEY])?;
            Ok(())
        };
        if let Err(e) = bookkeeping() {
            tracing::warn!("database restored, but the bookkeeping after the copy failed: {e:#}");
        }
        // Reload in-memory telemetry cache from the restored database and discard
        // any pre-restore buffered rows.
        let traffic = load_all_traffic(&conn)?;
        let mut buf = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        *buf = TelemetryBuffer { traffic, ..Default::default() };
        Ok(())
    }

    // ---- sessions ----

    pub fn create_session(&self, token_hash: &str, expires_at: i64, ip: &str) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO session (token_hash, ip, expires_at) VALUES (?1, ?2, ?3)",
            params![token_hash, ip, expires_at],
        )?;
        Ok(())
    }

    pub fn session_valid(&self, token_hash: &str) -> bool {
        self.read()
            .query_row(
                "SELECT 1 FROM session WHERE token_hash=?1 AND expires_at > ?2",
                params![token_hash, Utc::now().timestamp()],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Live sessions, newest first, each with the address it was issued from.
    /// Expired rows are filtered here rather than left to `expire_sessions`,
    /// which sweeps only once an hour.
    pub fn sessions(&self) -> Result<Vec<(String, i64, String)>> {
        let conn = self.read();
        let mut stmt = conn.prepare(
            "SELECT token_hash, expires_at, ip FROM session WHERE expires_at > ?1 ORDER BY expires_at DESC",
        )?;
        let rows = stmt
            .query_map([Utc::now().timestamp()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    pub fn drop_session(&self, token_hash: &str) -> Result<()> {
        self.conn().execute("DELETE FROM session WHERE token_hash=?1", [token_hash])?;
        Ok(())
    }

    /// Invalidates every login. Used when the admin password changes.
    pub fn drop_all_sessions(&self) -> Result<()> {
        self.conn().execute("DELETE FROM session", [])?;
        Ok(())
    }

    pub fn expire_sessions(&self) -> Result<()> {
        self.conn().execute("DELETE FROM session WHERE expires_at <= ?1", [Utc::now().timestamp()])?;
        Ok(())
    }
}

/// Turns one finished bucket into a row per probe, stamped with the bucket's
/// start so every series lands on the same grid.
///
/// Median rather than mean: one SYN retransmit is tens of milliseconds and would
/// drag a mean, and it is the reading that is wrong rather than the link.
///
/// `latency` is null when an entire bucket timed out. `loss` is the percentage
/// that did, included only when non-zero -- a healthy day is 2,880 rows, and
/// `"loss":0` on each would add 29 kB of nothing. Rounded up, so that the absence
/// of a `loss` key means no timeouts occurred: truncating would report a bucket
/// that lost 1 of 180 as clean.
fn close_bucket(out: &mut Vec<serde_json::Value>, open: &mut Vec<(i64, Vec<i64>, i64)>, ts: i64) {
    // Ordered by probe rather than by which answered first in this bucket, since
    // the chart shades its lines by arrival order.
    open.sort_unstable_by_key(|(task, ..)| *task);
    for (task, mut answered, lost) in open.drain(..) {
        answered.sort_unstable();
        let middle = match answered.len() {
            0 => None,
            n if n % 2 == 1 => Some(answered[n / 2]),
            // saturating rather than plain addition: two near-i64::MAX latencies
            // from a lying agent would wrap in release builds, which have overflow
            // checks off, and name a middle that is lower than both ends.
            n => {
                let a = answered[n / 2 - 1];
                let b = answered[n / 2];
                Some(a + (b - a) / 2)
            }
        };
        let mut row = serde_json::json!({"task_id": task, "ts": ts, "latency": middle});
        // Only when the bucket actually varied. At the hour and six-hour windows a
        // bucket holds one sample, and a band would be a zero-height ribbon under
        // every line.
        if let (Some(lo), Some(hi)) = (answered.first(), answered.last()) {
            if hi > lo {
                row["band"] = serde_json::json!([lo, hi]);
            }
        }
        if lost > 0 {
            let total = answered.len() as i64 + lost;
            row["loss"] = ((100 * lost + total - 1) / total).into();
        }
        out.push(row);
    }
}

fn row_to_node(r: &rusqlite::Row<'_>) -> Node {
    let s = |i: &str| r.get::<_, String>(i).unwrap_or_default();
    let n = |i: &str| r.get::<_, i64>(i).unwrap_or(0);
    Node {
        id: n("id"),
        name: s("name"),
        public: r.get::<_, bool>("public").unwrap_or(true),
        sort: n("sort"),
        price: r.get::<_, f64>("price").unwrap_or(0.0),
        currency: s("currency"),
        billing_cycle: s("billing_cycle"),
        expires_at: r.get::<_, Option<String>>("expires_at").unwrap_or(None),
        remark: s("remark"),
        traffic_limit: n("traffic_limit"),
        traffic_mode: s("traffic_mode"),
        traffic_reset_day: n("traffic_reset_day") as u32,
        hostname: s("hostname"),
        os: s("os"),
        kernel: s("kernel"),
        arch: s("arch"),
        virt: s("virt"),
        cpu_name: s("cpu_name"),
        cpu_cores: n("cpu_cores"),
        mem_total: n("mem_total"),
        swap_total: n("swap_total"),
        disk_total: n("disk_total"),
        agent_version: s("agent_version"),
        ip: s("ip"),
        ipv4: s("ipv4"),
        ipv6: s("ipv6"),
        country: s("country"),
        last_seen: n("last_seen"),
        notify: n("notify") != 0,
        auto_renew: n("auto_renew") != 0,
        down_since: n("down_since"),
        token: s("token"),
        tag: s("tag"),
        node_group: s("node_group"),
    }
}

/// Start of the billing period containing `today`, given a reset day of month.
/// A reset day past the end of a short month lands on that month's last day.
pub fn period_start(today: NaiveDate, reset_day: u32) -> NaiveDate {
    let day = reset_day.clamp(1, 31);
    let clamped = |y: i32, m: u32| {
        let last =
            NaiveDate::from_ymd_opt(if m == 12 { y + 1 } else { y }, if m == 12 { 1 } else { m + 1 }, 1)
                .unwrap()
                .pred_opt()
                .unwrap()
                .day();
        NaiveDate::from_ymd_opt(y, m, day.min(last)).unwrap()
    };
    let this = clamped(today.year(), today.month());
    if today >= this {
        this
    } else if today.month() == 1 {
        clamped(today.year() - 1, 12)
    } else {
        clamped(today.year(), today.month() - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Db {
        Db::open(":memory:").unwrap()
    }

    /// PRAGMA settings are per connection, so a value read through any other
    /// handle proves nothing about the one the hub writes through.
    #[test]
    fn the_tuning_pragmas_reach_the_connection_the_hub_uses() {
        let db = db();
        let conn = db.conn();
        let read = |p: &str| conn.query_row(&format!("PRAGMA {p}"), [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(read("cache_size"), -8192, "8 MiB of page cache");
        assert_eq!(read("wal_autocheckpoint"), 1024);
        assert_eq!(read("journal_size_limit"), 4_194_304);
        assert_eq!(read("busy_timeout"), 5_000);
    }

    /// A real file, since these three tests exist to exercise what happens to
    /// one. Removed by the test that created it.
    struct Scratch(String);

    impl Scratch {
        fn new() -> Self {
            Self(
                std::env::temp_dir()
                    .join(format!("monitor-test-{}.db", rand::random::<u64>()))
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm", ".copy"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0));
            }
        }
    }

    /// Backup and restore are the two operations that can lose every row in the
    /// database, so this exercises the whole path: take a copy, modify the live
    /// database, restore the copy, and confirm the change is gone.
    #[test]
    fn a_backup_restores_the_database_it_was_taken_from() {
        let scratch = Scratch::new();
        let copy = format!("{}.copy", scratch.0);
        let db = Db::open(&scratch.0).unwrap();
        let kept =
            db.create_node(&Node { name: "backed-up".into(), ..Default::default() }, "token-kept").unwrap();
        db.backup_into(&copy).unwrap();

        // Everything after the copy must disappear on restore, including a node
        // that reclaimed the deleted one's id.
        db.delete_node(kept).unwrap();
        db.create_node(&Node { name: "after".into(), ..Default::default() }, "token-after").unwrap();

        db.check_backup(&copy).unwrap();
        db.restore_from(&copy).unwrap();
        let back = db.nodes().unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!((back[0].name.as_str(), back[0].token.as_str()), ("backed-up", "token-kept"));
        assert!(db.node_by_token("token-after").unwrap().is_none(), "the row made after the copy is gone");

        // The connection remains the hub's: it can write, it is on the schema this
        // build expects, and it retains the journal mode the hub opened with --
        // the copy `VACUUM INTO` wrote is not in WAL mode.
        node(&db, 1);
        let conn = db.conn();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(),
            SCHEMA_VERSION
        );
        assert_eq!(conn.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0)).unwrap(), "wal");
        drop(conn);
        let _ = std::fs::remove_file(&copy);
    }

    /// The upload behind restore is an externally supplied file. Each case here
    /// is a way for it not to be a hub backup, and every one must be caught
    /// before a single page is copied over live data.
    #[test]
    fn restore_refuses_anything_that_is_not_a_backup_of_this_hub() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let bad = format!("{}.copy", scratch.0);

        std::fs::write(&bad, b"this is not a database at all").unwrap();
        assert!(db.check_backup(&bad).is_err(), "not SQLite");

        let _ = std::fs::remove_file(&bad);
        let empty = Connection::open(&bad).unwrap();
        empty.execute_batch("CREATE TABLE unrelated (a)").unwrap();
        assert!(db.check_backup(&bad).is_err(), "SQLite, but not this schema");

        // A file carrying its own code where a table belongs: the restore copies
        // pages, so that schema would become the one the hub runs every statement
        // against.
        empty.execute_batch(&SCHEMA.replace("PRAGMA journal_mode = WAL;", "")).unwrap();
        empty
            .execute_batch(
                "DROP TABLE session; CREATE VIEW session AS SELECT 1 AS token_hash, 2 AS expires_at",
            )
            .unwrap();
        assert!(db.check_backup(&bad).is_err(), "a view where a table belongs");

        // Eight tables with the right names and none of the right columns. Every
        // gate above passes: it is a healthy SQLite file, it carries no view or
        // trigger, all eight names are present, it stamps itself with this build's
        // version and uses the same page size. Restoring copies pages, so those
        // columns would become the ones the hub runs every statement against,
        // leaving the panel reporting a failed restore over a database already
        // replaced.
        let _ = std::fs::remove_file(&bad);
        let shaped = Connection::open(&bad).unwrap();
        for table in TABLES {
            shaped.execute_batch(&format!("CREATE TABLE {table} (x TEXT)")).unwrap();
        }
        shaped.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).unwrap();
        // Which table fails first follows the order of TABLES and is incidental;
        // naming the table and the columns is what matters.
        let refused = db.check_backup(&bad).unwrap_err().to_string();
        assert!(refused.contains("table is missing"), "{refused}");

        // From a hub carrying a schema this build has never seen.
        let _ = std::fs::remove_file(&bad);
        let newer = Connection::open(&bad).unwrap();
        newer.execute_batch(SCHEMA).unwrap();
        newer.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1)).unwrap();
        assert!(db.check_backup(&bad).is_err(), "from a newer hub");

        newer.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).unwrap();
        db.check_backup(&bad).unwrap();
    }

    /// `PRAGMA integrity_check` reads structure, and a value changed in place
    /// leaves the structure intact: a backup whose contents had changed after
    /// it was taken used to restore as readily as a sound one, replacing the
    /// live database with a file nobody had vouched for. The backup now
    /// carries a checksum of its own rows.
    #[test]
    fn a_backup_whose_contents_changed_after_it_was_taken_is_told_apart() {
        let scratch = Scratch::new();
        let copy = format!("{}.copy", scratch.0);
        let db = Db::open(&scratch.0).unwrap();
        let id = node(&db, 1);
        db.backup_into(&copy).unwrap();

        // The copy records it, and it is a checksum of the copy's own rows.
        let taken = Connection::open(&copy).unwrap();
        let recorded: String =
            taken.query_row("SELECT value FROM setting WHERE key=?1", [CHECKSUM_KEY], |r| r.get(0)).unwrap();
        assert_eq!(recorded.len(), 64, "a sha256, in hex");
        assert_eq!(recorded, content_checksum(&taken).unwrap());
        // Only the copy carries it.
        assert_eq!(db.get(CHECKSUM_KEY), None, "the live database does not");
        drop(taken);
        db.check_backup(&copy).unwrap();

        // A value changed in place: a healthy file by every structural measure,
        // which is the case the checksum exists for.
        let edited = Connection::open(&copy).unwrap();
        edited.execute("UPDATE node SET remark = 'edited after the backup' WHERE id = ?1", [id]).unwrap();
        let health: String = edited.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
        assert_eq!(health, "ok", "and that is why structure alone could not tell");
        let refused = db.check_backup(&copy).unwrap_err();
        assert!(
            refused.root_cause().downcast_ref::<ChecksumMismatch>().is_some(),
            "refused for this reason, and so as the panel can tell: {refused:#}"
        );
        // A row added afterwards is a change like any other.
        edited
            .execute("INSERT INTO session (token_hash, ip, expires_at) VALUES ('added', '', 0)", [])
            .unwrap();
        assert!(
            db.check_backup(&copy).unwrap_err().root_cause().downcast_ref::<ChecksumMismatch>().is_some(),
            "a row added after the backup"
        );
        // The operator's answer opens this one gate and no other: the file is
        // examined like any other, then restored as it is.
        db.check_backup_insisting(&copy).unwrap();
        drop(edited);

        // The recorded value itself tampered with.
        let _ = std::fs::remove_file(&copy);
        db.backup_into(&copy).unwrap();
        let tampered = Connection::open(&copy).unwrap();
        tampered
            .execute("UPDATE setting SET value = 'not the checksum' WHERE key = ?1", [CHECKSUM_KEY])
            .unwrap();
        drop(tampered);
        assert!(db
            .check_backup(&copy)
            .unwrap_err()
            .root_cause()
            .downcast_ref::<ChecksumMismatch>()
            .is_some());

        // A backup from a build before the checksum existed carries none, and
        // is examined as it always was: on its structure.
        let _ = std::fs::remove_file(&copy);
        db.backup_into(&copy).unwrap();
        let older = Connection::open(&copy).unwrap();
        older
            .execute_batch(&format!(
                "DELETE FROM setting WHERE key = '{CHECKSUM_KEY}';
                 UPDATE node SET remark = 'changed, with nothing to compare against'"
            ))
            .unwrap();
        drop(older);
        db.check_backup(&copy).unwrap();

        // Once restored, the copy's claim about itself is not kept: this
        // database moves on from its first write, and each backup hashes its
        // own rows.
        let _ = std::fs::remove_file(&copy);
        db.backup_into(&copy).unwrap();
        db.check_backup(&copy).unwrap();
        db.restore_from(&copy).unwrap();
        assert_eq!(db.get(CHECKSUM_KEY), None, "not carried into the live database");
        let _ = std::fs::remove_file(&copy);
    }

    /// The checksum reads every table a backup carries -- one left out would be
    /// a table whose changes go unnoticed -- and follows the rows and nothing
    /// else.
    #[test]
    fn the_checksum_reads_every_table_a_backup_carries_and_follows_its_rows() {
        let mut read: Vec<&str> = CHECKSUM_ORDER.iter().map(|(table, _)| *table).collect();
        read.sort_unstable();
        let mut carried = TABLES.to_vec();
        carried.sort_unstable();
        assert_eq!(read, carried);

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&SCHEMA.replace("PRAGMA journal_mode = WAL;", "")).unwrap();
        let empty = content_checksum(&db).unwrap();
        db.execute("INSERT INTO node (name, token, created_at) VALUES ('n', 'tok', 1)", []).unwrap();
        let with_node = content_checksum(&db).unwrap();
        assert_ne!(empty, with_node, "a row added is seen");
        db.execute("UPDATE node SET remark = 'changed'", []).unwrap();
        assert_ne!(with_node, content_checksum(&db).unwrap(), "and so is a value changed in place");
        let before = content_checksum(&db).unwrap();
        db.execute("INSERT INTO setting (key, value) VALUES (?1, 'whatever')", [CHECKSUM_KEY]).unwrap();
        assert_eq!(before, content_checksum(&db).unwrap(), "the checksum's own row is outside it");
    }

    /// The checksum is a file format. A backup records one, and whichever
    /// build reads the backup later has to arrive at the same digest from the
    /// same rows -- or refuse a sound backup as changed. So the digest of one
    /// small database holding every kind of value is pinned here, on a value
    /// the build that introduced the checksum (`v1.6.10`) was verified to
    /// produce for it, and a change to the encoding fails in this file rather
    /// than on a backup years later.
    ///
    /// Rows only: no page layout, no first-run settings and no session rows,
    /// which differ from one hub to the next.
    #[test]
    fn the_checksum_of_one_database_is_the_same_on_every_build() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(&SCHEMA.replace("PRAGMA journal_mode = WAL;", "")).unwrap();
        // The legacy digest covers exactly the pre-v8 columns. Restore
        // verifies it before migrations add the two generation columns.
        db.execute_batch(
            "ALTER TABLE ping_task DROP COLUMN successor; ALTER TABLE ping_task DROP COLUMN retired_at;",
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO setting (key, value) VALUES ('a', ''), ('b', 'plain'), ('c', x'00ff10'), \
                                  ('backup_checksum', 'whatever a previous backup left here');
             INSERT INTO setting (key, value) VALUES ('z', '中文 \"quotes\" and a newline\nin the middle');
             INSERT INTO node (id, name, token, created_at, price, remark, expires_at, public) \
                                  VALUES (1, 'n', 'tok', 1, 2.5, '', NULL, 1);
             INSERT INTO node (id, name, token, created_at, price, sort, public) VALUES (2, 'n2', 'tok2', -5, -0.125, -9, 1);
             INSERT INTO traffic (node_id, boot_id, total_rx) VALUES (1, 'boot', 9007199254740993), (2, '', -1);
             INSERT INTO metric VALUES (1, 60, 0.0, 0, 0, 0, 0, 0, 0, 0, 0);
             INSERT INTO ping_task (id, name, target, interval) VALUES (3, 'p', '1.1.1.1:443', 60);
             INSERT INTO ping_node VALUES (3, 1), (3, 2);
             INSERT INTO ping_record VALUES (1, 3, 60, -1), (1, 3, 120, 25);
             INSERT INTO session (token_hash, ip, expires_at) VALUES ('h', '', 0);",
        )
        .unwrap();
        // Checked against the build that introduced the checksum: offered this
        // database with this value recorded, `v1.6.10` restored it unforced.
        assert_eq!(
            content_checksum(&db).unwrap(),
            "77e0a24516dc9104945a94c456b6b02515b73859bc12e02827892d39d2320c9f"
        );
    }

    /// `oldest` is what the data page compares against the retention window, so it
    /// must span both pruned tables rather than whichever happens to have rows.
    #[test]
    fn stats_report_the_earliest_history_row_and_the_window_it_is_kept_for() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = node(&db, 1);
        let now = Utc::now().timestamp();

        assert_eq!(db.stats().unwrap()["oldest"], serde_json::Value::Null, "no history, no start");
        assert_eq!(db.stats().unwrap()["retention"], 7, "an unset window is the default");

        db.insert_metric(id, now - 3 * 86_400, &serde_json::json!({"cpu": 1.0})).unwrap();
        assert_eq!(db.stats().unwrap()["oldest"], now - 3 * 86_400);

        // Older, and in the other table: the earlier of the two prevails. The probe
        // must be assigned, or the result is not this node's to file.
        let task = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![id],
            })
            .unwrap();
        db.insert_ping(id, task, now - 9 * 86_400, 12).unwrap();
        assert_eq!(db.stats().unwrap()["oldest"], now - 9 * 86_400);

        // Another node with older metrics, and a third with no history at all:
        // the earliest row anywhere wins, whichever node and table it is on.
        let late = node(&db, 1);
        let _bare = node(&db, 1);
        db.insert_metric(late, now - 12 * 86_400, &serde_json::json!({"cpu": 1.0})).unwrap();
        assert_eq!(db.stats().unwrap()["oldest"], now - 12 * 86_400);

        db.prune(10, 10).unwrap();
        assert_eq!(db.stats().unwrap()["oldest"], now - 9 * 86_400, "what pruning leaves is what is dated");

        db.set("retention_metrics_days", "9999").unwrap();
        assert_eq!(db.stats().unwrap()["retention"], 3_650, "a stored window is still clamped");
    }

    /// Deleted rows leave free pages behind; only a rebuild returns them to the
    /// filesystem, and in WAL mode only after the checkpoint.
    #[test]
    fn vacuum_gives_the_deleted_pages_back_to_the_filesystem() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = node(&db, 1);
        let now = Utc::now().timestamp();
        let sample = serde_json::json!({"cpu": 1.0, "mem_used": 1, "swap_used": 1, "disk_used": 1,
            "net_rx": 1, "net_tx": 1, "tcp": 1, "udp": 1, "procs": 1});
        // Every row strictly before `now`: `prune(0)` cuts at its own `Utc::now()`,
        // and `ts < cutoff` would spare a row stamped in the same second the prune
        // runs.
        for i in 1..=20_000 {
            db.insert_metric(id, now - i, &sample).unwrap();
        }
        let _ = db.conn().query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        let fat = on_disk(&scratch.0);
        db.prune(0, 0).unwrap();

        let freed = db.vacuum().unwrap();
        assert!(freed > 0, "a vacuum after deleting 20 000 rows has to return space");
        assert!(on_disk(&scratch.0) < fat);
        assert_eq!(db.stats().unwrap()["rows"]["metric"], 0);
        assert_eq!(db.nodes().unwrap().len(), 1, "vacuum keeps the rows that are left");
    }

    fn node(db: &Db, reset_day: u32) -> i64 {
        let token = format!("token-{}", rand::random::<u32>());
        db.create_node(
            &Node { name: format!("n-{token}"), traffic_reset_day: reset_day, ..Default::default() },
            &token,
        )
        .unwrap()
    }

    /// The country is derived from the address, so it must be dropped the moment
    /// the address no longer matches -- and only then, or every reconnect would
    /// spend an outbound request repeating a settled lookup.
    #[test]
    fn a_country_outlives_a_reconnect_and_dies_with_the_address_it_came_from() {
        let db = db();
        let id = node(&db, 1);
        let facts = serde_json::json!({"hostname": "h"});
        let save = |ip: &str| db.save_facts(id, &facts, ip).unwrap();
        let stored = || db.node(id).unwrap().unwrap().country;

        assert!(save("198.51.100.4"), "a node with no country is owed a lookup");
        db.set_country(id, "US", "198.51.100.4").unwrap();
        assert!(!save("198.51.100.4"), "the same address asks nothing a second time");
        assert_eq!(stored(), "US");
        assert!(save("203.0.113.9"), "a new address is a new question");
        assert_eq!(stored(), "", "and the answer to the old one is gone");

        // A lookup issued for the old address, arriving after the move.
        db.set_country(id, "US", "198.51.100.4").unwrap();
        assert_eq!(stored(), "", "an answer about an address the node has left is dropped");
        db.set_country(id, "JP", "203.0.113.9").unwrap();
        assert_eq!(stored(), "JP", "the answer about the address it is at now lands");
    }

    #[test]
    fn traffic_survives_a_reboot_instead_of_resetting() {
        let db = db();
        let id = node(&db, 1);

        // The first report only establishes the baseline.
        let t = db.accumulate(id, "boot-a", Some((5_000, 3_000))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (0, 0));

        let t = db.accumulate(id, "boot-a", Some((9_000, 6_000))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (4_000, 3_000));

        // Reboot: a new boot_id with counters restarting near zero. The total must
        // not fall back to the fresh value, and the 700 bytes moved before the
        // first report are not booked, nothing having measured them.
        let t = db.accumulate(id, "boot-b", Some((700, 400))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (4_000, 3_000), "a reboot must not reset the total");

        // Counting resumes from the new baseline.
        let t = db.accumulate(id, "boot-b", Some((1_700, 900))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (5_000, 3_500));
        assert_eq!((t.month_rx, t.month_tx), (5_000, 3_500));
    }

    /// One install command pasted onto a second machine: both agents answer for
    /// the same node and evict each other, so the hub sees two boot_ids
    /// alternating, each with its own lifetime counter. Booking those would add
    /// roughly 180 GB per swap to a total that only increases.
    #[test]
    fn two_machines_sharing_one_token_cannot_inflate_the_total() {
        let db = db();
        let id = node(&db, 1);
        let (a, b) = (100_000_000_000, 80_000_000_000); // two lifetime counters

        db.accumulate(id, "boot-a", Some((a, a))).unwrap();
        let t = db.accumulate(id, "boot-a", Some((a + 1_000, a + 1_000))).unwrap();
        assert_eq!(t.total_rx, 1_000, "the real machine's own traffic still counts");

        // Every swap presents a boot_id with no baseline, so every swap books
        // nothing.
        for round in 0..3 {
            db.accumulate(id, "boot-b", Some((b + round, b + round))).unwrap();
            db.accumulate(id, "boot-a", Some((a + 1_000 + round, a + 1_000 + round))).unwrap();
        }
        let t = db.all_traffic()[&id].clone();
        assert!(t.total_rx < 10_000, "six swaps booked {} bytes, not a lifetime counter", t.total_rx);
    }

    #[test]
    fn a_shrinking_reading_re_aligns_instead_of_re_counting_history() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", Some((10_000, 10_000))).unwrap();
        let t = db.accumulate(id, "boot-a", Some((12_000, 12_000))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_000, 2_000));

        // The same boot with a reduced reading: an interface included in the sum
        // has gone, so this is the remainder of the machine's history rather than
        // new bytes.
        let t = db.accumulate(id, "boot-a", Some((500, 500))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_000, 2_000));

        // Aligned to the smaller baseline, counting resumes from there.
        let t = db.accumulate(id, "boot-a", Some((900, 900))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_400, 2_400));

        // A new boot realigns identically, for the same reason: it has no baseline
        // either.
        let t = db.accumulate(id, "boot-b", Some((300, 300))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_400, 2_400));

        // One direction shrinking does not deprive the other of its increment.
        let t = db.accumulate(id, "boot-b", Some((100, 900))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_400, 3_000));
    }

    /// The two counters that restart on their own schedules, against a total that
    /// never does. Each derives from its own stored date, so a rollover must leave
    /// the other untouched.
    #[test]
    fn day_and_month_restart_independently_while_the_total_keeps_climbing() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", Some((0, 0))).unwrap();
        let t = db.accumulate(id, "boot-a", Some((8_000, 4_000))).unwrap();
        assert_eq!((t.day_rx, t.day_tx), (8_000, 4_000));
        assert_eq!((t.month_rx, t.month_tx), (8_000, 4_000));

        // Midnight passes, forced through the stored date the rollover reads.
        db.flush_telemetry(false).unwrap();
        db.conn().execute("UPDATE traffic SET day_start='1999-01-01' WHERE node_id=?1", [id]).unwrap();
        db.reload_node_traffic(&db.conn(), id).unwrap();
        let t = db.accumulate(id, "boot-a", Some((9_500, 4_600))).unwrap();
        assert_eq!((t.day_rx, t.day_tx), (1_500, 600), "a new day counts only this report's delta");
        assert_eq!(t.month_rx, 9_500, "the month is not a day");
        assert_eq!(t.total_rx, 9_500, "and the total is neither");

        // The billing period then rolls over, partway through that same day.
        db.flush_telemetry(false).unwrap();
        db.conn().execute("UPDATE traffic SET month_start='1999-01-01' WHERE node_id=?1", [id]).unwrap();
        db.reload_node_traffic(&db.conn(), id).unwrap();
        let t = db.accumulate(id, "boot-a", Some((10_000, 4_700))).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (500, 100), "a new period counts only this report's delta");
        assert_eq!((t.day_rx, t.day_tx), (2_000, 700), "the day carries on across a billing rollover");
        assert_eq!(t.total_rx, 10_000, "lifetime total is untouched by either rollover");
    }

    /// The other half of the rollover: the counters restart on the node's next
    /// report, so a node silent since before a boundary still holds the previous
    /// period's bytes on disk. The read side must not return those.
    #[test]
    fn a_node_that_went_quiet_before_a_boundary_reads_as_zero_this_period() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", Some((0, 0))).unwrap();
        db.accumulate(id, "boot-a", Some((8_000, 4_000))).unwrap();
        assert_eq!(db.all_traffic()[&id].day_rx, 8_000, "still today, so it still counts");

        // Offline across both boundaries, with no report to restart either.
        db.flush_telemetry(false).unwrap();
        db.conn()
            .execute(
                "UPDATE traffic SET day_start='1999-01-01', month_start='1999-01-01' WHERE node_id=?1",
                [id],
            )
            .unwrap();
        db.reload_node_traffic(&db.conn(), id).unwrap();
        let t = db.all_traffic()[&id].clone();
        assert_eq!((t.day_rx, t.day_tx), (0, 0), "yesterday's bytes are not today's");
        assert_eq!((t.month_rx, t.month_tx), (0, 0), "last period's bytes are not this period's");
        assert_eq!(t.month_start, period_start(Local::now().date_naive(), 1).to_string());
        assert_eq!((t.total_rx, t.total_tx), (8_000, 4_000), "the lifetime total never resets");
    }

    #[test]
    fn period_start_handles_short_months_and_wraparound() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        // Reset on the 15th, today the 20th: the current month.
        assert_eq!(period_start(d(2026, 3, 20), 15), d(2026, 3, 15));
        // The reset day itself counts as the start of the new period.
        assert_eq!(period_start(d(2026, 3, 15), 15), d(2026, 3, 15));
        // Before the reset day the period began in the previous month.
        assert_eq!(period_start(d(2026, 3, 10), 15), d(2026, 2, 15));
        // January rolls back into the previous year.
        assert_eq!(period_start(d(2026, 1, 10), 15), d(2025, 12, 15));
        // Day 31 in February clamps to the 28th; 2028 is a leap year.
        assert_eq!(period_start(d(2026, 2, 28), 31), d(2026, 2, 28));
        assert_eq!(period_start(d(2028, 2, 29), 31), d(2028, 2, 29));
    }

    #[test]
    fn deleting_a_node_takes_its_data_with_it() {
        let db = db();
        let id = node(&db, 1);
        let probe =
            |nodes| PingTask { id: 0, name: "cm".into(), target: "1.1.1.1:443".into(), interval: 60, nodes };
        let task = db.save_ping_task(&probe(vec![id])).unwrap();
        db.accumulate(id, "b", Some((10, 10))).unwrap();
        db.insert_metric(id, 1, &serde_json::json!({"cpu": 1.0})).unwrap();
        db.insert_ping(id, task, 1, 42).unwrap();
        db.delete_node(id).unwrap();
        assert!(db.node(id).unwrap().is_none());
        assert_eq!(db.metrics(id, 0, 60).unwrap().len(), 0);
        assert!(!db.all_traffic().contains_key(&id));

        // `ping_record` has no foreign key to cascade through, so the sweep in
        // `delete_node` is what clears it. A fresh node now receives a fresh id
        // rather than the deleted one -- see `next_id` -- but the sweep must
        // hold regardless: whatever lands on this id later starts with no
        // history of the machine before it.
        let fresh = node(&db, 1);
        assert_ne!(fresh, id, "a deleted node's id is not handed to the next one");
        db.save_ping_task(&PingTask { id: task, nodes: vec![fresh], ..probe(vec![]) }).unwrap();
        assert!(db.ping_records(fresh, 0, 60).unwrap().0.is_empty(), "and it starts with no history");
        // The sweep is also what keeps the deleted node's own rows gone.
        assert!(db.ping_records(id, 0, 60).unwrap().0.is_empty(), "the deleted node keeps no history");
    }

    /// The mirror of the sweep above, on the other key of the same table. The
    /// chart selects on a node's assignments, so a removed probe's samples left
    /// behind would reappear under a later probe's name with its timeouts
    /// folded into the new loss figure. Ids are no longer reused, but the
    /// sweep must hold regardless.
    #[test]
    fn deleting_a_probe_takes_its_history_with_it() {
        let db = db();
        let id = node(&db, 1);
        let probe = |name: &str| PingTask {
            id: 0,
            name: name.into(),
            target: "1.1.1.1:443".into(),
            interval: 60,
            nodes: vec![id],
        };
        let old = db.save_ping_task(&probe("tokyo")).unwrap();
        db.insert_ping(id, old, 1, 999).unwrap();
        db.delete_ping_task(old).unwrap();

        let fresh = db.save_ping_task(&probe("singapore")).unwrap();
        assert_ne!(fresh, old, "a deleted probe's id is not handed to the next one");
        assert!(db.ping_records(id, 0, 60).unwrap().0.is_empty(), "and it starts with no history");
    }

    /// Counted directly from the table rather than read back through
    /// `ping_records`: that query filters on the node's assignments, so a row
    /// written under a probe it does not have is invisible to it. An assertion
    /// made through it therefore could not fail for the write this test exists to
    /// prevent.
    #[test]
    fn a_result_for_a_probe_this_node_does_not_have_is_not_stored() {
        let db = db();
        let mine = node(&db, 1);
        let other = node(&db, 1);
        let rows = || db.conn().query_row("SELECT COUNT(*) FROM ping_record", [], |r| r.get::<_, i64>(0));
        let task = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![mine],
            })
            .unwrap();

        db.insert_ping(mine, task, 1, 42).unwrap();
        db.flush_telemetry(true).unwrap();
        assert_eq!(rows().unwrap(), 1, "the node the probe is assigned to files its own result");

        // A probe that exists but belongs to another node, and ids naming no probe
        // at all: what a node token can place on the wire.
        db.insert_ping(other, task, 1, 42).unwrap();
        for invented in [7, 999_999, i64::from(i32::MAX) + 1] {
            db.insert_ping(mine, invented, 1, 42).unwrap();
        }
        db.flush_telemetry(true).unwrap();
        assert_eq!(rows().unwrap(), 1, "nothing else reaches the table");

        // Deleting the probe also ends its node's results, so one already in flight
        // cannot land after the sweep and be inherited by the next probe to take
        // the id.
        db.delete_ping_task(task).unwrap();
        db.insert_ping(mine, task, 2, 42).unwrap();
        db.flush_telemetry(true).unwrap();
        assert_eq!(rows().unwrap(), 0, "a late result for a deleted probe is dropped");
    }

    /// The strings in a `hello` come from an unvouched machine, and six of them go
    /// straight into the frame pushed to the public page every two seconds, so
    /// their length cannot be the node's to choose. `api` enforces the same bound
    /// on the one string `agent_register` accepts.
    #[test]
    fn facts_from_an_unvouched_machine_cannot_choose_their_own_length() {
        let db = db();
        let id = node(&db, 1);
        db.save_facts(id, &serde_json::json!({"os": "A".repeat(10_000), "hostname": "x\u{7}y"}), "ip")
            .unwrap();
        let stored = db.node(id).unwrap().unwrap();
        assert_eq!(stored.os.chars().count(), 128);
        assert_eq!(stored.hostname, "xy", "control characters break the panel's rows");
    }

    /// A correction must survive the node's return. `all_traffic` gates the month
    /// figures on the period they were written for, and `accumulate` restarts the
    /// counter when the stored period is stale, so a correction left under the
    /// previous period would read as zero and then be discarded.
    #[test]
    fn a_month_correction_is_stamped_with_the_period_it_was_made_in() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", Some((0, 0))).unwrap();
        // A node silent since before its reset day still holds the old period.
        db.conn().execute("UPDATE traffic SET month_start='1999-01-01' WHERE node_id=?1", [id]).unwrap();

        db.set_traffic(
            id,
            &TrafficPatch {
                total_rx: Some(4_000),
                total_tx: Some(2_000),
                month_rx: Some(300),
                month_tx: Some(100),
            },
        )
        .unwrap();
        let t = db.all_traffic().remove(&id).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (300, 100), "the correction reads back as this period's");

        let t = db.accumulate(id, "boot-a", Some((500, 50))).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (800, 150), "and the next report adds to it");
        assert_eq!((t.total_rx, t.total_tx), (4_500, 2_050));
    }

    #[test]
    fn edit_preserves_exact_live_bytes_and_applies_corrections_together() {
        let db = db();
        let id = node(&db, 1);
        db.set_traffic(id, &TrafficPatch { month_tx: Some(5_000_000_001), ..Default::default() }).unwrap();
        let patch = serde_json::from_value(serde_json::json!({"traffic_reset_day":15,"carry_month":true,"traffic":{"month_rx":123},"billing_cycle":"once","auto_renew":true,"expires_at":"2030-01-02"})).unwrap();
        db.update_node(id, &patch).unwrap();
        let traffic = db.all_traffic();
        assert_eq!((traffic[&id].month_tx, traffic[&id].month_rx), (5_000_000_001, 123));
        let n = db.node(id).unwrap().unwrap();
        assert!(!n.auto_renew && n.expires_at.as_deref() == Some("2030-01-02"));
    }

    #[test]
    fn partial_edits_keep_other_settings_and_live_counters() {
        let db = db();
        let id = node(&db, 1);
        let patch = |v| serde_json::from_value::<NodePatch>(v).unwrap();
        db.update_node(
            id,
            &patch(serde_json::json!({"public":false,"remark":"private","expires_at":"2030-01-01"})),
        )
        .unwrap();
        db.update_node(id, &patch(serde_json::json!({"price":20}))).unwrap();
        let n = db.node(id).unwrap().unwrap();
        assert!(!n.public);
        assert_eq!(n.remark, "private");
        assert_eq!(n.expires_at.as_deref(), Some("2030-01-01"));
        db.update_node(id, &patch(serde_json::json!({"price":0,"expires_at":null}))).unwrap();
        let n = db.node(id).unwrap().unwrap();
        assert_eq!(n.price, 0.0);
        assert_eq!(n.expires_at, None);

        db.accumulate(id, "boot", Some((0, 0))).unwrap();
        db.accumulate(id, "boot", Some((120_000, 10_000))).unwrap();
        db.set_traffic(id, &TrafficPatch { month_tx: Some(3_000), ..Default::default() }).unwrap();
        let t = db.all_traffic().remove(&id).unwrap();
        assert_eq!((t.total_rx, t.total_tx, t.month_rx, t.month_tx), (120_000, 10_000, 120_000, 3_000));

        db.update_node(id, &patch(serde_json::json!({"traffic_reset_day":2}))).unwrap();
        db.set_traffic(id, &TrafficPatch { month_rx: Some(7_000), ..Default::default() }).unwrap();
        let t = db.all_traffic().remove(&id).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (7_000, 0));
        // Correcting only a lifetime total cannot revive the previous month's
        // bytes.
        db.conn()
            .execute("UPDATE traffic SET month_start='1999-01-01',month_tx=999 WHERE node_id=?1", [id])
            .unwrap();
        db.set_traffic(id, &TrafficPatch { total_rx: Some(130_000), ..Default::default() }).unwrap();
        assert_eq!(db.all_traffic()[&id].month_tx, 0);
    }

    /// Changing `traffic_reset_day` with `carry_month: false` on an offline
    /// node must zero the stored month counters immediately so toggling the
    /// reset day back (or switching two days that clamp to the same short-month
    /// date) never resurrects cleared usage.
    #[test]
    fn offline_reset_day_toggle_back_does_not_resurrect_cleared_month_usage() {
        let db = db();
        let id = node(&db, 1);
        let patch = |v| serde_json::from_value::<NodePatch>(v).unwrap();
        db.accumulate(id, "boot-a", Some((100, 100))).unwrap();
        db.accumulate(id, "boot-a", Some((1_100, 600))).unwrap();
        assert_eq!(db.all_traffic()[&id].month_rx, 1_000);

        // Toggle 1 -> 15 with carry_month=false, then back 15 -> 1 while still offline.
        db.update_node(id, &patch(serde_json::json!({"traffic_reset_day": 15, "carry_month": false})))
            .unwrap();
        assert_eq!(db.all_traffic()[&id].month_rx, 0);
        db.update_node(id, &patch(serde_json::json!({"traffic_reset_day": 1, "carry_month": false})))
            .unwrap();
        assert_eq!(db.all_traffic()[&id].month_rx, 0, "cleared usage must not resurrect");
        db.update_node(id, &patch(serde_json::json!({"traffic_reset_day": 15, "carry_month": false})))
            .unwrap();
        db.update_node(id, &patch(serde_json::json!({"traffic_reset_day": 1, "carry_month": true}))).unwrap();
        assert_eq!(db.all_traffic()[&id].month_rx, 0, "carrying after clearing stays zero");

        // Next report adds cleanly from zero while lifetime total continues climbing.
        let t = db.accumulate(id, "boot-a", Some((1_200, 650))).unwrap();
        assert_eq!((t.month_rx, t.month_tx, t.total_rx), (100, 50, 1_100));

        // Same reset_day sent with another field and omitted carry_month must NOT clear usage.
        db.update_node(id, &patch(serde_json::json!({"traffic_reset_day": 1, "remark": "keep"}))).unwrap();
        assert_eq!(db.all_traffic()[&id].month_rx, 100);
    }

    /// A temporary backward system clock jump across a day/month boundary must
    /// keep accumulating into the active period rather than resetting twice.
    #[test]
    fn backward_clock_jump_across_month_boundary_does_not_reset_twice() {
        let db = db();
        let id = node(&db, 1);
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();

        db.accumulate_on(id, "boot-a", Some((100, 0)), d(2027, 1, 30)).unwrap();
        let t = db.accumulate_on(id, "boot-a", Some((1_100, 0)), d(2027, 1, 31)).unwrap();
        assert_eq!((t.total_rx, t.month_rx, t.day_rx), (1_000, 1_000, 1_000));

        // Forward into Feb 1: rolls month and day cleanly.
        let t = db.accumulate_on(id, "boot-a", Some((1_200, 0)), d(2027, 2, 1)).unwrap();
        assert_eq!((t.total_rx, t.month_rx, t.day_rx), (1_100, 100, 100));
        assert_eq!(t.month_start, "2027-02-01");

        // Clock steps back to Jan 31: must keep accumulating into 2027-02-01.
        let t = db.accumulate_on(id, "boot-a", Some((1_250, 0)), d(2027, 1, 31)).unwrap();
        assert_eq!((t.total_rx, t.month_rx, t.day_rx), (1_150, 150, 150));
        assert_eq!(t.month_start, "2027-02-01");

        // Clock recovers to Feb 1: continues accumulating without a second reset.
        let t = db.accumulate_on(id, "boot-a", Some((1_350, 0)), d(2027, 2, 1)).unwrap();
        assert_eq!((t.total_rx, t.month_rx, t.day_rx), (1_250, 250, 250));
        assert_eq!(t.month_start, "2027-02-01");
    }

    #[test]
    fn a_token_is_readable_and_rotation_retires_the_old_one() {
        let db = db();
        let id = db.create_node(&Node { name: "n".into(), ..Default::default() }, "first-token").unwrap();

        // Readable, so the panel can display the install command without issuing a
        // new token.
        assert_eq!(db.node(id).unwrap().unwrap().token, "first-token");
        assert_eq!(db.node_by_token("first-token").unwrap(), Some(id));

        db.reset_token(id, "second-token").unwrap();
        assert_eq!(db.node(id).unwrap().unwrap().token, "second-token");
        assert_eq!(db.node_by_token("second-token").unwrap(), Some(id));
        assert_eq!(db.node_by_token("first-token").unwrap(), None, "the old token stops working");
    }

    #[test]
    fn nodes_can_be_reordered_atomically() {
        let db = db();
        let (a, b, c) = (node(&db, 1), node(&db, 1), node(&db, 1));
        let order = || db.nodes().unwrap().iter().map(|n| n.id).collect::<Vec<_>>();
        db.reorder_nodes(&[c, a, b], Some(&[a, b, c])).unwrap();
        assert!(db.reorder_nodes(&[b, a, c], Some(&[a, b, c])).is_err());
        assert_eq!(order(), vec![c, a, b]);

        // Every rejected input leaves the existing order intact. The partial list
        // matters most: a stale tab would otherwise renumber around a node it never
        // saw.
        assert!(db.reorder_nodes(&[a, a, c], None).is_err(), "duplicates");
        assert!(db.reorder_nodes(&[a, b], None).is_err(), "a node left out");
        assert!(db.reorder_nodes(&[a, b, 9999], None).is_err(), "an id that is not a node");
        assert_eq!(order(), vec![c, a, b]);
        // A node added afterwards goes to the end rather than wherever sort 0
        // places it.
        let d = node(&db, 1);
        assert_eq!(db.nodes().unwrap().iter().map(|n| n.id).collect::<Vec<_>>(), vec![c, a, b, d]);
    }

    #[test]
    fn prune_drops_history_but_never_traffic_totals() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "b", Some((100, 100))).unwrap();
        db.accumulate(id, "b", Some((900, 900))).unwrap();
        let old = Utc::now().timestamp() - 40 * 86_400;
        db.insert_metric(id, old, &serde_json::json!({"cpu": 1.0})).unwrap();
        db.insert_metric(id, Utc::now().timestamp(), &serde_json::json!({"cpu": 2.0})).unwrap();

        db.prune(30, 30).unwrap();
        assert_eq!(db.metrics(id, 0, 60).unwrap().len(), 1);
        assert_eq!(db.all_traffic()[&id].total_rx, 800);
    }

    /// Old and new history for two nodes in both pruned tables, and a node with
    /// none. Built afresh each call, so two spellings of one deletion can run
    /// over the same rows.
    fn history_fixture() -> (Db, [i64; 3], i64) {
        let db = db();
        let now = Utc::now().timestamp();
        let nodes = [node(&db, 1), node(&db, 1), node(&db, 1)];
        let task = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![nodes[0], nodes[1]],
            })
            .unwrap();
        // One node has a row on either side of a five-day cutoff in both tables,
        // one has only what the cutoff takes, one has no history at all.
        for (id, stamps) in [
            (nodes[0], [now - 10 * 86_400, now - 86_400]),
            (nodes[1], [now - 10 * 86_400, now - 40 * 86_400]),
        ] {
            for ts in stamps {
                db.insert_metric(id, ts, &serde_json::json!({"cpu": 1.0})).unwrap();
                db.insert_ping(id, task, ts, 12).unwrap();
            }
        }
        (db, nodes, now)
    }

    fn history_left(db: &Db, table: &str) -> Vec<(i64, i64)> {
        db.conn()
            .prepare(&format!("SELECT node_id, ts FROM {table} ORDER BY node_id, ts"))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    /// Node by node, pruning takes what a cutoff on time alone took: the same
    /// rows gone, the same rows left, in both tables, and the same count. Only
    /// the spelling changed, for the sake of the plan.
    #[test]
    fn prune_node_by_node_takes_what_a_cutoff_on_time_alone_took() {
        let (fixed, nodes, _) = history_fixture();
        let (reference, _, now) = history_fixture();

        let removed = fixed.prune(5, 5).unwrap();
        reference.flush_telemetry(true).unwrap();
        let cutoff = now - 5 * 86_400;
        let by_scan = {
            // One guard, let go before `history_left` asks for the connection:
            // the mutex around it is not reentrant.
            let scanned = reference.conn();
            scanned.execute("DELETE FROM metric WHERE ts < ?1", [cutoff]).unwrap()
                + scanned.execute("DELETE FROM ping_record WHERE ts < ?1", [cutoff]).unwrap()
        };
        assert_eq!(removed, by_scan, "as many rows removed");
        for table in ["metric", "ping_record"] {
            assert_eq!(history_left(&fixed, table), history_left(&reference, table), "{table}");
        }
        assert_eq!(
            history_left(&fixed, "metric"),
            vec![(nodes[0], now - 86_400)],
            "only the first node's recent row"
        );
        assert_eq!(history_left(&fixed, "ping_record"), vec![(nodes[0], now - 86_400)]);
        assert_eq!(fixed.prune(5, 5).unwrap(), 0, "nothing is left to take");
    }

    #[test]
    fn batched_prune_deletes_across_chunks_and_honors_stop_signal() {
        let db = db();
        let id = node(&db, 1);
        let now = Utc::now().timestamp();
        let old = now - 10 * 86_400;
        {
            let mut conn = db.conn();
            let tx = conn.transaction().unwrap();
            let mut stmt = tx.prepare("INSERT INTO metric VALUES (?1,?2,1.0,1,0,1,0,0,0,0,0)").unwrap();
            for i in 0..12_500i64 {
                stmt.execute(params![id, old - i]).unwrap();
            }
            // One fresh row that must survive.
            stmt.execute(params![id, now - 60]).unwrap();
            drop(stmt);
            tx.commit().unwrap();
        }
        // Stopping after one chunk leaves remaining expired rows for the next pass.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let partial =
            db.prune_until(5, 5, || calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 2).unwrap();
        assert_eq!(partial, Db::PRUNE_BATCH as usize);
        let rest = db.prune(5, 5).unwrap();
        assert_eq!(partial + rest, 12_500);
        assert_eq!(history_left(&db, "metric"), vec![(id, now - 60)]);
    }

    /// Why node by node: history is keyed `(node_id, ts)`, so a cutoff on `ts`
    /// alone can only read every row -- on the connection every report writes
    /// through, 46 s over 20 million rows where the seeks take 5 ms. A schema
    /// change that turned any of these back into a scan would bring that back
    /// without a test going red, unless this one does.
    #[test]
    fn pruning_and_dating_the_history_seek_each_nodes_rows_instead_of_scanning() {
        let db = db();
        let plan = |sql: &str| -> Vec<String> {
            // Asked for, not run -- and SQLite still counts the parameters.
            let holes = sql.matches('?').count();
            db.conn()
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params_from_iter(std::iter::repeat_n(0_i64, holes)), |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        for sql in [
            Db::PRUNE_METRIC,
            Db::PRUNE_PING,
            Db::PRUNE_METRIC_PIVOT,
            Db::PRUNE_METRIC_CHUNK,
            Db::PRUNE_PING_PIVOT,
            Db::PRUNE_PING_CHUNK,
            Db::OLDEST_METRIC,
            Db::OLDEST_PING,
        ] {
            let lines = plan(sql);
            assert!(
                lines.iter().any(|l| l.contains("SEARCH") && l.contains("PRIMARY KEY")),
                "{sql}: {lines:?}"
            );
            assert!(
                lines.iter().all(|l| !l.contains("SCAN") && !l.contains("TEMP B-TREE")),
                "{sql}: {lines:?}"
            );
        }
        // The spelling each replaces, for the record.
        for sql in ["DELETE FROM metric WHERE ts < ?1", "DELETE FROM ping_record WHERE ts < ?1"] {
            assert!(plan(sql).iter().any(|l| l.contains("SCAN")), "{sql}");
        }
    }

    /// The rekeying in `open()`: rows must survive it, and the chart's query must
    /// emerge able to seek. A migration that leaves every row on the old key fails
    /// silently, and stays silent while the query it exists for scans a node's
    /// entire history.
    #[test]
    fn rekeying_ping_record_keeps_the_rows_and_lets_the_chart_query_seek() {
        let file = std::env::temp_dir().join(format!("monitor-rekey-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let path = file.to_str().unwrap();

        // A database as an older hub left it.
        let old = Connection::open(path).unwrap();
        old.execute_batch(
            "CREATE TABLE ping_record (
               node_id INTEGER NOT NULL, task_id INTEGER NOT NULL,
               ts INTEGER NOT NULL, latency INTEGER NOT NULL,
               PRIMARY KEY (node_id, task_id, ts)
             ) WITHOUT ROWID;
             INSERT INTO ping_record VALUES (1,7,100,12),(1,8,100,34),(1,7,200,56),(2,7,100,78);",
        )
        .unwrap();
        drop(old);

        let db = Db::open(path).unwrap();
        let conn = db.conn();
        let rows: Vec<(i64, i64, i64, i64)> = conn
            .prepare("SELECT node_id, task_id, ts, latency FROM ping_record ORDER BY node_id, ts, task_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(1, 7, 100, 12), (1, 8, 100, 34), (1, 7, 200, 56), (2, 7, 100, 78)]);

        // Without the timestamp second in the key the plan stops at `node_id=?`
        // and scans everything beneath it, and the fold in `ping_records` requires
        // rows in time order, which only the seek provides without a sorter.
        let plan: String = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {PING_ROWS}"))
            .unwrap()
            .query_map(params![1, 0, 60], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ");
        assert!(plan.contains("node_id=? AND ts>?"), "the window has to be a seek, not a scan: {plan}");
        assert!(!plan.contains("ORDER BY"), "the time order has to come off the key, not a sorter: {plan}");

        // Opening again must not rebuild a table that is already correct.
        drop(conn);
        drop(db);
        assert!(Db::open(path).is_ok());
        let _ = std::fs::remove_file(&file);
    }

    /// Dropping `metric.load1` under a database in service. The column is
    /// `NOT NULL` with no default, so a migration that silently failed to run
    /// would not merely leave a stale column: it would prevent every history row
    /// from being written.
    #[test]
    fn dropping_load1_keeps_the_history_and_lets_new_rows_in() {
        let file = std::env::temp_dir().join(format!("monitor-load1-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let path = file.to_str().unwrap();

        // A database as a hub predating this build left it: one metric row
        // carrying a load average, stamped with the schema version of the time.
        let old = Connection::open(path).unwrap();
        old.execute_batch(
            "CREATE TABLE metric (
               node_id INTEGER NOT NULL, ts INTEGER NOT NULL,
               cpu REAL NOT NULL, load1 REAL NOT NULL,
               mem_used INTEGER NOT NULL, swap_used INTEGER NOT NULL, disk_used INTEGER NOT NULL,
               net_rx INTEGER NOT NULL, net_tx INTEGER NOT NULL,
               tcp INTEGER NOT NULL, udp INTEGER NOT NULL, procs INTEGER NOT NULL,
               PRIMARY KEY (node_id, ts)
             ) WITHOUT ROWID;
             INSERT INTO metric VALUES (1,60,12.5,0.75,100,0,0,0,0,0,0,0);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(old);

        let db = Db::open(path).unwrap();
        assert!(!schema_mentions(&db.conn(), "metric", "load1").unwrap(), "the column has to be gone");
        // The row remains, along with everything else it carried.
        let kept = &db.metrics(1, 0, 60).unwrap()[0];
        assert_eq!((kept["ts"].as_i64(), kept["cpu"].as_f64()), (Some(60), Some(12.5)));
        // The shape this build inserts now fits the table (both in memory and once flushed to SQLite).
        db.insert_metric(1, 120, &serde_json::json!({"cpu": 2.0, "load": [0.5, 0.4, 0.3]})).unwrap();
        assert_eq!(db.metrics(1, 0, 60).unwrap().len(), 2);
        db.flush_telemetry(true).unwrap();
        assert_eq!(db.metrics(1, 0, 60).unwrap().len(), 2);

        // Opening again must not attempt to drop a column already removed.
        drop(db);
        assert!(Db::open(path).is_ok());
        let _ = std::fs::remove_file(&file);
    }

    /// Removing a node from a probe must remove the probe from that node's chart.
    /// `ping_record` carries no foreign key to the assignment that produced it, so
    /// the rows outlive it until retention; the window query is what must stop
    /// drawing them, and immediately rather than at the next hourly sweep.
    #[test]
    fn a_probe_taken_off_a_node_stops_appearing_in_its_history() {
        let db = db();
        let id = node(&db, 1);
        let probe = |nodes: Vec<i64>, task| {
            db.save_ping_task(&PingTask {
                id: task,
                name: "cm".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes,
            })
            .unwrap()
        };
        let task = probe(vec![id], 0);
        db.insert_ping(id, task, 100, 42).unwrap();
        assert_eq!(db.ping_records(id, 0, 60).unwrap().0.len(), 1, "an assigned probe draws");

        probe(vec![], task);
        assert!(db.ping_records(id, 0, 60).unwrap().0.is_empty(), "an unassigned one does not");

        // The rows remain: reassigning restores the history rather than starting
        // over.
        probe(vec![id], task);
        assert_eq!(db.ping_records(id, 0, 60).unwrap().0.len(), 1, "and it comes back with its history");

        // The names accompany those samples and follow the same filter: a probe
        // name is operator-supplied text that routinely carries a hostname or a
        // customer.
        assert_eq!(db.ping_task_names(id).unwrap()[&task.to_string()], "cm");
        let other = node(&db, 1);
        assert!(
            db.ping_task_names(other).unwrap().as_object().is_some_and(|m| m.is_empty()),
            "a node the probe was never assigned to must not learn its name"
        );
    }

    #[test]
    fn ping_tasks_round_trip_with_their_node_assignments() {
        let db = db();
        let (a, b) = (node(&db, 1), node(&db, 1));
        let id = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "cf".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![a, b],
            })
            .unwrap();
        assert_eq!(db.ping_tasks_for(a).unwrap().len(), 1);

        // Reassigning to one node must drop the other's copy.
        db.save_ping_task(&PingTask {
            id,
            name: "cf".into(),
            target: "1.1.1.1:443".into(),
            interval: 30,
            nodes: vec![a],
        })
        .unwrap();
        assert_eq!(db.ping_tasks_for(b).unwrap().len(), 0);
        assert_eq!(db.ping_tasks().unwrap()[0].interval, 30);
    }

    /// The agent caps the probe list it will run and drops the remainder with
    /// nothing but a line in its own journal. The hub knows the total, so the hub
    /// issues the refusal; otherwise the panel lists probes that never ran and
    /// charts that stay empty, with the only record on the node.
    #[test]
    fn a_node_cannot_be_given_more_probes_than_the_agent_will_run() {
        let db = db();
        let id = node(&db, 1);
        let save = |task: i64, nodes: Vec<i64>| {
            db.save_ping_task(&PingTask {
                id: task,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes,
            })
        };
        for _ in 0..Db::MAX_PROBES_PER_NODE {
            save(0, vec![id]).unwrap();
        }
        assert_eq!(db.ping_tasks_for(id).unwrap().len() as i64, Db::MAX_PROBES_PER_NODE);

        let refused = save(0, vec![id]).expect_err("one past the cap must be refused");
        assert!(refused.to_string().contains("探测任务"), "{refused}");
        // Rolled back entirely: the probe must not survive its assignment being
        // rejected, or the panel accumulates one that never runs.
        assert_eq!(db.ping_tasks().unwrap().len() as i64, Db::MAX_PROBES_PER_NODE);
        assert_eq!(db.ping_tasks_for(id).unwrap().len() as i64, Db::MAX_PROBES_PER_NODE);

        // Editing an existing probe does not count as adding one.
        let first = db.ping_tasks().unwrap()[0].id;
        save(first, vec![id]).expect("an existing probe can still be edited at the cap");
    }

    /// The copy is the credential store in one file, and private from the byte
    /// it starts on: created empty and owner-only for `VACUUM INTO` to fill,
    /// which it does without touching the mode.
    #[test]
    fn a_backup_is_private_from_its_first_byte() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let copy = format!("{}.copy", scratch.0);
        let mode = || std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777;

        // What makes it so: a new empty file, owner-only, never an existing one.
        create_private(&copy).unwrap();
        assert_eq!(std::fs::metadata(&copy).unwrap().len(), 0);
        assert_eq!(mode(), 0o600);
        assert!(create_private(&copy).is_err(), "an existing file is never written through");

        std::fs::remove_file(&copy).unwrap();
        db.backup_into(&copy).unwrap();
        assert_eq!(mode(), 0o600, "filled in place, so still only the owner's");
        let check = Db::open(":memory:").unwrap();
        check.check_backup(&copy).unwrap();
    }

    /// A value too large for the buffer reaches the hash by the same bytes as
    /// one that fits: the checksum may not depend on which path was taken.
    #[test]
    fn a_large_value_hashes_the_same_from_where_it_lies() {
        let big: Vec<u8> = (0..HASH_BUFFER + 7).map(|i| (i % 251) as u8).collect();
        for value in [&big[..10], &big[..HASH_BUFFER], &big[..]] {
            let mut buffered = Sha256::new();
            let mut buf = b"header".to_vec();
            feed(&mut buffered, &mut buf, value);
            buffered.update(&buf);
            let mut direct = Sha256::new();
            direct.update(b"header");
            direct.update(value);
            assert_eq!(buffered.finalize(), direct.finalize(), "a value of {} bytes", value.len());
        }
    }

    #[test]
    fn restore_preserves_higher_id_watermark_from_live_db() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let make = |name: &str| serde_json::from_value::<Node>(serde_json::json!({ "name": name })).unwrap();
        let id1 = db.create_node(&make("a"), "t1").unwrap();
        let copy = format!("{}.bak", scratch.0);
        db.backup_into(&copy).unwrap();
        let id2 = db.create_node(&make("b"), "t2").unwrap();
        let id3 = db.create_node(&make("c"), "t3").unwrap();
        assert_eq!((id1, id2, id3), (1, 2, 3));

        db.restore_from(&copy).unwrap();
        let _ = std::fs::remove_file(&copy);
        let id4 = db.create_node(&make("after"), "t4").unwrap();
        assert_eq!(id4, 4, "restoring an older backup must not reuse previously issued node IDs");
    }

    #[test]
    fn save_ping_task_rejects_missing_id_and_deduplicates_nodes() {
        let db = Db::open(":memory:").unwrap();
        let make = |name: &str| serde_json::from_value::<Node>(serde_json::json!({ "name": name })).unwrap();
        let n1 = db.create_node(&make("a"), "t1").unwrap();
        let missing = db.save_ping_task(&PingTask {
            id: 9999,
            name: "ghost".into(),
            target: "1.1.1.1:80".into(),
            interval: 60,
            nodes: vec![],
        });
        assert!(missing.unwrap_err().downcast_ref::<MissingPingTask>().is_some());

        let tid = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "dup".into(),
                target: "1.1.1.1:80".into(),
                interval: 60,
                nodes: vec![n1, n1],
            })
            .unwrap();
        let tasks = db.ping_tasks().unwrap();
        assert_eq!(tasks.iter().find(|t| t.id == tid).unwrap().nodes, vec![n1]);

        // Overflow-safe midpoint on large latency values.
        let mut out = Vec::new();
        let mut open = vec![(1, vec![i64::MAX - 2, i64::MAX], 0)];
        close_bucket(&mut out, &mut open, 100);
        assert_eq!(out[0]["latency"].as_i64(), Some(i64::MAX - 1));
    }
    #[test]
    fn retarget_keeps_old_samples_separate_and_rejects_late_frames() {
        let db = db();
        let n = node(&db, 1);
        let mut t = PingTask {
            id: 0,
            name: "first".into(),
            target: "127.0.0.1:80".into(),
            interval: 5,
            nodes: vec![n],
        };
        let old = db.save_ping_task(&t).unwrap();
        db.insert_ping(n, old, 120, 80).unwrap();
        t.id = old;
        t.name = "renamed".into();
        assert_eq!(db.save_ping_task(&t).unwrap(), old);
        t.target = "127.0.0.1:81".into();
        t.name = "second".into();
        let new = db.save_ping_task(&t).unwrap();
        assert_ne!(old, new);
        db.insert_ping(n, old, 125, 40).unwrap();
        db.insert_ping(n, new, 130, 22).unwrap();
        let names = db.ping_task_names(n).unwrap();
        assert!(names[old.to_string()].as_str().unwrap().contains("renamed（旧线路"));
        assert_eq!(names[new.to_string()], "second");
        assert_eq!(db.ping_tasks_for(n).unwrap().len(), 1);
        let stats = db.ping_records(n, 0, 60).unwrap().2;
        assert_eq!(stats[&old].sum_ms, 80.);
        assert_eq!(stats[&new].sum_ms, 22.);
        db.delete_ping_task(new).unwrap();
        assert!(db.ping_records(n, 0, 60).unwrap().0.is_empty());
    }

    #[test]
    fn full_window_numbers_are_independent_of_chart_resolution() {
        let db = db();
        let n = node(&db, 1);
        let id = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "tcp".into(),
                target: "127.0.0.1:80".into(),
                interval: 5,
                nodes: vec![n],
            })
            .unwrap();
        for i in 0..12 {
            db.insert_ping(n, id, 120 + 5 * i, 10).unwrap();
        }
        db.insert_ping(n, id, 180, 400).unwrap();
        db.insert_ping(n, id, 185, -1).unwrap();
        db.insert_ping(n, id, 190, SKIPPED_PROBE).unwrap();
        for step in [60, 120, 600] {
            let (_, loss, stats) = db.ping_records(n, 0, step).unwrap();
            let r = &stats[&id];
            assert_eq!((r.planned, r.measured, r.failed, r.skipped), (15, 14, 1, 1));
            assert_eq!(r.sum_ms / (r.measured - r.failed) as f64, 40.);
            assert_eq!(loss[id.to_string()], 100. / 14.);
        }
    }
    #[test]
    fn settings_revision_and_session_change_roll_back_together() {
        let db = db();
        db.create_session("first", i64::MAX, "ip").unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER bad BEFORE INSERT ON session BEGIN SELECT RAISE(ABORT,'fail'); END;",
            )
            .unwrap();
        let writes = [("site_name".to_owned(), "updated".to_owned())];
        assert!(db.apply_settings(&writes, Some("0"), Some(("second", i64::MAX, "ip"))).is_err());
        assert!(db.session_valid("first"));
        assert_eq!(db.get("site_name"), None);
        db.conn().execute_batch("DROP TRIGGER bad").unwrap();
        assert!(db.apply_settings(&writes, Some("0"), Some(("second", i64::MAX, "ip"))).unwrap());
        assert!(!db.session_valid("first"));
        assert!(db.session_valid("second"));
        assert!(!db.apply_settings(&[("public_page".into(), "on".into())], Some("0"), None).unwrap());
        assert_eq!(db.get("public_page"), None);
        assert!(db.consume_totp(10).unwrap());
        assert!(!db.consume_totp(10).unwrap());
        assert!(!db.consume_totp(9).unwrap());
    }

    #[test]
    fn metrics_history_includes_swap_sockets_procs_and_sample_minutes() {
        let db = db();
        let id = node(&db, 1);
        db.insert_metric(
            id,
            120,
            &serde_json::json!({
                "cpu": 20.0, "mem_used": 100, "swap_used": 50, "disk_used": 200,
                "net_rx": 10, "net_tx": 20, "tcp": 11, "udp": 3, "procs": 80
            }),
        )
        .unwrap();
        db.insert_metric(
            id,
            180,
            &serde_json::json!({
                "cpu": 40.0, "mem_used": 300, "swap_used": 150, "disk_used": 400,
                "net_rx": 30, "net_tx": 40, "tcp": 13, "udp": 5, "procs": 100
            }),
        )
        .unwrap();
        let rows = db.metrics(id, 0, 120).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["swap_used"], 100);
        assert_eq!(rows[0]["tcp"], 12);
        assert_eq!(rows[0]["udp"], 4);
        assert_eq!(rows[0]["procs"], 90);
        assert_eq!(rows[0]["minutes"], 2);
    }

    #[test]
    fn legacy_theme_settings_migrate_once_into_komari_config_without_overwriting() {
        let scratch = Scratch::new();
        let path_str = &scratch.0;
        {
            let db = Db::open(path_str).unwrap();
            db.set("bg_enabled", "on").unwrap();
            db.set("bg_desktop", "https://img.example/bg.png").unwrap();
            db.set("flags_cdn", "off").unwrap();
        }
        // Reopening migrates legacy keys into theme_config:komari-likely and clears old rows.
        {
            let db = Db::open(path_str).unwrap();
            assert_eq!(db.get("bg_enabled"), None);
            assert_eq!(db.get("bg_desktop"), None);
            assert_eq!(db.get("flags_cdn"), None);
            let saved: serde_json::Value =
                serde_json::from_str(&db.get("theme_config:komari-likely").unwrap()).unwrap();
            assert_eq!(saved["bg_enabled"], "on");
            assert_eq!(saved["bg_desktop"], "https://img.example/bg.png");
            assert_eq!(saved["flags_cdn"], "off");

            // Existing theme_config must never be overwritten if stray legacy keys reappear.
            db.set("theme_config:komari-likely", r#"{"bg_enabled":"off"}"#).unwrap();
            db.set("bg_enabled", "on").unwrap();
        }
        let db = Db::open(path_str).unwrap();
        assert_eq!(db.get("bg_enabled"), None);
        let saved: serde_json::Value =
            serde_json::from_str(&db.get("theme_config:komari-likely").unwrap()).unwrap();
        assert_eq!(saved["bg_enabled"], "off");
    }

    #[test]
    fn telemetry_buffer_is_zero_lag_and_persists_in_single_batch() {
        let scratch = Scratch::new();
        let id;
        let task_id;
        let before_metrics;
        let before_pings;
        {
            let db = Db::open(&scratch.0).unwrap();
            id = node(&db, 1);
            task_id = db
                .save_ping_task(&PingTask {
                    id: 0,
                    name: "probe".into(),
                    target: "1.1.1.1:443".into(),
                    interval: 60,
                    nodes: vec![id],
                })
                .unwrap();
            // Seed one flushed metric and one flushed ping, then add buffered ones into the SAME bucket.
            db.insert_metric(
                id,
                120,
                &serde_json::json!({"cpu": 10.0, "mem_used": 100, "swap_used": 20, "disk_used": 400, "net_rx": 10, "net_tx": 20, "tcp": 4, "udp": 2, "procs": 50}),
            )
            .unwrap();
            db.insert_ping(id, task_id, 120, 20).unwrap();
            db.flush_telemetry(true).unwrap();

            db.accumulate(id, "boot-1", Some((1_000, 2_000))).unwrap();
            db.accumulate(id, "boot-1", Some((6_000, 9_000))).unwrap();
            db.insert_metric(
                id,
                180,
                &serde_json::json!({"cpu": 30.0, "mem_used": 300, "swap_used": 60, "disk_used": 600, "net_rx": 30, "net_tx": 40, "tcp": 8, "udp": 6, "procs": 90}),
            )
            .unwrap();
            db.insert_ping(id, task_id, 180, 40).unwrap();

            // Zero-lag read merges SQLite + in-memory buffer BEFORE flush.
            before_metrics = db.metrics(id, 0, 120).unwrap();
            before_pings = db.ping_records(id, 0, 120).unwrap().0;
            assert_eq!(before_metrics.len(), 1);
            assert_eq!(before_metrics[0]["cpu"], 20.0);
            assert_eq!(before_metrics[0]["mem_used"], 200);
            assert_eq!(before_metrics[0]["minutes"], 2);
            assert_eq!(before_pings.len(), 1);
            assert_eq!(before_pings[0]["latency"], 30);

            // After flush, reads must match bit-for-bit.
            assert!(db.flush_telemetry(true).unwrap() > 0);
            assert_eq!(db.metrics(id, 0, 120).unwrap(), before_metrics);
            assert_eq!(db.ping_records(id, 0, 120).unwrap().0, before_pings);
        }
        // Reopening from disk retains traffic, metrics, and pings.
        let reopened = Db::open(&scratch.0).unwrap();
        assert_eq!(reopened.metrics(id, 0, 120).unwrap(), before_metrics);
        assert_eq!(reopened.ping_records(id, 0, 120).unwrap().0, before_pings);
        let tr = &reopened.all_traffic()[&id];
        assert_eq!((tr.total_rx, tr.total_tx), (5_000, 7_000));
    }

    #[test]
    fn batched_telemetry_keeps_wal_tiny_across_140_nodes() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let mut ids = Vec::with_capacity(140);
        for i in 1..=140 {
            let id = node(&db, i);
            db.accumulate(id, "boot-a", Some((0, 0))).unwrap();
            ids.push(id);
        }
        db.flush_telemetry(true).unwrap();
        let wal_path = format!("{}-wal", scratch.0);
        let wal_before = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);

        // Simulate 60 seconds of 1s reports across 140 nodes (8,400 traffic updates) + 140 minute metrics.
        for tick in 1..=60_i64 {
            for &id in &ids {
                db.accumulate(id, "boot-a", Some((tick * 1024, tick * 512))).unwrap();
            }
        }
        for &id in &ids {
            db.insert_metric(id, 1_700_000_040, &serde_json::json!({"cpu": 12.5, "mem_used": 1024})).unwrap();
        }
        // Zero WAL growth during all 8,400 hot-path updates!
        let wal_mid = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_mid, wal_before, "hot path must not write to SQLite");

        // One batched flush commits all 140 traffic rows + 140 metrics cleanly.
        db.flush_telemetry(true).unwrap();
        let wal_after = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        let delta = wal_after.saturating_sub(wal_before);
        assert!(delta < 512 * 1024, "expected tiny batched WAL growth, got {delta} bytes");
    }
}
