//! Zero-auth Radio Browser live internet radio backend.

use crate::backend::{
    AudioSource, AuthKind, BackendCapabilities, BoxFuture, MusicBackend, ProviderDescriptor,
};
use crate::model::{Found, Song, StarKind, Station};
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const USER_AGENT: &str = "velplay/0.1";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_PLAYLIST_BYTES: usize = 64 * 1024;
const MAX_PLAYLIST_HOPS: usize = 2;
const MAX_FAVICON_BYTES: usize = 2 * 1024 * 1024;

const DEFAULT_MIRRORS: [&str; 3] = [
    "https://de1.api.radio-browser.info",
    "https://fi1.api.radio-browser.info",
    "https://at1.api.radio-browser.info",
];

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// User-configured extra internet radio station.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct CustomStation {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub homepage: Option<String>,
}

/// Capabilities supported by the Radio Browser backend.
pub fn capabilities() -> BackendCapabilities {
    BackendCapabilities {
        radio: true,
        search: true,
        starred: true,
        ..BackendCapabilities::none()
    }
}

/// Static descriptor for the Radio Browser provider.
pub fn descriptor() -> ProviderDescriptor {
    ProviderDescriptor {
        id: "radio".to_owned(),
        name: "Radio Browser".to_owned(),
        auth: AuthKind::None,
        capabilities: capabilities(),
    }
}

/// Internal unified station metadata used for caching, starring, and mapping to
/// [`Station`] / [`Song`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StationMeta {
    id: String,
    name: String,
    stream_url: String,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    favicon: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    codec: Option<String>,
    #[serde(default)]
    bitrate: Option<u32>,
}

impl StationMeta {
    fn from_custom(station: &CustomStation) -> Option<Self> {
        let stream_url = station.url.trim();
        if stream_url.is_empty() {
            return None;
        }
        let name = station.name.trim();
        let name = if name.is_empty() {
            stream_url.to_owned()
        } else {
            name.to_owned()
        };
        let digest = md5::compute(stream_url.as_bytes());
        Some(Self {
            id: format!("custom:{digest:x}"),
            name,
            stream_url: stream_url.to_owned(),
            homepage: clean_opt(station.homepage.as_deref()),
            favicon: None,
            country: None,
            tags: None,
            codec: None,
            bitrate: None,
        })
    }

    fn from_url_fallback(stream_url: &str) -> Self {
        Self {
            id: format!("url:{stream_url}"),
            name: stream_url.to_owned(),
            stream_url: stream_url.to_owned(),
            homepage: None,
            favicon: None,
            country: None,
            tags: None,
            codec: None,
            bitrate: None,
        }
    }

    fn to_station(&self) -> Station {
        Station {
            id: self.id.clone(),
            name: self.name.clone(),
            stream_url: self.stream_url.clone(),
            source: None,
        }
    }

    fn artist_label(&self) -> String {
        let country = self
            .country
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let primary_tag = self.tags.as_deref().and_then(|tags| {
            tags.split(',')
                .map(str::trim)
                .find(|tag| !tag.is_empty())
        });
        match (country, primary_tag) {
            (Some(c), Some(t)) => format!("{c} · {t}"),
            (Some(c), None) => c.to_owned(),
            (None, Some(t)) => t.to_owned(),
            (None, None) => "Internet Radio".to_owned(),
        }
    }

    fn to_song(&self, starred: bool) -> Song {
        Song {
            id: format!("url:{}", self.stream_url),
            title: self.name.clone(),
            artist: self.artist_label(),
            album: "Live Radio".to_owned(),
            track: None,
            disc_number: None,
            duration: 0,
            suffix: self.codec.clone(),
            content_type: None,
            bit_rate: self.bitrate,
            sampling_rate: None,
            bit_depth: None,
            album_id: None,
            artist_id: None,
            starred,
            cover_art: self.favicon.clone(),
            source: None,
        }
    }
}

/// Raw station entry returned by the Radio Browser JSON API.
#[derive(Debug, Clone, Deserialize)]
struct ApiStation {
    #[serde(default)]
    stationuuid: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    url_resolved: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    favicon: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    codec: Option<String>,
    #[serde(default)]
    bitrate: Option<u32>,
}

