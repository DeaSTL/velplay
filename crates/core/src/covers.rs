//! Cover art, downloaded once and kept on disk, so the window, notifications
//! and anything reading MPRIS can all show it.
//!
//! Concurrent requests for the same cover ID are deduplicated in memory so
//! cover rendering and tint extraction never double-download or race on temp files.

use crate::backend::MusicBackend;
#[cfg(feature = "backend-subsonic")]
use crate::subsonic::Client;
use anyhow::{Context, Result, anyhow};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use tokio::sync::broadcast;

/// Covers are fetched at this size and scaled down for thumbnails.
const SIZE: u32 = 300;
const EXTENSIONS: [&str; 4] = ["jpg", "png", "webp", "gif"];
/// Soft disk cache cap (oldest files pruned in background once per session).
const MAX_DISK_BYTES: u64 = 150 << 20;

type InFlight = HashMap<String, broadcast::Sender<std::result::Result<PathBuf, String>>>;

fn in_flight() -> &'static Mutex<InFlight> {
    static MAP: OnceLock<Mutex<InFlight>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

static PART_SEQ: AtomicU64 = AtomicU64::new(0);
static PRUNE_STARTED: AtomicBool = AtomicBool::new(false);

/// The cover's file, if it's been downloaded.
#[cfg(feature = "backend-subsonic")]
pub fn cached(client: &Client, id: &str) -> Option<PathBuf> {
    cached_for(client, id)
}

/// The cover's file for any [`MusicBackend`], if it's been downloaded.
pub fn cached_for(backend: &dyn MusicBackend, id: &str) -> Option<PathBuf> {
    let (target, raw_id) = backend.resolve_cover_target(id).unwrap_or((backend, id));
    let cache_key = target.cache_key();
    let stem = dir_for(&cache_key)?.join(file_stem(raw_id));
    EXTENSIONS
        .iter()
        .map(|ext| stem.with_extension(ext))
        .find(|path| path.is_file())
}

/// The cover's file, downloading it first if need be. Deduplicates concurrent
/// fetches for the same `(cache_key, id)` and writes atomically via a unique
/// temp filename.
#[cfg(feature = "backend-subsonic")]
pub async fn fetch(client: &Client, id: &str) -> Result<PathBuf> {
    fetch_from(client, id).await
}

/// The cover's file for any [`MusicBackend`], downloading it first if need be.
pub async fn fetch_from(backend: &dyn MusicBackend, id: &str) -> Result<PathBuf> {
    let (target, raw_id) = backend.resolve_cover_target(id).unwrap_or((backend, id));
    let cache_key = target.cache_key();
    let dir = dir_for(&cache_key).context("no cache directory")?;
    let stem = file_stem(raw_id);
    let key = format!("{cache_key}/{stem}");

    // Fast path: check disk cache off the async worker thread only if not already in flight.
    let (mut rx, tx_leader) = {
        let mut map = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = map.get(&key) {
            (Some(tx.subscribe()), None)
        } else {
            let (tx, _) = broadcast::channel(1);
            map.insert(key.clone(), tx.clone());
            (None, Some(tx))
        }
    };

    if let Some(rx) = rx.take() {
        let mut rx = rx;
        return match rx.recv().await {
            Ok(Ok(path)) => Ok(path),
            Ok(Err(e)) => Err(anyhow!("{e}")),
            Err(_) => Err(anyhow!("cover fetch cancelled")),
        };
    }

    let Some(tx) = tx_leader else {
        return Err(anyhow!("cover fetch leader missing"));
    };
    let result = fetch_uncached(target, raw_id, dir, stem).await;
    {
        let mut map = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&key);
    }
    match &result {
        Ok(path) => {
            let _ = tx.send(Ok(path.clone()));
        }
        Err(e) => {
            let _ = tx.send(Err(format!("{e:#}")));
        }
    }
    result
}

