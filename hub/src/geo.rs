//! Where a node's country comes from.
//!
//! Three providers sit behind one switch, chosen in settings:
//!
//! * `ipinfo` -- the online API, one request per node per hour. No database, no
//!   credentials, and the default so an upgrade changes nothing.
//! * `maxmind` -- GeoLite2 Country as a local .mmdb, downloaded on demand from
//!   the panel. Needs the account id and license key a free MaxMind account
//!   issues.
//! * `dbip` -- db-ip's LITE country database, the same shape with no
//!   credentials at all.
//!
//! Both local providers answer from separate files under `<data>/geoip/`, refreshed
//! by hand: the manual update button is deliberate, so an operator on a
//! metered link decides when the few megabytes are spent.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::{Datelike, Local};
use maxminddb::Reader;
use tracing::warn;

use crate::App;

/// Minimum spacing between outbound `ipinfo.io` requests so a burst of 100+
/// reconnecting agents drains smoothly without tripping rate limits.
const ONLINE_SPACING: Duration = Duration::from_millis(1_100);
/// Base and ceiling cooldown when `ipinfo.io` answers HTTP 429.
const ONLINE_BACKOFF_BASE: Duration = Duration::from_secs(60);
const ONLINE_BACKOFF_MAX: Duration = Duration::from_secs(600);
/// How long an online `ipinfo.io` lookup result is cached per IP.
const ONLINE_CACHE_TTL: Duration = Duration::from_secs(86_400);
const ONLINE_CACHE_MAX: usize = 2_048;

struct OnlineGate {
    next_at: Instant,
    streak_429: u32,
}

impl Default for OnlineGate {
    fn default() -> Self {
        Self { next_at: Instant::now(), streak_429: 0 }
    }
}

/// Process-local pacing, 429 exponential backoff, and IP cache for `ipinfo.io`.
/// Held on [`App`] so parallel tests and restarts stay isolated.
pub struct OnlineGeo {
    gate: tokio::sync::Mutex<OnlineGate>,
    cache: Mutex<HashMap<String, (String, Instant)>>,
    spacing: Duration,
}

impl Default for OnlineGeo {
    fn default() -> Self {
        Self::with_spacing(ONLINE_SPACING)
    }
}

impl OnlineGeo {
    pub(crate) fn with_spacing(spacing: Duration) -> Self {
        Self { gate: tokio::sync::Mutex::new(OnlineGate::default()), cache: Mutex::default(), spacing }
    }

    /// Returns a fresh cached country code for `ip`, if present.
    pub fn cached(&self, ip: &str) -> Option<String> {
        let map = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let (cc, at) = map.get(ip)?;
        (at.elapsed() < ONLINE_CACHE_TTL).then(|| cc.clone())
    }

    /// Stores a verified two-letter country code for `ip` in the bounded cache.
    pub fn remember(&self, ip: &str, cc: &str) {
        let mut map = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= ONLINE_CACHE_MAX {
            map.retain(|_, (_, at)| at.elapsed() < ONLINE_CACHE_TTL);
            if map.len() >= ONLINE_CACHE_MAX {
                map.clear();
            }
        }
        map.insert(ip.to_owned(), (cc.to_owned(), Instant::now()));
    }

    /// Clears the IP cache (e.g. on provider switch or database restore).
    pub fn clear_cache(&self) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Waits for the next paced outbound slot. Returns `false` if shutdown was
    /// requested or if `ipinfo.io` is currently in a 429 backoff window (in which
    /// case callers yield and let the hourly sweep retry once cooldown ends).
    pub async fn acquire_slot(&self, shutdown: &tokio::sync::watch::Receiver<bool>) -> bool {
        let mut gate = self.gate.lock().await;
        let now = Instant::now();
        if gate.streak_429 > 0 && now < gate.next_at {
            return false;
        }
        if now < gate.next_at {
            let wait = gate.next_at.saturating_duration_since(now);
            tokio::select! {
                biased;
                _ = crate::wait_shutdown(shutdown.clone()) => return false,
                _ = tokio::time::sleep(wait) => {}
            }
        }
        gate.next_at = Instant::now() + self.spacing;
        true
    }