impl ApiStation {
    fn into_meta(self) -> Option<StationMeta> {
        let stream_url = clean_opt(self.url_resolved.as_deref())
            .or_else(|| clean_opt(self.url.as_deref()))?;
        let name = clean_opt(self.name.as_deref()).unwrap_or_else(|| stream_url.clone());
        let id = clean_opt(self.stationuuid.as_deref())
            .unwrap_or_else(|| format!("url:{stream_url}"));
        let favicon = clean_opt(self.favicon.as_deref()).filter(|u| is_http_url(u));
        let codec = clean_opt(self.codec.as_deref()).map(|c| c.to_ascii_lowercase());
        let bitrate = self.bitrate.filter(|&b| b > 0);
        Some(StationMeta {
            id,
            name,
            stream_url,
            homepage: clean_opt(self.homepage.as_deref()),
            favicon,
            country: clean_opt(self.country.as_deref()),
            tags: clean_opt(self.tags.as_deref()),
            codec,
            bitrate,
        })
    }
}

#[derive(Default)]
struct RadioState {
    starred: Vec<StationMeta>,
    by_url: HashMap<String, StationMeta>,
    by_id: HashMap<String, String>,
}

impl RadioState {
    fn remember(&mut self, meta: StationMeta) {
        self.by_id.insert(meta.id.clone(), meta.stream_url.clone());
        self.by_url.insert(meta.stream_url.clone(), meta);
    }

    fn is_starred_url(&self, stream_url: &str) -> bool {
        self.starred.iter().any(|s| s.stream_url == stream_url)
    }

    fn resolve_meta(&self, id: &str) -> Option<StationMeta> {
        if let Some(url) = id.strip_prefix("url:") {
            let url = url.trim();
            if url.is_empty() {
                return None;
            }
            return self
                .by_url
                .get(url)
                .cloned()
                .or_else(|| self.starred.iter().find(|s| s.stream_url == url).cloned())
                .or_else(|| Some(StationMeta::from_url_fallback(url)));
        }
        if let Some(url) = self.by_id.get(id)
            && let Some(meta) = self.by_url.get(url)
        {
            return Some(meta.clone());
        }
        if let Some(meta) = self
            .starred
            .iter()
            .find(|s| s.id == id || s.stream_url == id)
        {
            return Some(meta.clone());
        }
        if is_http_url(id) {
            return self
                .by_url
                .get(id)
                .cloned()
                .or_else(|| Some(StationMeta::from_url_fallback(id)));
        }
        None
    }
}

struct RadioInner {
    http: reqwest::Client,
    mirrors: Vec<String>,
    custom_stations: Vec<StationMeta>,
    starred_path: Option<PathBuf>,
    state: Mutex<RadioState>,
    write_lock: Mutex<()>,
}

/// Zero-auth Radio Browser API client and live internet radio [`MusicBackend`].
#[derive(Clone)]
pub struct RadioBrowserClient(Arc<RadioInner>);

impl RadioBrowserClient {
    /// Creates a new Radio Browser client.
    ///
    /// If `api_url` is `Some` and non-empty, it is normalized and tried before
    /// the built-in Radio Browser mirror list. `extra_stations` are prepended
    /// to [`MusicBackend::stations`]. `state_dir` overrides the directory used
    /// for `radio-starred.json` (defaulting to `$XDG_STATE_HOME/velplay`).
    pub fn new(
        api_url: Option<&str>,
        extra_stations: Vec<CustomStation>,
        state_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(30))
            .build()?;

        let mut mirrors = Vec::with_capacity(DEFAULT_MIRRORS.len() + 1);
        if let Some(custom) = api_url.and_then(normalize_mirror) {
            mirrors.push(custom);
        }
        for mirror in DEFAULT_MIRRORS {
            if !mirrors.iter().any(|m| m.eq_ignore_ascii_case(mirror)) {
                mirrors.push(mirror.to_owned());
            }
        }

        let starred_path = match state_dir {
            Some(dir) => Some(dir.join("radio-starred.json")),
            None => dirs::state_dir()
                .or_else(dirs::data_local_dir)
                .map(|d| d.join("velplay/radio-starred.json")),
        };

        let custom_stations: Vec<StationMeta> = extra_stations
            .iter()
            .filter_map(StationMeta::from_custom)
            .collect();

        let loaded_starred = starred_path
            .as_deref()
            .map(load_starred_file)
            .unwrap_or_default();

        let mut state = RadioState::default();
        for meta in &custom_stations {
            state.remember(meta.clone());
        }
        for meta in &loaded_starred {
            state.remember(meta.clone());
        }
        state.starred = loaded_starred;