async fn fetch_uncached(
    backend: &dyn MusicBackend,
    id: &str,
    dir: PathBuf,
    stem: String,
) -> Result<PathBuf> {
    let probe_dir = dir.clone();
    let probe_stem = stem.clone();
    if let Some(path) = tokio::task::spawn_blocking(move || find_in(&probe_dir, &probe_stem))
        .await
        .ok()
        .flatten()
    {
        return Ok(path);
    }

    let bytes = backend.cover_art(id, SIZE).await?;
    let ext = extension(&bytes);
    let path = dir.join(&stem).with_extension(ext);
    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let partial = dir.join(format!("{stem}.{}-{seq}.part", std::process::id()));

    let write_dir = dir.clone();
    let write_path = path.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        std::fs::create_dir_all(&write_dir)?;
        std::fs::write(&partial, &bytes)?;
        if let Err(e) = std::fs::rename(&partial, &write_path) {
            let _ = std::fs::remove_file(&partial);
            return Err(e.into());
        }
        Ok(())
    })
    .await??;

    if !PRUNE_STARTED.swap(true, Ordering::Relaxed) {
        tokio::task::spawn_blocking(move || prune_dir(&dir));
    }

    Ok(path)
}

fn find_in(dir: &std::path::Path, stem: &str) -> Option<PathBuf> {
    let base = dir.join(stem);
    EXTENSIONS
        .iter()
        .map(|ext| base.with_extension(ext))
        .find(|path| path.is_file())
}

fn prune_dir(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let path = entry.path();
        // Clean up any orphaned `.part` files from prior crashes.
        if path.extension().and_then(|e| e.to_str()) == Some("part") {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let len = meta.len();
        let mtime = meta
            .modified()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        total = total.saturating_add(len);
        files.push((path, len, mtime));
    }
    if total <= MAX_DISK_BYTES {
        return;
    }
    files.sort_by_key(|(_, _, mtime)| *mtime);
    for (path, len, _) in files {
        if total <= MAX_DISK_BYTES {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Kept apart per backend and account, whose cover ids may overlap.
fn dir_for(cache_key: &str) -> Option<PathBuf> {
    static BASE: OnceLock<Option<PathBuf>> = OnceLock::new();
    let base = BASE
        .get_or_init(|| dirs::cache_dir().map(|d| d.join("velplay/covers")))
        .as_ref()?;
    Some(base.join(cache_key))
}

/// Ids come from the backend, so only safe characters reach the file name.
/// Short ids (<= 64 chars) keep their existing deterministic character mapping
/// so existing disk caches stay valid; long ids (e.g. CDN URLs) are hashed to
/// avoid `ENAMETOOLONG`.
fn file_stem(id: &str) -> String {
    if id.len() > 64 {
        let digest = md5::compute(id.as_bytes());
        return format!("h-{digest:x}");
    }
    id.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => c,
            _ => '_',
        })
        .collect()
}

/// Image readers go by the extension, so it has to match the contents.
fn extension(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG") {
        "png"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "webp"
    } else if bytes.starts_with(b"GIF") {
        "gif"
    } else {
        "jpg"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_and_match_the_contents() {
        assert_eq!(file_stem("al-12/../x y"), "al-12____x_y");
        // Exactly 64 chars stays unhashed for backwards-compatible cache layout.
        let max_short = "a".repeat(64);
        assert_eq!(file_stem(&max_short), max_short);
        // >64 chars (e.g. CDN URLs) hash deterministically to `h-<md5>`.
        let long_url = "https://i.scdn.co/image/ab67616d0000b2730123456789abcdef0123456789abcdef";
        assert!(long_url.len() > 64);
        assert_eq!(
            file_stem(long_url),
            format!("h-{:x}", md5::compute(long_url.as_bytes()))
        );
        assert_eq!(extension(b"\x89PNG\r\n"), "png");
        assert_eq!(extension(b"RIFF\0\0\0\0WEBPVP8"), "webp");
        assert_eq!(extension(b"\xff\xd8\xff"), "jpg");
    }
}
