//! Upload identities, space budgeting and offline recovery.
use crate::{auth, db::Db, App, Scratch};
use anyhow::Result;
use axum::http::HeaderMap;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::Path;

pub const MAX_RESTORE: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_THEME: u64 = 32 * 1024 * 1024;
// Serialize a single append or final replacement. Independent upload ids
// keep interleaved multi-request transfers isolated between acquisitions.
pub static RESTORE_UPLOAD: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
pub static THEME_UPLOAD: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

#[derive(Deserialize)]
pub struct Chunk {
    pub offset: u64,
    pub total: u64,
    /// Restore only, and read on the last piece: go ahead although the backup
    /// fails the checksum it was taken with, the operator having confirmed it
    /// in the panel. Spelled `force=true` in the query string -- the one
    /// spelling a query string reads as true. See `db_restore`.
    #[serde(default)]
    pub force: bool,
}

pub fn upload_path(app: &App, h: &HeaderMap, c: &Chunk, theme: bool) -> Result<String> {
    let nonce = match h.get("x-upload-id") {
        Some(value) => {
            let id = value.to_str()?;
            anyhow::ensure!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()), "上传编号无效");
            id.to_owned()
        }
        None => {
            anyhow::ensure!(c.offset == 0, "分片上传需要独立编号，请刷新后重试");
            auth::random_token()
        }
    };
    let key = auth::sha256(&format!(
        "{nonce}:{}:{}:{}",
        auth::current_session(h).unwrap_or_default(),
        c.total,
        c.force
    ));
    Ok(if theme {
        app.themes.join(format!(".upload-{key}.tmp")).to_string_lossy().into_owned()
    } else {
        format!("{}.upload-{key}.tmp", app.db.file())
    })
}