        Ok(Self(Arc::new(RadioInner {
            http,
            mirrors,
            custom_stations,
            starred_path,
            state: Mutex::new(state),
            write_lock: Mutex::new(()),
        })))
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        let mut last_err: Option<anyhow::Error> = None;
        for mirror in &self.0.mirrors {
            let url = format!("{mirror}{path}");
            let resp = match self
                .0
                .http
                .get(&url)
                .query(query)
                .timeout(REQUEST_TIMEOUT)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    last_err = Some(anyhow::Error::from(e).context(format!("request to {url} failed")));
                    continue;
                }
            };
            let status = resp.status();
            if status.is_server_error() {
                last_err = Some(anyhow!("Radio Browser mirror {mirror} returned HTTP {status}"));
                continue;
            }
            let resp = resp
                .error_for_status()
                .with_context(|| format!("Radio Browser request to {url} failed"))?;
            let bytes = resp
                .bytes()
                .await
                .with_context(|| format!("failed reading response from {url}"))?;
            let parsed = serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid JSON response from {url}"))?;
            return Ok(parsed);
        }
        Err(last_err.unwrap_or_else(|| anyhow!("no Radio Browser mirrors configured")))
    }

    /// Opens a live audio stream URL, automatically resolving `.m3u`, `.m3u8`,
    /// and `.pls` stream playlists and requesting ICY stream metadata.
    pub async fn open_live_url(&self, url: &str) -> Result<AudioSource> {
        let mut current = url.trim().to_owned();
        if current.is_empty() {
            bail!("station stream URL is empty");
        }

        for hop in 0..=MAX_PLAYLIST_HOPS {
            if is_playlist_url(&current) {
                if hop == MAX_PLAYLIST_HOPS {
                    bail!("too many nested stream playlists starting from {url}");
                }
                let resp = self
                    .0
                    .http
                    .get(&current)
                    .timeout(REQUEST_TIMEOUT)
                    .send()
                    .await
                    .with_context(|| format!("failed fetching playlist {current}"))?
                    .error_for_status()
                    .with_context(|| format!("playlist request failed for {current}"))?;
                let body = read_capped(resp, MAX_PLAYLIST_BYTES)
                    .await
                    .with_context(|| format!("failed reading playlist {current}"))?;
                let text = String::from_utf8_lossy(&body);
                let next = parse_stream_playlist(&text).ok_or_else(|| {
                    anyhow!("playlist at {current} did not contain a playable stream URL")
                })?;
                current = next;
                continue;
            }

            let resp = self
                .0
                .http
                .get(&current)
                .header("Icy-MetaData", "1")
                .send()
                .await
                .with_context(|| format!("failed opening live stream {current}"))?
                .error_for_status()
                .with_context(|| format!("live stream returned error for {current}"))?;

            let mime = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);

            if mime.as_deref().is_some_and(is_playlist_content_type) {
                if hop == MAX_PLAYLIST_HOPS {
                    bail!("too many nested stream playlists starting from {url}");
                }
                let body = tokio::time::timeout(
                    REQUEST_TIMEOUT,
                    read_capped(resp, MAX_PLAYLIST_BYTES),
                )
                .await
                .map_err(|_| anyhow!("timed out reading stream playlist from {current}"))?
                .with_context(|| format!("failed reading playlist {current}"))?;
                let text = String::from_utf8_lossy(&body);
                let next = parse_stream_playlist(&text).ok_or_else(|| {
                    anyhow!("playlist at {current} did not contain a playable stream URL")
                })?;
                current = next;
                continue;
            }

            if let Some(ct) = mime.as_deref() {
                let lower = ct.to_ascii_lowercase();
                if lower.contains("text/html") {
                    bail!("station URL returned an HTML page ({ct}), not an audio stream");
                }
            }

            return Ok(AudioSource::Http {
                response: resp,
                suffix: None,
                mime,
                live: true,
            });
        }

        bail!("could not resolve playable stream URL for {url}")
    }

    async fn fetch_stations(&self) -> Result<Vec<Station>> {
        let api_stations: Vec<ApiStation> = self
            .get_json("/json/stations/topvote/100", &[("hidebroken", "true")])
            .await?;

        let fetched: Vec<StationMeta> = api_stations
            .into_iter()
            .filter_map(ApiStation::into_meta)
            .collect();

        let starred_snapshot = {
            let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            for meta in &fetched {
                state.remember(meta.clone());
            }
            state.starred.clone()
        };

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for meta in self
            .0
            .custom_stations
            .iter()
            .chain(starred_snapshot.iter())
            .chain(fetched.iter())
        {
            if seen.insert(meta.stream_url.clone()) {
                out.push(meta.to_station());
            }
        }
        Ok(out)
    }

    async fn search_stations(
        &self,
        query: &str,
        song_offset: usize,
        song_count: usize,
    ) -> Result<Found> {
        let query = query.trim();
        if query.is_empty() || song_count == 0 {
            return Ok(Found::default());
        }
        let limit = song_count.to_string();
        let offset = song_offset.to_string();
        let params = [
            ("name", query),
            ("limit", limit.as_str()),
            ("offset", offset.as_str()),
            ("hidebroken", "true"),
            ("order", "clickcount"),
            ("reverse", "true"),
        ];
        let api_stations: Vec<ApiStation> =
            self.get_json("/json/stations/search", &params).await?;

        let metas: Vec<StationMeta> = api_stations
            .into_iter()
            .filter_map(ApiStation::into_meta)
            .collect();

        let songs = {
            let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut songs = Vec::with_capacity(metas.len());
            for meta in metas {
                let is_starred = state.is_starred_url(&meta.stream_url);
                songs.push(meta.to_song(is_starred));
                state.remember(meta);
            }
            songs
        };

        Ok(Found {
            artists: Vec::new(),
            albums: Vec::new(),
            songs,
        })
    }

    async fn fetch_cover_art(&self, id: &str) -> Result<Bytes> {
        if !is_http_url(id) {
            bail!("Radio Browser cover art requires an http(s) favicon URL");
        }
        let resp = self
            .0
            .http
            .get(id)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("failed fetching station favicon {id}"))?
            .error_for_status()
            .with_context(|| format!("station favicon request failed for {id}"))?;

        if let Some(ct) = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            && ct.to_ascii_lowercase().starts_with("text/html")
        {
            bail!("station favicon URL returned HTML instead of an image");
        }

        if resp.content_length().is_some_and(|n| n > MAX_FAVICON_BYTES as u64) {
            bail!("station favicon exceeds size limit");
        }

        let bytes = read_capped_exact(resp, MAX_FAVICON_BYTES)
            .await
            .with_context(|| format!("failed reading station favicon {id}"))?;
        if bytes.is_empty() {
            bail!("station favicon response was empty");
        }
        Ok(Bytes::from(bytes))
    }

    async fn update_starred(&self, id: &str, on: bool) -> Result<()> {
        let to_persist = {
            let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            if on {
                let meta = state
                    .resolve_meta(id)
                    .ok_or_else(|| anyhow!("unknown radio station {id}"))?;
                state.remember(meta.clone());
                if let Some(existing) = state
                    .starred
                    .iter_mut()
                    .find(|s| s.stream_url == meta.stream_url)
                {
                    *existing = meta;
                } else {
                    state.starred.push(meta);
                }
            } else {
                let target_url = id
                    .strip_prefix("url:")
                    .map(str::trim)
                    .map(str::to_owned)
                    .or_else(|| state.by_id.get(id).cloned())
                    .or_else(|| is_http_url(id).then(|| id.to_owned()));
                state.starred.retain(|s| {
                    if s.id == id {
                        return false;
                    }
                    if let Some(ref url) = target_url
                        && &s.stream_url == url
                    {
                        return false;
                    }
                    true
                });
            }
            state.starred.clone()
        };

        if let Some(path) = self.0.starred_path.clone() {
            let payload = serde_json::to_vec_pretty(&to_persist)
                .context("failed serializing starred radio stations")?;
            let inner = Arc::clone(&self.0);
            tokio::task::spawn_blocking(move || {
                let _guard = inner.write_lock.lock().unwrap_or_else(|e| e.into_inner());
                write_atomic(&path, &payload)
            })
            .await
            .context("starred station save task panicked")??;
        }

        Ok(())
    }
}