    pub async fn record_success(&self) {
        let mut gate = self.gate.lock().await;
        gate.streak_429 = 0;
    }

    pub async fn record_rate_limited(&self, ip: &str) -> Duration {
        let mut gate = self.gate.lock().await;
        gate.streak_429 = gate.streak_429.saturating_add(1).min(4);
        let mult = 1u32 << (gate.streak_429 - 1);
        let delay = (ONLINE_BACKOFF_BASE.saturating_mul(mult)).min(ONLINE_BACKOFF_MAX);
        gate.next_at = Instant::now() + delay;
        warn!("GeoIP ipinfo rate-limited (429) for {ip}, backing off {}s", delay.as_secs());
        delay
    }
}

/// The selected provider, `ipinfo` when none is stored.
pub fn provider(app: &App) -> &'static str {
    match app.db.checked_setting("geoip_provider").as_ref().map(|v| v.as_deref()) {
        Ok(Some("maxmind")) => "maxmind",
        Ok(Some("dbip")) => "dbip",
        Ok(None | Some("ipinfo")) => "ipinfo",
        _ => "unavailable",
    }
}

/// A provider-specific file, beside the themes under `data/`.
fn mmdb_path(app: &App, source: &str) -> PathBuf {
    let data = app.themes.parent().map(Path::to_path_buf).unwrap_or_default();
    data.join("geoip").join(format!("country.{source}.mmdb"))
}

/// The cached reader, opened at most once per file. `Arc` rather than a bare
/// `Reader` because the lookup path hands clones out under the lock instead of
/// holding it for the duration of a query.
type Cached = Option<(PathBuf, Arc<Reader<Vec<u8>>>)>;
static READER: OnceLock<Mutex<Cached>> = OnceLock::new();