fn room(path: &Path, required: u64) -> Result<()> {
    let dir = path.parent().filter(|v| !v.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let stat = rustix::fs::statvfs(dir)?;
    let available = stat.f_bavail.saturating_mul(stat.f_frsize);
    anyhow::ensure!(
        available >= required.saturating_add(64 << 20),
        "剩余磁盘空间不足，至少需要 {} MiB（含临时空间）",
        (required >> 20) + 64
    );
    Ok(())
}

/// The source stays intact. SQLite checks and migrates a private copy, and
/// hard_link atomically refuses any pre-existing destination.
pub fn restore_to_new(source: &str, dest: &str) -> Result<i64> {
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::OpenOptionsExt;
    anyhow::ensure!(!dest.is_empty() && !Path::new(dest).try_exists()?, "请指定不存在的新数据库路径");
    for suffix in ["-wal", "-shm", "-journal"] {
        anyhow::ensure!(!Path::new(&format!("{dest}{suffix}")).try_exists()?, "目标存在旧日志，请另选空目录");
        anyhow::ensure!(
            !Path::new(&format!("{source}{suffix}")).try_exists()?,
            "请选择面板导出的独立备份文件"
        );
    }
    let mut input = File::open(source)?;
    anyhow::ensure!(input.metadata()?.is_file(), "备份必须是普通文件");
    room(Path::new(dest), input.metadata()?.len().saturating_mul(2))?;
    let tmp = format!("{dest}.restoring-{}.tmp", auth::random_token());
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let _guards = ["", "-wal", "-shm", "-journal"].map(|s| Scratch::new(format!("{tmp}{s}")));
    std::io::copy(&mut input, &mut file)?;
    file.sync_all()?;
    drop(file);
    let db = Db::open(":memory:")?;
    db.check_backup(&tmp)?;
    let conn = rusqlite::Connection::open(&tmp)?;
    conn.execute_batch("PRAGMA journal_mode=DELETE; BEGIN; DELETE FROM session; DELETE FROM setting WHERE key IN ('backup_checksum','register_key','register_until'); COMMIT;")?;
    let nodes = conn.query_row("SELECT COUNT(*) FROM node", [], |r| r.get(0))?;
    drop(conn);
    File::open(&tmp)?.sync_all()?;
    std::fs::hard_link(&tmp, dest)?;
    Ok(nodes)
}

pub async fn receive(
    path: &str,
    chunk: &Chunk,
    max: u64,
    body: axum::body::Body,
    headers: &HeaderMap,
) -> Result<u64> {
    let legacy = !headers.contains_key("x-upload-id");
    let checksum = headers.get("x-chunk-sha256").map(|v| v.to_str()).transpose()?;
    if chunk.total <= max {
        let reserve = if max == MAX_RESTORE { chunk.total.saturating_mul(2) } else { 128 << 20 };
        room(Path::new(path), chunk.total.saturating_sub(chunk.offset) + reserve)?;
    }
    let result = receive_inner(path, chunk, max, checksum, body).await;
    if legacy && result.as_ref().ok() != Some(&chunk.total) {
        let _ = std::fs::remove_file(path);
        result?;
        anyhow::bail!("分片上传需要独立编号，请刷新后重试");
    }
    result
}

pub(crate) async fn receive_inner(
    path: &str,
    chunk: &Chunk,
    max: u64,
    checksum: Option<&str>,
    body: axum::body::Body,
) -> Result<u64> {
    if chunk.total == 0 || chunk.total > max {
        anyhow::bail!("文件必须在 1 字节到 {} MiB 之间", max / 1024 / 1024);
    }
    if chunk.offset > chunk.total {
        anyhow::bail!("分片位置越过了文件末尾");
    }

    let mut options = std::fs::OpenOptions::new();
    // Only the first piece may create the file, and it truncates: whatever an
    // interrupted upload left behind is overwritten rather than accumulated.
    if chunk.offset == 0 {
        options.write(true).create(true).truncate(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!("这次上传已经不在了，请从头开始")
        }
        Err(e) => return Err(e.into()),
    };

    let already = file.metadata()?.len();
    if already != chunk.offset {
        anyhow::bail!("分片接不上：已经收到 {already} 字节，这一片却从 {} 开始", chunk.offset);
    }

    match append(&mut file, chunk, body, checksum).await {
        Ok(received) => Ok(chunk.offset + received),
        Err(e) => {
            // Undo a partially written piece so a retry aligns again.
            let _ = file.set_len(chunk.offset);
            Err(e)
        }
    }
}

/// Streams one request body onto the end of `file`. The byte count is checked
/// here as well as by the route's body limit: these are the only paths on the hub
/// that write a caller's bytes to disk, so they do not depend on a layer that
/// could be reordered away.
async fn append(
    file: &mut std::fs::File,
    chunk: &Chunk,
    body: axum::body::Body,
    checksum: Option<&str>,
) -> Result<u64, anyhow::Error> {
    use std::io::Write;
    use std::pin::Pin;

    let mut stream = body.into_data_stream();
    let mut received = 0u64;
    let mut hash = Sha256::new();
    while let Some(piece) =
        std::future::poll_fn(|cx| futures_core::Stream::poll_next(Pin::new(&mut stream), cx)).await
    {
        let piece = piece?;
        received += piece.len() as u64;
        if chunk.offset + received > chunk.total {
            anyhow::bail!("这一片超出了声明的文件大小");
        }
        hash.update(&piece);
        file.write_all(&piece)?;
    }
    anyhow::ensure!(received > 0, "分片不能为空");
    if let Some(expected) = checksum {
        anyhow::ensure!(expected == hex::encode(hash.finalize()), "分片校验不符");
    }
    Ok(received)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn interleaved_uploads_never_share_a_file_or_size() {
        let app = App::for_test(Db::open(":memory:").unwrap());
        let a = Chunk { offset: 0, total: 8, force: false };
        let b = Chunk { offset: 4, total: 8, force: false };
        let headers = |id: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-upload-id", id.parse().unwrap());
            h
        };
        let one = headers(&auth::random_token()[..32]);
        let two = headers(&auth::random_token()[..32]);
        let file = |h: &HeaderMap, c: &Chunk| {
            std::env::temp_dir().join(upload_path(&app, h, c, false).unwrap()).to_string_lossy().into_owned()
        };
        let p = file(&one, &a);
        let q = file(&two, &a);
        let _guards = [Scratch::new(&p), Scratch::new(&q)];
        assert_ne!(p, q);
        assert_ne!(p, file(&one, &Chunk { offset: 4, total: 12, force: false }));
        assert_eq!(p, file(&one, &b));
        receive(&p, &a, MAX_RESTORE, "AAAA".into(), &one).await.unwrap();
        receive(&q, &a, MAX_RESTORE, "BBBB".into(), &two).await.unwrap();
        let mut bad = one.clone();
        bad.insert("x-chunk-sha256", "wrong".parse().unwrap());
        assert!(receive(&p, &b, MAX_RESTORE, "aaaa".into(), &bad).await.is_err());
        receive(&p, &b, MAX_RESTORE, "aaaa".into(), &one).await.unwrap();
        assert_eq!(std::fs::read(p).unwrap(), b"AAAAaaaa");
        assert_eq!(std::fs::read(q).unwrap(), b"BBBB");
    }

    #[test]
    fn offline_recovery_preserves_source_and_never_overwrites() {
        let dir = std::env::temp_dir().join(auth::random_token());
        std::fs::create_dir(&dir).unwrap();
        let _guard = Scratch::new(&dir);
        let name = |n: &str| dir.join(n).to_str().unwrap().to_owned();
        let db = Db::open(&name("live")).unwrap();
        db.create_session("test", i64::MAX, "ip").unwrap();
        db.backup_into(&name("copy")).unwrap();
        let before = std::fs::read(name("copy")).unwrap();
        assert_eq!(restore_to_new(&name("copy"), &name("out")).unwrap(), 0);
        assert!(restore_to_new(&name("copy"), &name("out")).is_err());
        assert!(Db::open(&name("out")).unwrap().sessions().unwrap().is_empty());
        assert_eq!(std::fs::read(name("copy")).unwrap(), before);
    }
}