impl MusicBackend for RadioBrowserClient {
    fn id(&self) -> &'static str {
        "radio"
    }

    fn display_name(&self) -> &'static str {
        "Radio Browser"
    }

    fn cache_key(&self) -> String {
        "radio-browser".to_owned()
    }

    fn capabilities(&self) -> BackendCapabilities {
        capabilities()
    }

    fn open_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
        Box::pin(async move {
            let url = if let Some(url) = song.id.strip_prefix("url:") {
                url.to_owned()
            } else if is_http_url(&song.id) {
                song.id.clone()
            } else {
                let state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                state
                    .by_id
                    .get(&song.id)
                    .cloned()
                    .ok_or_else(|| anyhow!("unknown radio station song id {}", song.id))?
            };
            self.open_live_url(&url).await
        })
    }

    fn open_station<'a>(&'a self, station: &'a Station) -> BoxFuture<'a, Result<AudioSource>> {
        Box::pin(self.open_live_url(&station.stream_url))
    }

    fn cover_art<'a>(&'a self, id: &'a str, _size: u32) -> BoxFuture<'a, Result<Bytes>> {
        Box::pin(self.fetch_cover_art(id))
    }

    fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
        let songs = {
            let state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            state.starred.iter().map(|m| m.to_song(true)).collect()
        };
        Box::pin(std::future::ready(Ok(Found {
            artists: Vec::new(),
            albums: Vec::new(),
            songs,
        })))
    }

    fn search_page<'a>(
        &'a self,
        query: &'a str,
        _artist_offset: usize,
        _artist_count: usize,
        _album_offset: usize,
        _album_count: usize,
        song_offset: usize,
        song_count: usize,
    ) -> BoxFuture<'a, Result<Found>> {
        Box::pin(self.search_stations(query, song_offset, song_count))
    }

    fn stations<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Station>>> {
        Box::pin(self.fetch_stations())
    }

    fn set_starred<'a>(&'a self, _kind: StarKind, id: &'a str, on: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.update_starred(id, on))
    }
}