/// Drops the cached reader, so the next lookup opens the file on disk again.
/// Called after a manual update; a restart does the same.
pub fn forget() {
    if let Some(held) = READER.get() {
        *held.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

fn reader(app: &App, source: &str) -> Option<Arc<Reader<Vec<u8>>>> {
    let cell = READER.get_or_init(|| Mutex::new(None));
    let mut held = cell.lock().unwrap_or_else(|e| e.into_inner());
    let path = mmdb_path(app, source);
    if let Some((_, existing)) = held.as_ref().filter(|(key, _)| *key == path) {
        return Some(existing.clone());
    }
    let opened = Reader::open_readfile(&path).ok()?;
    let shared = Arc::new(opened);
    *held = Some((path, shared.clone()));
    Some(shared)
}

/// Outcome of local GeoIP resolution: distinguishes "online provider selected"
/// from "local provider selected, no database or IP not found" so a local-only
/// configuration never silently leaks node IPs to ipinfo.io.
pub enum Lookup {
    Found(String),
    Miss,
    Online,
}

/// The country for `ip` from the local database, when the selected provider is
/// a local one and its database is present. `Miss` leaves the badge hidden
/// without any outbound request; `Online` tells the caller to use ipinfo.io.
pub fn lookup(app: &App, ip: &str) -> Lookup {
    let source = provider(app);
    match source {
        "ipinfo" => return Lookup::Online,
        "maxmind" | "dbip" => {}
        _ => return Lookup::Miss,
    }
    let Some(reader) = reader(app, source) else { return Lookup::Miss };
    resolve(&reader, ip)
}

pub fn recalculate(app: &App) -> Result<(usize, usize)> {
    let source = provider(app);
    if !matches!(source, "maxmind" | "dbip") {
        bail!("请先选择本地地理库");
    }
    let db = reader(app, source).ok_or_else(|| anyhow::anyhow!("请先下载所选来源的数据库"))?;
    let rows = app
        .db
        .nodes()?
        .into_iter()
        .filter(|n| !n.ip.is_empty())
        .map(|n| {
            let code = match resolve(&db, &n.ip) {
                Lookup::Found(code) => code,
                _ => String::new(),
            };
            (n.id, n.ip, code)
        })
        .collect::<Vec<_>>();
    app.db.replace_countries(source, rows)
}

fn resolve(reader: &Reader<Vec<u8>>, ip: &str) -> Lookup {
    let Ok(address) = ip.parse::<IpAddr>() else { return Lookup::Miss };
    let code = reader
        .lookup(address)
        .ok()
        .and_then(|res| res.decode::<maxminddb::geoip2::Country>().ok().flatten())
        .and_then(|found| found.country.iso_code);
    match code {
        Some(cc) => Lookup::Found(cc.to_ascii_uppercase()),
        None => Lookup::Miss,
    }
}

/// When the local database was last replaced, and how large it is: what the
/// settings page shows beside the update button. `None` when there is no file.
pub fn database_state(app: &App) -> Option<(i64, i64)> {
    let meta = std::fs::metadata(mmdb_path(app, provider(app))).ok()?;
    Some((
        meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64,
        meta.len() as i64,
    ))
}

/// Where each provider publishes. db-ip's LITE database is named by month and
/// published a few days into it, so the previous month is asked for as well.
fn download_url(app: &App, source: &str) -> (String, Option<(String, String)>) {
    match source {
        "maxmind" => (
            "https://download.maxmind.com/geoip/databases/GeoLite2-Country/update?db_format=mmdb".into(),
            Some((
                app.db.get("geoip_account_id").unwrap_or_default(),
                app.db.get("geoip_license_key").unwrap_or_default(),
            )),
        ),
        "dbip" => {
            let now = Local::now();
            let url = |year: i32, month: u32| {
                format!("https://download.db-ip.com/free/dbip-country-lite-{year}-{month:02}.mmdb.gz")
            };
            // db-ip keeps last month's file up until this month's lands, and a
            // URL for a month that does not exist yet simply 404s.
            let (mut year, mut month) = (now.year(), now.month());
            if month == 1 {
                year -= 1;
                month = 12;
            } else {
                month -= 1;
            }
            (format!("{}|{}", url(now.year(), now.month()), url(year, month)), None)
        }
        _ => ("https://ipinfo.io".into(), None),
    }
}

/// Ceiling on one provider download, compressed or not, and the same ceiling
/// on what a gzip may expand to. A Country database is a few MiB and the City
/// database around 70, so 128 MiB covers the largest real database with room
/// to grow; the number exists so a hijacked or misbehaving endpoint cannot
/// fill the disk or the memory instead. Both phases stream through the disk,
/// never holding more than a chunk in memory, so the ceiling is about what
/// lands -- the mmdb reader still reads the whole file in, which is the
/// steady cost of City-level detail under the unit file's MemoryMax.
const MAX_DATABASE_BYTES: u64 = 128 * 1024 * 1024;

/// Fetches the selected provider's database onto disk, replacing whatever was
/// there, and returns its size in bytes.
///
/// Off the call path: the caller is the manual update button. The file lands
/// whole under a temporary name first, so a half-downloaded database never
/// becomes the one lookups read.
pub async fn download(app: &App) -> Result<(String, i64)> {
    let name = provider(app);
    if name == "unavailable" {
        bail!("无法读取地理库来源");
    }
    if name == "ipinfo" {
        bail!("ipinfo 是在线接口，没有本地数据库可更新");
    }
    let (urls, credentials) = download_url(app, name);
    let dest = mmdb_path(app, name);
    std::fs::create_dir_all(dest.parent().expect("geoip/ under data/"))?;
    // Named per call rather than fixed: two updates that overlap then write
    // two files, and one abandoned below cannot take the other's with it.
    let token = &crate::auth::random_token()[..16];
    let part = dest.with_extension(format!("{token}.part"));
    let tmp = dest.with_extension(format!("{token}.tmp"));
    // Gone on every way out of this function, the abrupt ones included: a
    // handler dropped mid-download -- its client gone -- used to leave the
    // half-written file behind until the next update succeeded over that name.
    let (_part, _tmp) = (crate::Scratch::new(&part), crate::Scratch::new(&tmp));

    let mut last_err = anyhow::anyhow!("no URL tried");
    for url in urls.split('|') {
        let cleanup = |last_err: anyhow::Error| {
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(&tmp);
            last_err
        };
        let mut request = app.http.get(url).timeout(std::time::Duration::from_secs(300));
        if let Some((account, key)) = credentials.as_ref() {
            if account.is_empty() || key.is_empty() {
                bail!("maxmind 需要先在设置里填入账户 ID 和 license key");
            }
            request = request.basic_auth(account, Some(key));
        }
        let fetched = request.send().await.and_then(|res| res.error_for_status());
        let mut res = match fetched {
            Ok(res) => res,
            Err(e) => {
                last_err = e.into();
                continue;
            }
        };
        // Streamed straight to disk: whatever the answer's size, only one
        // chunk is in memory at a time, and a body past the ceiling is cut off
        // mid-transfer rather than buffered first.
        if let Err(e) = stream_capped(&mut res, MAX_DATABASE_BYTES, &part).await {
            last_err = cleanup(e);
            continue;
        }
        // db-ip ships gzip; MaxMind's update endpoint answers the raw mmdb.
        // Told apart by magic bytes rather than the URL, so a provider changing
        // its mind about compression keeps working. Off the runtime and through
        // the disk for the same reason as the download: the expansion of a City
        // database never lives in memory on its way to the file.
        let expanded = {
            let (src, dst) = (part.clone(), tmp.clone());
            match tokio::task::spawn_blocking(move || expand_if_gzip(&src, &dst, MAX_DATABASE_BYTES)).await {
                Ok(Ok(expanded)) => expanded,
                Ok(Err(e)) => {
                    last_err = cleanup(e);
                    continue;
                }
                Err(e) => {
                    last_err = cleanup(e.into());
                    continue;
                }
            }
        };
        let _ = expanded; // only the file's own size is reported, read below
                          // Parsed before it replaces anything: a truncated or non-mmdb answer
                          // must not become the database lookups read.
        if let Err(e) = Reader::open_readfile(&tmp).context("the download is not an mmdb database") {
            last_err = cleanup(e);
            continue;
        }
        let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or_default();
        let _ = std::fs::remove_file(&part);
        std::fs::rename(&tmp, &dest)?;
        forget();
        return Ok((name.to_owned(), size as i64));
    }
    Err(last_err.context(format!("下载 {name} 数据库失败")))
}

/// Writes the response body to `to` as it arrives, refusing to write past
/// `cap` bytes. The hub's memory holds one chunk at a time; the disk under
/// `data/` is what a database of this size belongs on.
async fn stream_capped(res: &mut reqwest::Response, cap: u64, to: &std::path::Path) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(to).await?;
    let mut written: u64 = 0;
    while let Some(chunk) = res.chunk().await? {
        written += chunk.len() as u64;
        if written > cap {
            anyhow::bail!("the answer is larger than the {cap} bytes this fetch allows");
        }
        file.write_all(&chunk).await?;
    }
    file.sync_all().await?;
    Ok(())
}

/// Turns the file just downloaded at `src` into the one to install at `dst`:
/// gunzipped when its magic bytes say gzip, moved verbatim otherwise. The
/// expansion is capped like the download -- a small gzip that expands without
/// end is the other shape an oversized answer takes -- and truncated at the
/// cap exactly like one that fails to parse, below.
fn expand_if_gzip(src: &std::path::Path, dst: &std::path::Path, cap: u64) -> Result<bool> {
    use std::io::{BufReader, Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(src)?;
    let mut magic = [0u8; 2];
    let read = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    if read == 2 && magic == [0x1f, 0x8b] {
        let mut decoder = flate2::read::GzDecoder::new(BufReader::new(file));
        let mut limited = (&mut decoder).take(cap);
        let mut out = std::fs::File::create(dst)?;
        std::io::copy(&mut limited, &mut out).context("gunzip")?;
        out.sync_all()?;
        Ok(true)
    } else {
        std::fs::rename(src, dst)?;
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two shapes `expand_if_gzip` answers for: a gzip lands expanded, a
    /// plain file lands moved, and both report which. The cap is exercised by
    /// a gzip that would expand past it: the output is cut at the cap, exactly
    /// as a download past the cap is, and the caller's parse-or-refuse step
    /// below is what rejects it -- the reader cannot open half a database.
    #[test]
    fn a_download_expands_when_gzipped_and_moves_when_not() {
        use flate2::write::GzEncoder;
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!("monitor-geo-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("downloaded");
        let dst = dir.join("installed");

        // Plain: moved, not copied through a decoder.
        std::fs::write(&src, b"not gzip at all").unwrap();
        assert!(!expand_if_gzip(&src, &dst, 1024).unwrap());
        assert_eq!(std::fs::read(&dst).unwrap(), b"not gzip at all");
        assert!(!src.exists(), "moved, not copied");

        // Gzip: expanded on the way to the file.
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"the database bytes").unwrap();
        std::fs::write(&src, encoder.finish().unwrap()).unwrap();
        assert!(expand_if_gzip(&src, &dst, 1024).unwrap());
        assert_eq!(std::fs::read(&dst).unwrap(), b"the database bytes");

        // A gzip expanding past the cap is cut at the cap, not buffered whole.
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&[0u8; 4096]).unwrap();
        std::fs::write(&src, encoder.finish().unwrap()).unwrap();
        assert!(expand_if_gzip(&src, &dst, 16).unwrap());
        assert_eq!(std::fs::metadata(&dst).unwrap().len(), 16, "truncated at the cap");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_provider_has_a_private_path_and_recalculation_is_source_bound() {
        let app = App::for_test(crate::db::Db::open(":memory:").unwrap());
        assert_ne!(mmdb_path(&app, "maxmind"), mmdb_path(&app, "dbip"));
        app.db.set("geoip_provider", "dbip").unwrap();
        assert!(app.db.replace_countries("maxmind", Vec::new()).is_err());
        assert!(recalculate(&app).is_err());
    }

    #[test]
    fn local_geoip_provider_never_falls_back_to_online_ipinfo() {
        let app = App::for_test(crate::db::Db::open(":memory:").unwrap());
        assert!(matches!(lookup(&app, "1.1.1.1"), Lookup::Online));
        app.db.set("geoip_provider", "maxmind").unwrap();
        assert!(matches!(lookup(&app, "1.1.1.1"), Lookup::Miss));
        app.db.set("geoip_provider", "dbip").unwrap();
        assert!(matches!(lookup(&app, "1.1.1.1"), Lookup::Miss));
    }

    #[tokio::test]
    async fn online_geo_caches_ips_paces_requests_and_backs_off_on_429() {
        let geo = OnlineGeo::with_spacing(Duration::from_millis(25));
        let (_tx, rx) = tokio::sync::watch::channel(false);

        assert_eq!(geo.cached("1.1.1.1"), None);
        geo.remember("1.1.1.1", "US");
        assert_eq!(geo.cached("1.1.1.1").as_deref(), Some("US"));

        let t0 = Instant::now();
        assert!(geo.acquire_slot(&rx).await);
        assert!(geo.acquire_slot(&rx).await);
        assert!(t0.elapsed() >= Duration::from_millis(20), "second slot must be paced");

        let d1 = geo.record_rate_limited("203.0.113.1").await;
        assert_eq!(d1, Duration::from_secs(60));
        assert!(!geo.acquire_slot(&rx).await, "requests yield during active 429 cooldown");

        let d2 = geo.record_rate_limited("203.0.113.2").await;
        assert_eq!(d2, Duration::from_secs(120));
        geo.record_success().await;
    }
}