/// Extracts the first HTTP(S) stream URL from an `.m3u`, `.m3u8`, or `.pls`
/// playlist payload.
pub fn parse_stream_playlist(body: &str) -> Option<String> {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') || line.starts_with('[')
        {
            continue;
        }
        if is_http_url(line) {
            return Some(line.to_owned());
        }
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            let value = value.trim();
            if is_pls_file_key(key) && is_http_url(value) {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn is_pls_file_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    bytes.len() > 4
        && bytes[..4].eq_ignore_ascii_case(b"file")
        && bytes[4..].iter().all(u8::is_ascii_digit)
}

fn is_http_url(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() > 7 && b[..7].eq_ignore_ascii_case(b"http://"))
        || (b.len() > 8 && b[..8].eq_ignore_ascii_case(b"https://"))
}

fn is_playlist_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    ext.eq_ignore_ascii_case("m3u")
        || ext.eq_ignore_ascii_case("m3u8")
        || ext.eq_ignore_ascii_case("pls")
}

fn is_playlist_content_type(content_type: &str) -> bool {
    let media_type = content_type.split(';').next().unwrap_or(content_type).trim();
    media_type.eq_ignore_ascii_case("audio/x-mpegurl")
        || media_type.eq_ignore_ascii_case("application/vnd.apple.mpegurl")
        || media_type.eq_ignore_ascii_case("audio/x-scpls")
        || media_type.eq_ignore_ascii_case("audio/mpegurl")
        || media_type.eq_ignore_ascii_case("application/x-mpegurl")
}

fn normalize_mirror(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("://") {
        Some(trimmed.to_owned())
    } else {
        Some(format!("https://{trimmed}"))
    }
}

fn clean_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn read_capped(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        out.extend_from_slice(&chunk[..take]);
        if out.len() >= max_bytes {
            break;
        }
    }
    Ok(out)
}

async fn read_capped_exact(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            bail!("response body exceeds {max_bytes} byte limit");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn load_starred_file(path: &Path) -> Vec<StationMeta> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => return Vec::new(),
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("radio-starred.json");
    let tmp = path.with_file_name(format!("{file_name}.{}-{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).with_context(|| format!("couldn't write {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("couldn't update {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn capabilities_and_descriptor_match_radio_profile() {
        let caps = capabilities();
        assert!(caps.radio);
        assert!(caps.search);
        assert!(caps.starred);
        assert!(!caps.browse_home);
        assert!(!caps.browse_artists);
        assert!(!caps.browse_albums);
        assert!(!caps.playlists);
        assert!(!caps.similar_mix);
        assert!(!caps.scrobble);

        let desc = descriptor();
        assert_eq!(desc.id, "radio");
        assert_eq!(desc.name, "Radio Browser");
        assert_eq!(desc.auth, AuthKind::None);
        assert_eq!(desc.capabilities, caps);
    }

    #[test]
    fn parses_pls_and_m3u_playlists() {
        let pls = "\
[playlist]
NumberOfEntries=2
Title1=SomaFM Groove Salad
File1=https://ice1.somafm.com/groovesalad-128-mp3
Length1=-1
file2=http://ice2.somafm.com/groovesalad-128-mp3
";
        assert_eq!(
            parse_stream_playlist(pls).as_deref(),
            Some("https://ice1.somafm.com/groovesalad-128-mp3")
        );

        let pls_case_and_spaces = "\u{feff}[playlist]\r\n  FILE1 = http://stream.example.org/live.aac  \r\n";
        assert_eq!(
            parse_stream_playlist(pls_case_and_spaces).as_deref(),
            Some("http://stream.example.org/live.aac")
        );

        let m3u = "\
#EXTM3U
#EXTINF:-1,Groove Salad
https://ice1.somafm.com/groovesalad-128-mp3?token=abc
https://ice2.somafm.com/groovesalad-128-mp3
";
        assert_eq!(
            parse_stream_playlist(m3u).as_deref(),
            Some("https://ice1.somafm.com/groovesalad-128-mp3?token=abc")
        );

        // Comment-only, empty, or non-HTTP entries yield None.
        assert_eq!(parse_stream_playlist(""), None);
        assert_eq!(parse_stream_playlist("#EXTM3U\n#EXTINF:-1,Empty\n"), None);
        assert_eq!(
            parse_stream_playlist("[playlist]\nTitle1=http://ignored.example\nFile1=relative.mp3\n"),
            None
        );
    }

    #[test]
    fn parses_radio_browser_json_into_station_and_song() {
        let json = r#"[
            {
                "stationuuid": "96062a7b-0601-11e8-ae97-52543be04c81",
                "name": "SomaFM Groove Salad",
                "url": "https://somafm.com/groovesalad.pls",
                "url_resolved": "https://ice1.somafm.com/groovesalad-128-mp3",
                "homepage": "https://somafm.com/groovesalad/",
                "favicon": "https://somafm.com/img3/groovesalad-400.jpg",
                "tags": "ambient,chillout,downtempo",
                "country": "United States",
                "codec": "MP3",
                "bitrate": 128
            },
            {
                "stationuuid": "minimal-1",
                "name": "Minimal FM",
                "url": "http://minimal.example/stream",
                "url_resolved": "",
                "favicon": "not-a-url",
                "tags": "",
                "country": null,
                "codec": "",
                "bitrate": 0
            }
        ]"#;

        let parsed: Vec<ApiStation> = serde_json::from_str(json).unwrap();
        let metas: Vec<StationMeta> = parsed.into_iter().filter_map(ApiStation::into_meta).collect();
        assert_eq!(metas.len(), 2);

        let st0 = metas[0].to_station();
        assert_eq!(st0.id, "96062a7b-0601-11e8-ae97-52543be04c81");
        assert_eq!(st0.name, "SomaFM Groove Salad");
        assert_eq!(st0.stream_url, "https://ice1.somafm.com/groovesalad-128-mp3");

        let song0 = metas[0].to_song(true);
        assert_eq!(song0.id, "url:https://ice1.somafm.com/groovesalad-128-mp3");
        assert_eq!(song0.title, "SomaFM Groove Salad");
        assert_eq!(song0.artist, "United States · ambient");
        assert_eq!(song0.album, "Live Radio");
        assert_eq!(song0.duration, 0);
        assert_eq!(song0.suffix.as_deref(), Some("mp3"));
        assert_eq!(song0.bit_rate, Some(128));
        assert_eq!(
            song0.cover_art.as_deref(),
            Some("https://somafm.com/img3/groovesalad-400.jpg")
        );
        assert!(song0.starred);

        let song1 = metas[1].to_song(false);
        assert_eq!(song1.id, "url:http://minimal.example/stream");
        assert_eq!(song1.artist, "Internet Radio");
        assert_eq!(song1.suffix, None);
        assert_eq!(song1.bit_rate, None);
        assert_eq!(song1.cover_art, None);
        assert!(!song1.starred);
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = stream.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 16 * 1024 {
                break;
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn mock_server_end_to_end_stations_search_pls_icy_and_starred_persistence() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let saw_icy_header = Arc::new(AtomicBool::new(false));
        let saw_user_agent = Arc::new(AtomicBool::new(false));
        let saw_icy_clone = Arc::clone(&saw_icy_header);
        let saw_ua_clone = Arc::clone(&saw_user_agent);
        let server_base = base_url.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let saw_icy = Arc::clone(&saw_icy_clone);
                let saw_ua = Arc::clone(&saw_ua_clone);
                let base = server_base.clone();
                tokio::spawn(async move {
                    let req = read_http_request(&mut socket).await;
                    let first_line = req.lines().next().unwrap_or_default();
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let lower_req = req.to_ascii_lowercase();
                    if lower_req.contains("user-agent: velplay/0.1") {
                        saw_ua.store(true, Ordering::SeqCst);
                    }

                    let (status, content_type, body): (&str, &str, Vec<u8>) =
                        if target.starts_with("/json/stations/topvote/100") {
                            assert!(target.contains("hidebroken=true"), "missing hidebroken: {target}");
                            let json = format!(
                                r#"[
                                    {{
                                        "stationuuid": "uuid-jazz",
                                        "name": "Jazz 24",
                                        "url": "{base}/stream.pls",
                                        "url_resolved": "{base}/stream.pls",
                                        "homepage": "https://jazz24.example",
                                        "favicon": "{base}/icon.png",
                                        "tags": "jazz,bebop",
                                        "country": "United States",
                                        "codec": "AAC",
                                        "bitrate": 192
                                    }},
                                    {{
                                        "stationuuid": "uuid-dup",
                                        "name": "Duplicate Custom",
                                        "url_resolved": "{base}/custom-live",
                                        "codec": "MP3",
                                        "bitrate": 128
                                    }}
                                ]"#
                            );
                            ("200 OK", "application/json", json.into_bytes())
                        } else if target.starts_with("/json/stations/search") {
                            assert!(target.contains("name=jazz"), "unexpected search query: {target}");
                            assert!(target.contains("limit=10"), "unexpected limit: {target}");
                            assert!(target.contains("offset=0"), "unexpected offset: {target}");
                            assert!(target.contains("hidebroken=true"), "missing hidebroken: {target}");
                            assert!(target.contains("order=clickcount"), "missing order: {target}");
                            assert!(target.contains("reverse=true"), "missing reverse: {target}");
                            let json = format!(
                                r#"[
                                    {{
                                        "stationuuid": "uuid-jazz",
                                        "name": "Jazz 24",
                                        "url_resolved": "{base}/stream.pls",
                                        "favicon": "{base}/icon.png",
                                        "tags": "jazz,bebop",
                                        "country": "United States",
                                        "codec": "AAC",
                                        "bitrate": 192
                                    }}
                                ]"#
                            );
                            ("200 OK", "application/json", json.into_bytes())
                        } else if target == "/stream.pls" {
                            let pls = format!(
                                "[playlist]\nNumberOfEntries=1\nFile1={base}/live-audio\nTitle1=Jazz 24\n"
                            );
                            ("200 OK", "audio/x-scpls", pls.into_bytes())
                        } else if target == "/ct-playlist" {
                            let m3u = format!("#EXTM3U\n{base}/live-audio\n");
                            ("200 OK", "audio/x-mpegurl", m3u.into_bytes())
                        } else if target == "/live-audio" {
                            if lower_req.contains("icy-metadata: 1") {
                                saw_icy.store(true, Ordering::SeqCst);
                            }
                            ("200 OK", "audio/mpeg", b"FAKE-MP3-STREAM".to_vec())
                        } else if target == "/icon.png" {
                            (
                                "200 OK",
                                "image/png",
                                b"\x89PNG\r\n\x1a\nmock-favicon".to_vec(),
                            )
                        } else {
                            ("404 Not Found", "text/plain", b"not found".to_vec())
                        };

                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let state_dir = tempfile::tempdir().unwrap();
        let custom = vec![CustomStation {
            name: "My Custom Station".to_owned(),
            url: format!("{base_url}/custom-live"),
            homepage: Some("https://custom.example".to_owned()),
        }];

        let client =
            RadioBrowserClient::new(Some(&base_url), custom.clone(), Some(state_dir.path().to_path_buf()))
                .unwrap();
        assert_eq!(client.id(), "radio");
        assert_eq!(client.display_name(), "Radio Browser");
        assert_eq!(client.cache_key(), "radio-browser");

        // 1. stations() merges custom + topvote and dedupes by stream_url.
        let stations = client.stations().await.unwrap();
        assert_eq!(stations.len(), 2);
        assert_eq!(stations[0].name, "My Custom Station");
        assert_eq!(stations[0].stream_url, format!("{base_url}/custom-live"));
        assert_eq!(stations[1].id, "uuid-jazz");
        assert_eq!(stations[1].name, "Jazz 24");
        assert!(saw_user_agent.load(Ordering::SeqCst));

        // 2. search_page() returns playable Song entries with self-contained `url:` ids.
        let found = client.search_page("jazz", 0, 0, 0, 0, 0, 10).await.unwrap();
        assert!(found.artists.is_empty());
        assert!(found.albums.is_empty());
        assert_eq!(found.songs.len(), 1);
        let jazz_song = &found.songs[0];
        assert_eq!(jazz_song.id, format!("url:{base_url}/stream.pls"));
        assert_eq!(jazz_song.title, "Jazz 24");
        assert_eq!(jazz_song.artist, "United States · jazz");
        assert_eq!(jazz_song.album, "Live Radio");
        assert_eq!(jazz_song.duration, 0);
        assert_eq!(jazz_song.suffix.as_deref(), Some("aac"));
        assert_eq!(jazz_song.bit_rate, Some(192));
        assert_eq!(jazz_song.cover_art.as_deref(), Some(format!("{base_url}/icon.png").as_str()));
        assert!(!jazz_song.starred);

        // 3. open_station() resolves `.pls` -> `/live-audio` and sends `Icy-MetaData: 1`.
        let source = client.open_station(&stations[1]).await.unwrap();
        match source {
            AudioSource::Http {
                response,
                suffix,
                mime,
                live,
            } => {
                assert!(live);
                assert_eq!(suffix, None);
                assert_eq!(mime.as_deref(), Some("audio/mpeg"));
                let body = response.bytes().await.unwrap();
                assert_eq!(body.as_ref(), b"FAKE-MP3-STREAM");
            }
            _ => panic!("expected AudioSource::Http"),
        }
        assert!(saw_icy_header.load(Ordering::SeqCst));

        // 4. Content-Type based playlist resolution without `.m3u` extension also works.
        saw_icy_header.store(false, Ordering::SeqCst);
        let ct_song = Song {
            id: format!("url:{base_url}/ct-playlist"),
            ..jazz_song.clone()
        };
        let source = client.open_song(&ct_song).await.unwrap();
        match source {
            AudioSource::Http { response, live, .. } => {
                assert!(live);
                assert_eq!(response.bytes().await.unwrap().as_ref(), b"FAKE-MP3-STREAM");
            }
            _ => panic!("expected AudioSource::Http"),
        }
        assert!(saw_icy_header.load(Ordering::SeqCst));

        // 5. cover_art() fetches HTTP(S) favicon bytes.
        let art = client
            .cover_art(&format!("{base_url}/icon.png"), 300)
            .await
            .unwrap();
        assert!(art.starts_with(b"\x89PNG"));
        assert!(client.cover_art("not-a-url", 300).await.is_err());

        // 6. set_starred() persists to `radio-starred.json` and survives reopening the client.
        client.set_starred(StarKind::Song, &jazz_song.id, true).await.unwrap();
        let starred = client.starred().await.unwrap();
        assert_eq!(starred.songs.len(), 1);
        assert_eq!(starred.songs[0].title, "Jazz 24");
        assert!(starred.songs[0].starred);

        // Search now reflects starred state.
        let found_after_star = client.search_page("jazz", 0, 0, 0, 0, 0, 10).await.unwrap();
        assert!(found_after_star.songs[0].starred);

        // Reopen a fresh client pointing at the same `state_dir`.
        let reopened =
            RadioBrowserClient::new(Some(&base_url), custom, Some(state_dir.path().to_path_buf()))
                .unwrap();
        let persisted = reopened.starred().await.unwrap();
        assert_eq!(persisted.songs.len(), 1);
        assert_eq!(persisted.songs[0].id, format!("url:{base_url}/stream.pls"));
        assert_eq!(persisted.songs[0].title, "Jazz 24");
        assert_eq!(persisted.songs[0].artist, "United States · jazz");
        assert!(persisted.songs[0].starred);

        // Unstarring persists removal across reopen.
        reopened
            .set_starred(StarKind::Song, &jazz_song.id, false)
            .await
            .unwrap();
        assert!(reopened.starred().await.unwrap().songs.is_empty());

        let reopened2 =
            RadioBrowserClient::new(Some(&base_url), Vec::new(), Some(state_dir.path().to_path_buf()))
                .unwrap();
        assert!(reopened2.starred().await.unwrap().songs.is_empty());

        // Starring by station UUID (as returned by `stations()`) also resolves cached metadata.
        reopened2.stations().await.unwrap();
        reopened2
            .set_starred(StarKind::Song, "uuid-jazz", true)
            .await
            .unwrap();
        let starred_by_uuid = reopened2.starred().await.unwrap();
        assert_eq!(starred_by_uuid.songs.len(), 1);
        assert_eq!(starred_by_uuid.songs[0].title, "Jazz 24");

        server.abort();
    }

    #[tokio::test]
    async fn mirror_fallback_retries_next_mirror_on_5xx() {
        let bad_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_addr = bad_listener.local_addr().unwrap();
        let good_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good_addr = good_listener.local_addr().unwrap();

        let bad_server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = bad_listener.accept().await {
                let _ = read_http_request(&mut socket).await;
                let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let good_server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = good_listener.accept().await {
                let _ = read_http_request(&mut socket).await;
                let body = r#"[{"stationuuid":"ok-1","name":"Fallback FM","url_resolved":"http://fallback.example/live"}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let client = RadioBrowserClient(Arc::new(RadioInner {
            http: reqwest::Client::builder().user_agent(USER_AGENT).build().unwrap(),
            mirrors: vec![format!("http://{bad_addr}"), format!("http://{good_addr}")],
            custom_stations: Vec::new(),
            starred_path: None,
            state: Mutex::new(RadioState::default()),
            write_lock: Mutex::new(()),
        }));

        let stations = client.stations().await.unwrap();
        assert_eq!(stations.len(), 1);
        assert_eq!(stations[0].id, "ok-1");
        assert_eq!(stations[0].name, "Fallback FM");

        bad_server.abort();
        good_server.abort();
    }
}
