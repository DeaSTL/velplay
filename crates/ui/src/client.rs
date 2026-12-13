//! Non-blocking Unix socket IPC client for `velplayd`.
//!
//! Maintains two persistent non-blocking Unix domain sockets:
//! - `watch_fd`: sends `{"cmd":"watch"}\n` on connect and streams `Response::Status` pushes.
//! - `rpc_fd`: sends newline-delimited JSON commands / `ui-*` queries and reads replies.
//!
//! Wire structures mirror `crates/core/src/control.rs`, `subsonic.rs`, and `queue.rs`
//! byte-for-byte without depending on `velplay-core` or `tokio`.

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_READ_BUF_BYTES: usize = 16 * 1024 * 1024;
const SPAWN_WAIT_TOTAL: Duration = Duration::from_millis(400);
const SPAWN_POLL_STEP: Duration = Duration::from_millis(25);

/// Resolves the `velplayd` Unix socket path matching `velplay_core::control::socket_path()`.
pub fn socket_path() -> PathBuf {
    match dirs::runtime_dir() {
        Some(dir) => dir.join("velplay.sock"),
        None => {
            let user = std::env::var("USER").unwrap_or_else(|_| "user".to_owned());
            std::env::temp_dir().join(format!("velplay-{user}.sock"))
        }
    }
}

fn deserialize_starred<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = bool;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a boolean, null, or timestamp string")
        }
        fn visit_bool<E>(self, v: bool) -> Result<bool, E> {
            Ok(v)
        }
        fn visit_str<E>(self, _v: &str) -> Result<bool, E> {
            Ok(true)
        }
        fn visit_none<E>(self) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_unit<E>(self) -> Result<bool, E> {
            Ok(false)
        }
    }
    deserializer.deserialize_any(Visitor)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlayState {
    Playing,
    Paused,
    #[default]
    Stopped,
    Loading,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    #[default]
    #[serde(alias = "Off")]
    Off,
    #[serde(alias = "All")]
    All,
    #[serde(alias = "One")]
    One,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemSource {
    #[serde(default)]
    pub profile_id: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artist {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub album_count: u32,
    #[serde(default, deserialize_with = "deserialize_starred")]
    pub starred: bool,
    #[serde(default)]
    pub cover_art: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Album {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub artist_id: Option<String>,
    #[serde(default)]
    pub year: Option<u32>,
    #[serde(default)]
    pub song_count: u32,
    #[serde(default)]
    pub duration: u64,
    #[serde(default, deserialize_with = "deserialize_starred")]
    pub starred: bool,
    #[serde(default)]
    pub cover_art: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Song {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub track: Option<u32>,
    #[serde(default)]
    pub disc_number: Option<u32>,
    #[serde(default)]
    pub duration: u64,
    #[serde(default)]
    pub suffix: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub bit_rate: Option<u32>,
    #[serde(default)]
    pub sampling_rate: Option<u32>,
    #[serde(default)]
    pub bit_depth: Option<u8>,
    #[serde(default)]
    pub album_id: Option<String>,
    #[serde(default)]
    pub artist_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_starred")]
    pub starred: bool,
    #[serde(default)]
    pub cover_art: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub song_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Station {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub stream_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Found {
    #[serde(default, alias = "artist")]
    pub artists: Vec<Artist>,
    #[serde(default, alias = "album")]
    pub albums: Vec<Album>,
    #[serde(default, alias = "song")]
    pub songs: Vec<Song>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Home {
    #[serde(default)]
    pub newest: Vec<Album>,
    #[serde(default)]
    pub recent: Vec<Album>,
    #[serde(default)]
    pub frequent: Vec<Album>,
    #[serde(default)]
    pub random: Vec<Album>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Queue {
    #[serde(default)]
    pub songs: Vec<Song>,
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub repeat: Repeat,
    #[serde(default)]
    pub mix: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Radio {
    #[serde(default)]
    pub station: String,
    #[serde(default)]
    pub title: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendCapabilities {
    #[serde(default = "default_true")]
    pub browse_home: bool,
    #[serde(default = "default_true")]
    pub browse_artists: bool,
    #[serde(default = "default_true")]
    pub browse_albums: bool,
    #[serde(default = "default_true")]
    pub playlists: bool,
    #[serde(default = "default_true")]
    pub starred: bool,
    #[serde(default = "default_true")]
    pub radio: bool,
    #[serde(default = "default_true")]
    pub search: bool,
    #[serde(default = "default_true")]
    pub similar_mix: bool,
    #[serde(default = "default_true")]
    pub scrobble: bool,
    #[serde(default)]
    pub warm_prefetch: bool,
}

impl Default for BackendCapabilities {
    fn default() -> Self {
        Self::all()
    }
}

impl BackendCapabilities {
    pub const fn all() -> Self {
        Self {
            browse_home: true,
            browse_artists: true,
            browse_albums: true,
            playlists: true,
            starred: true,
            radio: true,
            search: true,
            similar_mix: true,
            scrobble: true,
            warm_prefetch: false,
        }
    }

    pub const fn none() -> Self {
        Self {
            browse_home: false,
            browse_artists: false,
            browse_albums: false,
            playlists: false,
            starred: false,
            radio: false,
            search: false,
            similar_mix: false,
            scrobble: false,
            warm_prefetch: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthKind {
    #[default]
    Credentials,
    #[serde(rename = "oauth-pkce")]
    OAuthPkce,
    DeviceCode,
    LocalPath,
    Token,
    None,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub auth: AuthKind,
    #[serde(default)]
    pub capabilities: BackendCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub id: String,
    pub provider: String,
    pub label: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserOption {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmniProfileInfo {
    pub id: String,
    pub provider: String,
    pub label: String,
    #[serde(default)]
    pub capabilities: BackendCapabilities,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub state: PlayState,
    #[serde(default)]
    pub song: Option<Song>,
    #[serde(default)]
    pub radio: Option<Radio>,
    #[serde(default)]
    pub position: f64,
    #[serde(default)]
    pub duration: u64,
    #[serde(default)]
    pub volume: u8,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub repeat: Repeat,
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub length: usize,
    #[serde(default)]
    pub mix: Option<String>,
    #[serde(default)]
    pub mix_loading: bool,
    #[serde(default)]
    pub cover: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub authenticated: bool,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub capabilities: BackendCapabilities,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omni_profiles: Vec<OmniProfileInfo>,
    #[serde(default)]
    pub error: Option<String>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            state: PlayState::default(),
            song: None,
            radio: None,
            position: 0.0,
            duration: 0,
            volume: 0,
            muted: false,
            repeat: Repeat::default(),
            index: None,
            length: 0,
            mix: None,
            mix_loading: false,
            cover: None,
            authenticated: true,
            provider: None,
            profile_id: None,
            capabilities: BackendCapabilities::default(),
            omni_profiles: Vec::new(),
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Response {
    Ok {
        #[serde(default)]
        message: Option<String>,
    },
    Error {
        #[serde(default)]
        message: String,
    },
    Status(Box<Status>),
    Queue(Queue),
    Found(Found),
    Playlists {
        #[serde(default)]
        playlists: Vec<Playlist>,
    },
    Stations {
        #[serde(default)]
        stations: Vec<Station>,
    },
    UiQueue {
        #[serde(default)]
        songs: Vec<Song>,
        #[serde(default)]
        index: Option<usize>,
        #[serde(default)]
        repeat: Repeat,
        #[serde(default)]
        mix: Option<String>,
        #[serde(default)]
        position: f64,
        #[serde(default)]
        state: PlayState,
        #[serde(default)]
        volume: u8,
        #[serde(default)]
        muted: bool,
    },
    UiHome(Home),
    UiArtists {
        #[serde(default)]
        artists: Vec<Artist>,
    },
    UiAlbums {
        #[serde(default)]
        albums: Vec<Album>,
        #[serde(default)]
        more: bool,
    },
    UiAlbum {
        album: Album,
        #[serde(default)]
        songs: Vec<Song>,
    },
    UiArtist {
        artist: Artist,
        #[serde(default)]
        albums: Vec<Album>,
        #[serde(default)]
        about: Option<String>,
        #[serde(default)]
        top_songs: Vec<Song>,
    },
    UiPlaylists {
        #[serde(default)]
        playlists: Vec<Playlist>,
    },
    UiSongs {
        #[serde(default)]
        songs: Vec<Song>,
    },
    UiFound(Found),
    UiStations {
        #[serde(default)]
        stations: Vec<Station>,
    },
    UiCover {
        id: String,
        #[serde(default)]
        path: Option<PathBuf>,
    },
    UiMeter {
        #[serde(default)]
        left: u8,
        #[serde(default)]
        right: u8,
        #[serde(default)]
        bands: [u8; 8],
    },
    UiProviders {
        #[serde(default)]
        providers: Vec<ProviderDescriptor>,
        #[serde(default)]
        active: Option<String>,
        #[serde(default)]
        profiles: Vec<ProfileSummary>,
        #[serde(default)]
        active_profile: Option<String>,
        #[serde(default)]
        browsers: Vec<BrowserOption>,
        #[serde(default)]
        omni_mode: bool,
        #[serde(default)]
        omni_excluded: Vec<String>,
    },
}

pub struct DaemonClient {
    sock_path: PathBuf,
    watch_stream: Option<UnixStream>,
    watch_buf: Vec<u8>,
    rpc_stream: Option<UnixStream>,
    rpc_read_buf: Vec<u8>,
    rpc_write_buf: VecDeque<Vec<u8>>,
}

impl DaemonClient {
    /// Connects to `velplayd` at the default socket path. If the daemon is not
    /// running (`NotFound` / `ConnectionRefused`), spawns `velplayd` detached and
    /// polls briefly (~400ms) for socket readiness. Never panics if unavailable.
    pub fn connect_or_spawn() -> Self {
        let sock_path = socket_path();
        let mut client = Self {
            sock_path,
            watch_stream: None,
            watch_buf: Vec::with_capacity(4096),
            rpc_stream: None,
            rpc_read_buf: Vec::with_capacity(16384),
            rpc_write_buf: VecDeque::new(),
        };

        match client.try_connect_pair() {
            Ok(()) => return client,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                spawn_daemon();
                let deadline = Instant::now() + SPAWN_WAIT_TOTAL;
                while Instant::now() < deadline {
                    std::thread::sleep(SPAWN_POLL_STEP);
                    if client.try_connect_pair().is_ok() {
                        break;
                    }
                }
            }
            Err(_) => {}
        }

        client
    }

    #[cfg(test)]
    fn from_streams(watch_stream: UnixStream, rpc_stream: UnixStream) -> Self {
        let _ = watch_stream.set_nonblocking(true);
        let _ = rpc_stream.set_nonblocking(true);
        Self {
            sock_path: PathBuf::new(),
            watch_stream: Some(watch_stream),
            watch_buf: Vec::with_capacity(4096),
            rpc_stream: Some(rpc_stream),
            rpc_read_buf: Vec::with_capacity(4096),
            rpc_write_buf: VecDeque::new(),
        }
    }

    pub fn watch_fd(&self) -> Option<RawFd> {
        self.watch_stream.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn rpc_fd(&self) -> Option<RawFd> {
        self.rpc_stream.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn rpc_wants_write(&self) -> bool {
        self.rpc_stream.is_some() && !self.rpc_write_buf.is_empty()
    }

    pub fn is_connected(&self) -> bool {
        self.watch_stream.is_some() && self.rpc_stream.is_some()
    }

    /// Attempts a single non-blocking reconnect of any missing stream(s).
    /// Returns `true` when both `watch` and `rpc` streams are connected.
    pub fn try_reconnect(&mut self) -> bool {
        if self.watch_stream.is_none()
            && let Ok(stream) = connect_watch(&self.sock_path)
        {
            self.watch_stream = Some(stream);
            self.watch_buf.clear();
        }
        if self.rpc_stream.is_none()
            && let Ok(stream) = connect_rpc(&self.sock_path)
        {
            self.rpc_stream = Some(stream);
            self.rpc_read_buf.clear();
        }
        self.is_connected()
    }

    fn try_connect_pair(&mut self) -> io::Result<()> {
        let watch = connect_watch(&self.sock_path)?;
        let rpc = connect_rpc(&self.sock_path)?;
        self.watch_stream = Some(watch);
        self.watch_buf.clear();
        self.rpc_stream = Some(rpc);
        self.rpc_read_buf.clear();
        Ok(())
    }

    /// Queues a JSON request line on the RPC connection and attempts an
    /// immediate non-blocking write flush.
    pub fn send_json(&mut self, payload: serde_json::Value) {
        if self.rpc_stream.is_none() {
            return;
        }
        let Ok(mut bytes) = serde_json::to_vec(&payload) else {
            return;
        };
        bytes.push(b'\n');
        self.rpc_write_buf.push_back(bytes);
        self.flush_rpc_writes();
    }

    // ── Playback & queue commands ────────────────────────────────────────

    pub fn cmd_toggle(&mut self) {
        self.send_json(json!({ "cmd": "toggle" }));
    }

    pub fn cmd_play(&mut self) {
        self.send_json(json!({ "cmd": "play" }));
    }

    pub fn cmd_pause(&mut self) {
        self.send_json(json!({ "cmd": "pause" }));
    }

    pub fn cmd_stop(&mut self) {
        self.send_json(json!({ "cmd": "stop" }));
    }

    pub fn cmd_next(&mut self) {
        self.send_json(json!({ "cmd": "next" }));
    }

    pub fn cmd_prev(&mut self) {
        self.send_json(json!({ "cmd": "prev" }));
    }

    pub fn cmd_seek(&mut self, sec: f64) {
        self.send_json(json!({ "cmd": "seek", "secs": sec.max(0.0) }));
    }

    /// Sets volume from a normalized UI fraction `0.0..=1.0` (sent as `percent: 0..=100`).
    pub fn cmd_volume(&mut self, vol: f32) {
        let percent = (vol.clamp(0.0, 1.0) * 100.0).round() as i32;
        self.cmd_volume_percent(percent, false);
    }

    /// Sets absolute (`relative = false`, `0..=100`) or relative volume percent.
    pub fn cmd_volume_percent(&mut self, percent: i32, relative: bool) {
        self.send_json(json!({ "cmd": "volume", "percent": percent, "relative": relative }));
    }

    pub fn cmd_mute(&mut self) {
        self.send_json(json!({ "cmd": "mute" }));
    }

    pub fn cmd_repeat(&mut self) {
        self.send_json(json!({ "cmd": "repeat" }));
    }

    pub fn cmd_shuffle(&mut self) {
        self.send_json(json!({ "cmd": "shuffle" }));
    }

    pub fn cmd_jump(&mut self, index: usize) {
        self.send_json(json!({ "cmd": "jump", "index": index }));
    }

    pub fn cmd_remove(&mut self, index: usize) {
        self.send_json(json!({ "cmd": "remove", "index": index }));
    }

    pub fn cmd_clear(&mut self) {
        self.send_json(json!({ "cmd": "clear" }));
    }

    // ── Headless UI queries & actions (`UiRequest`) ──────────────────────

    pub fn ui_queue(&mut self) {
        self.send_json(json!({ "cmd": "ui-queue" }));
    }

    pub fn ui_home(&mut self, source: Option<&str>) {
        let mut payload = json!({ "cmd": "ui-home" });
        if let (Some(obj), Some(src)) = (payload.as_object_mut(), source) {
            obj.insert("source".to_owned(), json!(src));
        }
        self.send_json(payload);
    }

    pub fn ui_artists(&mut self) {
        self.send_json(json!({ "cmd": "ui-artists" }));
    }

    /// Queries an album list (`"newest"`, `"recent"`, `"frequent"`, `"random"`, `"alphabetical"`).
    pub fn ui_albums(&mut self, list: &str, offset: usize, count: usize, source: Option<&str>) {
        let mut payload = json!({
            "cmd": "ui-albums",
            "list": list,
            "offset": offset,
            "count": count,
        });
        if let (Some(obj), Some(src)) = (payload.as_object_mut(), source) {
            obj.insert("source".to_owned(), json!(src));
        }
        self.send_json(payload);
    }

    pub fn ui_album(&mut self, id: &str) {
        self.send_json(json!({ "cmd": "ui-album", "id": id }));
    }

    pub fn ui_artist(&mut self, id: &str) {
        self.send_json(json!({ "cmd": "ui-artist", "id": id }));
    }

    pub fn ui_playlists(&mut self) {
        self.send_json(json!({ "cmd": "ui-playlists" }));
    }

    pub fn ui_playlist(&mut self, id: &str) {
        self.send_json(json!({ "cmd": "ui-playlist", "id": id }));
    }

    pub fn ui_starred(&mut self) {
        self.send_json(json!({ "cmd": "ui-starred" }));
    }

    pub fn ui_stations(&mut self) {
        self.send_json(json!({ "cmd": "ui-stations" }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ui_search(
        &mut self,
        query: &str,
        artist_offset: usize,
        album_offset: usize,
        song_offset: usize,
        artist_count: usize,
        album_count: usize,
        song_count: usize,
        source: Option<&str>,
    ) {
        let mut payload = json!({
            "cmd": "ui-search",
            "query": query,
            "artist_offset": artist_offset,
            "album_offset": album_offset,
            "song_offset": song_offset,
            "artist_count": artist_count,
            "album_count": album_count,
            "song_count": song_count,
        });
        if let (Some(obj), Some(src)) = (payload.as_object_mut(), source) {
            obj.insert("source".to_owned(), json!(src));
        }
        self.send_json(payload);
    }

    pub fn ui_cover(&mut self, id: &str) {
        self.send_json(json!({ "cmd": "ui-cover", "id": id }));
    }

    pub fn ui_meter(&mut self) {
        self.send_json(json!({ "cmd": "ui-meter" }));
    }

    pub fn ui_play_album(&mut self, id: &str, start: usize, shuffle: bool) {
        self.send_json(json!({
            "cmd": "ui-play-album",
            "id": id,
            "start": start,
            "shuffle": shuffle,
        }));
    }

    pub fn ui_play_playlist(&mut self, id: &str, start: usize, shuffle: bool) {
        self.send_json(json!({
            "cmd": "ui-play-playlist",
            "id": id,
            "start": start,
            "shuffle": shuffle,
        }));
    }

    pub fn ui_play_starred(&mut self, start: usize, shuffle: bool) {
        self.send_json(json!({
            "cmd": "ui-play-starred",
            "start": start,
            "shuffle": shuffle,
        }));
    }

    pub fn ui_play_station(&mut self, id: &str) {
        self.send_json(json!({ "cmd": "ui-play-station", "id": id }));
    }

    pub fn ui_play_song_list(&mut self, songs: &[Song], start: usize) {
        self.send_json(json!({
            "cmd": "ui-play-song-list",
            "songs": songs,
            "start": start,
        }));
    }

    /// Stars or unstars an item (`kind`: `"song"`, `"album"`, or `"artist"`).
    pub fn ui_star(&mut self, kind: &str, id: &str, on: bool) {
        self.send_json(json!({
            "cmd": "ui-star",
            "kind": kind,
            "id": id,
            "on": on,
        }));
    }

    pub fn ui_enqueue_songs(&mut self, songs: &[Song], next: bool) {
        self.send_json(json!({
            "cmd": "ui-enqueue-songs",
            "songs": songs,
            "next": next,
        }));
    }

    pub fn ui_enqueue_album(&mut self, id: &str, next: bool) {
        self.send_json(json!({
            "cmd": "ui-enqueue-album",
            "id": id,
            "next": next,
        }));
    }

    pub fn ui_enqueue_playlist(&mut self, id: &str, next: bool) {
        self.send_json(json!({
            "cmd": "ui-enqueue-playlist",
            "id": id,
            "next": next,
        }));
    }

    pub fn ui_toggle_mix(&mut self) {
        self.send_json(json!({ "cmd": "ui-toggle-mix" }));
    }

    pub fn ui_warm_songs(&mut self, songs: &[Song]) {
        if songs.is_empty() {
            return;
        }
        self.send_json(json!({
            "cmd": "ui-warm-songs",
            "songs": songs,
        }));
    }

    pub fn ui_providers(&mut self) {
        self.send_json(json!({ "cmd": "ui-providers" }));
    }

    pub fn ui_switch_profile(&mut self, id: &str) {
        self.send_json(json!({ "cmd": "ui-switch-profile", "id": id }));
    }

    pub fn ui_forget_profile(&mut self, id: &str) {
        self.send_json(json!({ "cmd": "ui-forget-profile", "id": id }));
    }

    pub fn ui_set_omni_profile(&mut self, id: &str, enabled: bool) {
        self.send_json(json!({
            "cmd": "ui-set-omni-profile",
            "id": id,
            "enabled": enabled,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ui_login(
        &mut self,
        provider: Option<&str>,
        url: &str,
        paths: &[String],
        username: &str,
        password: &str,
        browser: Option<&str>,
        remember: bool,
    ) {
        let mut payload = json!({
            "cmd": "ui-login",
            "url": url,
            "username": username,
            "password": password,
            "remember": remember,
        });
        if let Some(obj) = payload.as_object_mut() {
            if let Some(p) = provider {
                obj.insert("provider".to_owned(), json!(p));
            }
            if !paths.is_empty() {
                obj.insert("paths".to_owned(), json!(paths));
            }
            if let Some(b) = browser {
                obj.insert("browser".to_owned(), json!(b));
            }
        }
        self.send_json(payload);
    }

    // ── Non-blocking I/O polling ─────────────────────────────────────────

    /// Reads all currently available newline-delimited responses from `watch_fd`.
    pub fn poll_watch(&mut self) -> Vec<Response> {
        let Some(stream) = self.watch_stream.as_mut() else {
            return Vec::new();
        };
        let (responses, alive) = read_responses(stream, &mut self.watch_buf);
        if !alive {
            self.watch_stream = None;
            self.watch_buf.clear();
        }
        responses
    }

    /// Flushes pending outbound RPC writes and reads all available replies.
    pub fn flush_and_poll_rpc(&mut self) -> Vec<Response> {
        self.flush_rpc_writes();
        let Some(stream) = self.rpc_stream.as_mut() else {
            return Vec::new();
        };
        let (responses, alive) = read_responses(stream, &mut self.rpc_read_buf);
        if !alive {
            self.disconnect_rpc();
        }
        responses
    }

    fn flush_rpc_writes(&mut self) {
        let Some(stream) = self.rpc_stream.as_mut() else {
            return;
        };
        let mut disconnect = false;
        while let Some(front) = self.rpc_write_buf.front_mut() {
            match stream.write(front) {
                Ok(0) => {
                    disconnect = true;
                    break;
                }
                Ok(n) if n >= front.len() => {
                    self.rpc_write_buf.pop_front();
                }
                Ok(n) => {
                    front.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    disconnect = true;
                    break;
                }
            }
        }
        if disconnect {
            self.disconnect_rpc();
        }
    }

    fn disconnect_rpc(&mut self) {
        self.rpc_stream = None;
        self.rpc_read_buf.clear();
        self.rpc_write_buf.clear();
    }
}

fn connect_watch(path: &Path) -> io::Result<UnixStream> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(Duration::from_millis(100)))?;
    stream.write_all(b"{\"cmd\":\"watch\"}\n")?;
    stream.set_write_timeout(None)?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

fn connect_rpc(path: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

fn spawn_daemon() {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|dir| dir.join("velplayd")))
        .filter(|p| p.is_file());

    let program = sibling.unwrap_or_else(|| PathBuf::from("velplayd"));
    let _ = Command::new(program)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn read_responses(stream: &mut UnixStream, buf: &mut Vec<u8>) -> (Vec<Response>, bool) {
    let mut chunk = [0u8; 8192];
    let mut alive = true;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => {
                alive = false;
                break;
            }
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_READ_BUF_BYTES {
                    alive = false;
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => {
                alive = false;
                break;
            }
        }
    }

    let mut out = Vec::new();
    let mut start = 0usize;
    while let Some(rel) = buf[start..].iter().position(|&b| b == b'\n') {
        let end = start + rel;
        let line = &buf[start..end];
        let trimmed = trim_ascii_whitespace(line);
        if !trimmed.is_empty()
            && let Ok(resp) = serde_json::from_slice::<Response>(trimmed)
        {
            out.push(resp);
        }
        start = end + 1;
    }
    if start > 0 {
        buf.drain(..start);
    }
    (out, alive)
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_all_ui_and_status_responses() {
        let status: Response = serde_json::from_str(
            r#"{"type":"status","state":"playing","song":{"id":"s1","title":"Kelly Watch the Stars","artist":"Air","album":"Moon Safari","track":3,"discNumber":1,"duration":224,"albumId":"al1","artistId":"ar1","starred":true,"coverArt":"al-1"},"radio":null,"position":42.5,"duration":224,"volume":80,"muted":false,"repeat":"all","index":2,"length":10,"mix":null,"cover":"/tmp/al-1.jpg"}"#,
        )
        .unwrap();
        match status {
            Response::Status(s) => {
                assert_eq!(s.state, PlayState::Playing);
                assert_eq!(s.volume, 80);
                assert_eq!(s.repeat, Repeat::All);
                assert_eq!(s.index, Some(2));
                assert_eq!(s.cover.as_deref(), Some(Path::new("/tmp/al-1.jpg")));
                let song = s.song.unwrap();
                assert_eq!(song.title, "Kelly Watch the Stars");
                assert_eq!(song.disc_number, Some(1));
                assert!(song.starred);
                assert_eq!(song.cover_art.as_deref(), Some("al-1"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        let home: Response = serde_json::from_str(
            r#"{"type":"ui-home","newest":[{"id":"al1","name":"Moon Safari","artist":"Air","artistId":"ar1","year":1998,"songCount":10,"duration":2600,"starred":false,"coverArt":"al-1"}],"recent":[],"frequent":[],"random":[]}"#,
        )
        .unwrap();
        match home {
            Response::UiHome(h) => {
                assert_eq!(h.newest.len(), 1);
                assert_eq!(h.newest[0].year, Some(1998));
                assert_eq!(h.newest[0].song_count, 10);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let album: Response = serde_json::from_str(
            r#"{"type":"ui-album","album":{"id":"al1","name":"Moon Safari","artist":"Air"},"songs":[{"id":"s1","title":"La femme d'argent","duration":430}]}"#,
        )
        .unwrap();
        match album {
            Response::UiAlbum { album, songs } => {
                assert_eq!(album.name, "Moon Safari");
                assert_eq!(songs.len(), 1);
                assert_eq!(songs[0].duration, 430);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let artist: Response = serde_json::from_str(
            r#"{"type":"ui-artist","artist":{"id":"ar1","name":"Air","albumCount":5},"albums":[],"about":"French duo.","top_songs":[{"id":"s1","title":"Sexy Boy"}]}"#,
        )
        .unwrap();
        match artist {
            Response::UiArtist {
                artist,
                about,
                top_songs,
                ..
            } => {
                assert_eq!(artist.album_count, 5);
                assert_eq!(about.as_deref(), Some("French duo."));
                assert_eq!(top_songs.len(), 1);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let cover: Response = serde_json::from_str(
            r#"{"type":"ui-cover","id":"al-1","path":"/cache/al-1.jpg"}"#,
        )
        .unwrap();
        match cover {
            Response::UiCover { id, path } => {
                assert_eq!(id, "al-1");
                assert_eq!(path.as_deref(), Some(Path::new("/cache/al-1.jpg")));
            }
            other => panic!("unexpected: {other:?}"),
        }

        let queue: Response = serde_json::from_str(
            r#"{"type":"ui-queue","songs":[{"id":"s1","title":"One"}],"index":0,"repeat":"one","mix":"Air","position":12.25,"state":"paused","volume":55,"muted":true}"#,
        )
        .unwrap();
        match queue {
            Response::UiQueue {
                songs,
                index,
                repeat,
                mix,
                position,
                state,
                volume,
                muted,
            } => {
                assert_eq!(songs.len(), 1);
                assert_eq!(index, Some(0));
                assert_eq!(repeat, Repeat::One);
                assert_eq!(mix.as_deref(), Some("Air"));
                assert_eq!(position, 12.25);
                assert_eq!(state, PlayState::Paused);
                assert_eq!(volume, 55);
                assert!(muted);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let found: Response = serde_json::from_str(
            r#"{"type":"ui-found","artists":[{"id":"ar1","name":"Air"}],"albums":[],"songs":[{"id":"s1","title":"Talisman"}]}"#,
        )
        .unwrap();
        match found {
            Response::UiFound(f) => {
                assert_eq!(f.artists.len(), 1);
                assert_eq!(f.songs[0].title, "Talisman");
            }
            other => panic!("unexpected: {other:?}"),
        }

        let err: Response =
            serde_json::from_str(r#"{"type":"error","message":"nothing is playing"}"#).unwrap();
        match err {
            Response::Error { message } => assert_eq!(message, "nothing is playing"),
            other => panic!("unexpected: {other:?}"),
        }

        // Status mix_loading & authenticated defaults and explicit values.
        let status_default: Response = serde_json::from_str(r#"{"type":"status"}"#).unwrap();
        match status_default {
            Response::Status(s) => {
                assert!(!s.mix_loading);
                assert!(s.authenticated);
            }
            other => panic!("unexpected: {other:?}"),
        }
        let status_flags: Response = serde_json::from_str(
            r#"{"type":"status","mix_loading":true,"authenticated":false}"#,
        )
        .unwrap();
        match status_flags {
            Response::Status(s) => {
                assert!(s.mix_loading);
                assert!(!s.authenticated);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn partial_line_framing_and_commands_over_unix_pair() {
        let (watch_client, mut watch_server) = UnixStream::pair().unwrap();
        let (rpc_client, mut rpc_server) = UnixStream::pair().unwrap();
        rpc_server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let mut client = DaemonClient::from_streams(watch_client, rpc_client);
        assert!(client.is_connected());
        assert!(client.watch_fd().is_some());
        assert!(client.rpc_fd().is_some());

        // Send a command and verify exact JSON-line wire output.
        client.cmd_seek(91.5);
        client.cmd_volume(0.75);
        client.ui_albums("newest", 20, 40, None);
        client.ui_search("air", 0, 12, 24, 6, 12, 24, None);
        let sample_song = Song {
            id: "s1".to_owned(),
            title: "Talisman".to_owned(),
            artist: "Air".to_owned(),
            ..Song::default()
        };
        client.ui_enqueue_songs(std::slice::from_ref(&sample_song), true);
        client.ui_enqueue_album("al1", false);
        client.ui_enqueue_playlist("pl1", true);
        client.ui_toggle_mix();
        client.ui_login(None, "https://music.example", &[], "alice", "secret", None, true);
        client.cmd_remove(3);
        let mut received = vec![0u8; 4096];
        let n = rpc_server.read(&mut received).unwrap();
        let text = std::str::from_utf8(&received[..n]).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0], json!({"cmd": "seek", "secs": 91.5}));
        assert_eq!(
            lines[1],
            json!({"cmd": "volume", "percent": 75, "relative": false})
        );
        assert_eq!(
            lines[2],
            json!({"cmd": "ui-albums", "list": "newest", "offset": 20, "count": 40})
        );
        assert_eq!(
            lines[3],
            json!({
                "cmd": "ui-search",
                "query": "air",
                "artist_offset": 0,
                "album_offset": 12,
                "song_offset": 24,
                "artist_count": 6,
                "album_count": 12,
                "song_count": 24,
            })
        );
        assert_eq!(
            lines[4],
            json!({
                "cmd": "ui-enqueue-songs",
                "songs": [sample_song],
                "next": true,
            })
        );
        assert_eq!(
            lines[5],
            json!({"cmd": "ui-enqueue-album", "id": "al1", "next": false})
        );
        assert_eq!(
            lines[6],
            json!({"cmd": "ui-enqueue-playlist", "id": "pl1", "next": true})
        );
        assert_eq!(lines[7], json!({"cmd": "ui-toggle-mix"}));
        assert_eq!(
            lines[8],
            json!({
                "cmd": "ui-login",
                "url": "https://music.example",
                "username": "alice",
                "password": "secret",
                "remember": true,
            })
        );
        assert_eq!(lines[9], json!({"cmd": "remove", "index": 3}));

        // Partial line on watch_fd: first half arrives, then second half + another complete line.
        watch_server
            .write_all(b"{\"type\":\"status\",\"state\":\"play")
            .unwrap();
        assert!(client.poll_watch().is_empty());

        watch_server
            .write_all(b"ing\",\"volume\":64}\n{\"type\":\"status\",\"state\":\"paused\",\"volume\":32}\n")
            .unwrap();
        let got = client.poll_watch();
        assert_eq!(got.len(), 2);
        assert!(matches!(&got[0], Response::Status(s) if s.state == PlayState::Playing && s.volume == 64));
        assert!(matches!(&got[1], Response::Status(s) if s.state == PlayState::Paused && s.volume == 32));

        // Partial line on rpc_fd + clean EOF disconnect detection.
        rpc_server.write_all(b"{\"type\":\"ui-cover\",\"id\":\"c1\",").unwrap();
        assert!(client.flush_and_poll_rpc().is_empty());
        rpc_server.write_all(b"\"path\":null}\n").unwrap();
        let rpc_got = client.flush_and_poll_rpc();
        assert_eq!(rpc_got.len(), 1);
        assert!(matches!(&rpc_got[0], Response::UiCover { id, path: None } if id == "c1"));

        let _ = rpc_server.shutdown(std::net::Shutdown::Both);
        drop(rpc_server);
        assert!(client.flush_and_poll_rpc().is_empty());
        assert!(!client.is_connected());
        assert!(client.rpc_fd().is_none());
    }

    #[test]
    fn deserializes_ui_meter_song_codec_metadata_and_sends_ui_meter_cmd() {
        // 1. Response::UiMeter deserialization (full payload & defaults).
        let meter: Response = serde_json::from_str(
            r#"{"type":"ui-meter","left":184,"right":172,"bands":[12,34,56,78,90,112,134,156]}"#,
        )
        .unwrap();
        match meter {
            Response::UiMeter { left, right, bands } => {
                assert_eq!(left, 184);
                assert_eq!(right, 172);
                assert_eq!(bands, [12, 34, 56, 78, 90, 112, 134, 156]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let meter_default: Response = serde_json::from_str(r#"{"type":"ui-meter"}"#).unwrap();
        match meter_default {
            Response::UiMeter { left, right, bands } => {
                assert_eq!(left, 0);
                assert_eq!(right, 0);
                assert_eq!(bands, [0; 8]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 2. Song codec metadata fields (`suffix`, `bitRate`, `samplingRate`, `bitDepth`).
        let song: Song = serde_json::from_str(
            r#"{"id":"s-hires","title":"Aja","artist":"Steely Dan","album":"Aja","duration":477,"suffix":"flac","bitRate":2822,"samplingRate":96000,"bitDepth":24}"#,
        )
        .unwrap();
        assert_eq!(song.suffix.as_deref(), Some("flac"));
        assert_eq!(song.bit_rate, Some(2822));
        assert_eq!(song.sampling_rate, Some(96000));
        assert_eq!(song.bit_depth, Some(24));

        // Missing codec metadata defaults cleanly to None.
        let minimal_song: Song =
            serde_json::from_str(r#"{"id":"s-min","title":"Minimal"}"#).unwrap();
        assert_eq!(minimal_song.suffix, None);
        assert_eq!(minimal_song.bit_rate, None);
        assert_eq!(minimal_song.sampling_rate, None);
        assert_eq!(minimal_song.bit_depth, None);

        // 3. `ui_meter()` wire JSON over UnixStream pair.
        let (watch_client, _watch_server) = UnixStream::pair().unwrap();
        let (rpc_client, mut rpc_server) = UnixStream::pair().unwrap();
        rpc_server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut client = DaemonClient::from_streams(watch_client, rpc_client);
        client.ui_meter();
        let mut buf = [0u8; 256];
        let n = rpc_server.read(&mut buf).unwrap();
        let wire: serde_json::Value =
            serde_json::from_str(std::str::from_utf8(&buf[..n]).unwrap().trim()).unwrap();
        assert_eq!(wire, json!({"cmd": "ui-meter"}));
    }

    #[test]
    fn status_capabilities_legacy_partial_and_ui_providers_round_trip() {
        // 1. Legacy Status JSON without provider/capabilities defaults cleanly.
        let legacy: Response =
            serde_json::from_str(r#"{"type":"status","state":"stopped","volume":50}"#).unwrap();
        match legacy {
            Response::Status(s) => {
                assert_eq!(s.provider, None);
                assert_eq!(s.capabilities, BackendCapabilities::all());
                assert!(s.capabilities.browse_home);
                assert!(s.capabilities.radio);
                assert!(s.capabilities.similar_mix);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 2. New Status JSON with provider & partial capabilities defaults omitted flags to true.
        let partial: Response = serde_json::from_str(
            r#"{"type":"status","provider":"local","capabilities":{"radio":false,"similar_mix":false,"scrobble":false}}"#,
        )
        .unwrap();
        match partial {
            Response::Status(s) => {
                assert_eq!(s.provider.as_deref(), Some("local"));
                assert!(s.capabilities.browse_home);
                assert!(s.capabilities.browse_artists);
                assert!(s.capabilities.browse_albums);
                assert!(s.capabilities.playlists);
                assert!(s.capabilities.starred);
                assert!(!s.capabilities.radio);
                assert!(s.capabilities.search);
                assert!(!s.capabilities.similar_mix);
                assert!(!s.capabilities.scrobble);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 3. Response::UiProviders round-trip including known AuthKinds and unknown fallback.
        let providers_resp: Response = serde_json::from_str(
            r#"{
                "type":"ui-providers",
                "active":"subsonic",
                "providers":[
                    {"id":"subsonic","name":"Subsonic / Navidrome","auth":"credentials","capabilities":{"radio":true}},
                    {"id":"spotify","name":"Spotify","auth":"oauth-pkce","capabilities":{"radio":false,"similar_mix":false}},
                    {"id":"local","name":"Local Files","auth":"local-path","capabilities":{"radio":false,"playlists":false}},
                    {"id":"future","name":"Future Service","auth":"magic-passkey"}
                ]
            }"#,
        )
        .unwrap();
        match &providers_resp {
            Response::UiProviders {
                providers,
                active,
                profiles,
                active_profile,
                browsers,
                omni_mode,
                omni_excluded,
            } => {
                assert_eq!(active.as_deref(), Some("subsonic"));
                assert!(profiles.is_empty());
                assert_eq!(active_profile, &None);
                assert!(browsers.is_empty());
                assert!(!omni_mode);
                assert!(omni_excluded.is_empty());
                assert_eq!(providers.len(), 4);
                assert_eq!(providers[0].auth, AuthKind::Credentials);
                assert_eq!(providers[1].auth, AuthKind::OAuthPkce);
                assert!(!providers[1].capabilities.radio);
                assert!(!providers[1].capabilities.similar_mix);
                assert!(providers[1].capabilities.browse_home);
                assert_eq!(providers[2].auth, AuthKind::LocalPath);
                assert!(!providers[2].capabilities.playlists);
                assert_eq!(providers[3].auth, AuthKind::Unknown);
                assert_eq!(providers[3].capabilities, BackendCapabilities::all());
            }
            other => panic!("unexpected: {other:?}"),
        }
        let round_tripped: Response =
            serde_json::from_str(&serde_json::to_string(&providers_resp).unwrap()).unwrap();
        match round_tripped {
            Response::UiProviders {
                providers,
                active,
                profiles,
                active_profile,
                browsers,
                ..
            } => {
                assert_eq!(active.as_deref(), Some("subsonic"));
                assert!(profiles.is_empty());
                assert_eq!(active_profile, None);
                assert!(browsers.is_empty());
                assert_eq!(providers.len(), 4);
                assert_eq!(providers[1].auth, AuthKind::OAuthPkce);
                assert_eq!(providers[3].auth, AuthKind::Unknown);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 4. ui_providers() and provider-scoped ui_login() wire JSON.
        let (watch_client, _watch_server) = UnixStream::pair().unwrap();
        let (rpc_client, mut rpc_server) = UnixStream::pair().unwrap();
        rpc_server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut client = DaemonClient::from_streams(watch_client, rpc_client);
        client.ui_providers();
        client.ui_login(
            Some("jellyfin"),
            "https://jf.example",
            &[],
            "bob",
            "pw",
            None,
            false,
        );
        let mut buf = [0u8; 512];
        let n = rpc_server.read(&mut buf).unwrap();
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&buf[..n])
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0], json!({"cmd": "ui-providers"}));
        assert_eq!(
            lines[1],
            json!({
                "cmd": "ui-login",
                "provider": "jellyfin",
                "url": "https://jf.example",
                "username": "bob",
                "password": "pw",
                "remember": false,
            })
        );
    }

    #[test]
    fn ui_login_includes_paths_when_non_empty_and_omits_when_empty() {
        let (watch_client, _watch_server) = UnixStream::pair().unwrap();
        let (rpc_client, mut rpc_server) = UnixStream::pair().unwrap();
        rpc_server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut client = DaemonClient::from_streams(watch_client, rpc_client);

        let local_paths = vec!["~/Music".to_owned(), "/mnt/nas/flac".to_owned()];
        client.ui_login(Some("local"), "~/Music", &local_paths, "", "", None, true);
        client.ui_login(
            Some("subsonic"),
            "https://music.example",
            &[],
            "alice",
            "pw",
            None,
            true,
        );

        let mut buf = [0u8; 1024];
        let n = rpc_server.read(&mut buf).unwrap();
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&buf[..n])
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            json!({
                "cmd": "ui-login",
                "provider": "local",
                "url": "~/Music",
                "paths": ["~/Music", "/mnt/nas/flac"],
                "username": "",
                "password": "",
                "remember": true,
            })
        );
        assert!(lines[1].get("paths").is_none());
        assert_eq!(
            lines[1],
            json!({
                "cmd": "ui-login",
                "provider": "subsonic",
                "url": "https://music.example",
                "username": "alice",
                "password": "pw",
                "remember": true,
            })
        );
    }

    #[test]
    fn saved_profiles_wire_deserialization_status_profile_id_and_commands() {
        // 1. Legacy UiProviders JSON (no profiles / active_profile) defaults cleanly.
        let legacy: Response = serde_json::from_str(
            r#"{"type":"ui-providers","active":"subsonic","providers":[{"id":"subsonic","name":"Subsonic"}]}"#,
        )
        .unwrap();
        match legacy {
            Response::UiProviders {
                providers,
                active,
                profiles,
                active_profile,
                browsers,
                ..
            } => {
                assert_eq!(providers.len(), 1);
                assert_eq!(active.as_deref(), Some("subsonic"));
                assert!(profiles.is_empty());
                assert_eq!(active_profile, None);
                assert!(browsers.is_empty());
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 2. New UiProviders JSON with profiles & active_profile deserializes & round-trips.
        let with_profiles: Response = serde_json::from_str(
            r#"{
                "type":"ui-providers",
                "active":"subsonic",
                "active_profile":"subsonic:alice@home",
                "providers":[{"id":"subsonic","name":"Subsonic"},{"id":"local","name":"Local Library","auth":"local-path"}],
                "profiles":[
                    {"id":"subsonic:alice@home","provider":"subsonic","label":"alice@home.example","detail":"https://home.example"},
                    {"id":"local:default","provider":"local","label":"Local Library","paths":["~/Music","/mnt/flac"]}
                ]
            }"#,
        )
        .unwrap();
        match &with_profiles {
            Response::UiProviders {
                providers,
                active,
                profiles,
                active_profile,
                browsers,
                ..
            } => {
                assert_eq!(providers.len(), 2);
                assert_eq!(active.as_deref(), Some("subsonic"));
                assert_eq!(active_profile.as_deref(), Some("subsonic:alice@home"));
                assert!(browsers.is_empty());
                assert_eq!(profiles.len(), 2);
                assert_eq!(profiles[0].id, "subsonic:alice@home");
                assert_eq!(profiles[0].provider, "subsonic");
                assert_eq!(profiles[0].label, "alice@home.example");
                assert_eq!(profiles[0].detail, "https://home.example");
                assert!(profiles[0].paths.is_empty());
                assert_eq!(profiles[1].id, "local:default");
                assert_eq!(profiles[1].provider, "local");
                assert_eq!(profiles[1].detail, "");
                assert_eq!(profiles[1].paths, vec!["~/Music", "/mnt/flac"]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 3. Status.profile_id defaults to None when omitted and round-trips when present.
        let st_missing: Response = serde_json::from_str(r#"{"type":"status"}"#).unwrap();
        match st_missing {
            Response::Status(s) => assert_eq!(s.profile_id, None),
            other => panic!("unexpected: {other:?}"),
        }
        let st_present: Response = serde_json::from_str(
            r#"{"type":"status","provider":"Subsonic","profile_id":"subsonic:bob@work"}"#,
        )
        .unwrap();
        let st_roundtrip: Response =
            serde_json::from_str(&serde_json::to_string(&st_present).unwrap()).unwrap();
        match st_roundtrip {
            Response::Status(s) => {
                assert_eq!(s.provider.as_deref(), Some("Subsonic"));
                assert_eq!(s.profile_id.as_deref(), Some("subsonic:bob@work"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 4. ui_switch_profile & ui_forget_profile serialize exact wire JSON.
        let (watch_client, _watch_server) = UnixStream::pair().unwrap();
        let (rpc_client, mut rpc_server) = UnixStream::pair().unwrap();
        rpc_server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut client = DaemonClient::from_streams(watch_client, rpc_client);
        client.ui_switch_profile("subsonic:bob@work");
        client.ui_forget_profile("local:default");

        let mut buf = [0u8; 512];
        let n = rpc_server.read(&mut buf).unwrap();
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&buf[..n])
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            json!({"cmd": "ui-switch-profile", "id": "subsonic:bob@work"})
        );
        assert_eq!(
            lines[1],
            json!({"cmd": "ui-forget-profile", "id": "local:default"})
        );
    }

    #[test]
    fn ui_providers_browsers_deserialization_and_ui_login_browser_wire_json() {
        // 1. Legacy UiProviders JSON (no `browsers` field) defaults cleanly to empty vec.
        let legacy: Response = serde_json::from_str(
            r#"{"type":"ui-providers","active":"ytmusic","providers":[{"id":"ytmusic","name":"YouTube Music","auth":"token"}]}"#,
        )
        .unwrap();
        match legacy {
            Response::UiProviders { browsers, .. } => {
                assert!(browsers.is_empty());
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 2. New UiProviders JSON with `browsers` array deserializes & round-trips cleanly.
        let with_browsers: Response = serde_json::from_str(
            r#"{
                "type":"ui-providers",
                "active":"ytmusic",
                "providers":[{"id":"ytmusic","name":"YouTube Music","auth":"token"}],
                "browsers":[
                    {"id":"chrome","name":"Chrome"},
                    {"id":"brave","name":"Brave"}
                ]
            }"#,
        )
        .unwrap();
        match &with_browsers {
            Response::UiProviders { browsers, .. } => {
                assert_eq!(
                    browsers,
                    &vec![
                        BrowserOption {
                            id: "chrome".to_owned(),
                            name: "Chrome".to_owned(),
                        },
                        BrowserOption {
                            id: "brave".to_owned(),
                            name: "Brave".to_owned(),
                        },
                    ]
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
        let round_tripped: Response =
            serde_json::from_str(&serde_json::to_string(&with_browsers).unwrap()).unwrap();
        match round_tripped {
            Response::UiProviders { browsers, .. } => {
                assert_eq!(browsers.len(), 2);
                assert_eq!(browsers[0].id, "chrome");
                assert_eq!(browsers[1].name, "Brave");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 3. `ui_login` includes `"browser"` when `Some` and omits it when `None`.
        let (watch_client, _watch_server) = UnixStream::pair().unwrap();
        let (rpc_client, mut rpc_server) = UnixStream::pair().unwrap();
        rpc_server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut client = DaemonClient::from_streams(watch_client, rpc_client);

        client.ui_login(Some("ytmusic"), "", &[], "", "", Some("chrome"), true);
        client.ui_login(Some("ytmusic"), "", &[], "", "", None, true);

        let mut buf = [0u8; 1024];
        let n = rpc_server.read(&mut buf).unwrap();
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&buf[..n])
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            json!({
                "cmd": "ui-login",
                "provider": "ytmusic",
                "url": "",
                "username": "",
                "password": "",
                "browser": "chrome",
                "remember": true,
            })
        );
        assert!(lines[1].get("browser").is_none());
        assert_eq!(
            lines[1],
            json!({
                "cmd": "ui-login",
                "provider": "ytmusic",
                "url": "",
                "username": "",
                "password": "",
                "remember": true,
            })
        );
    }

    #[test]
    fn status_error_field_deserializes_legacy_and_populated_json() {
        assert_eq!(Status::default().error, None);

        // 1. Legacy Status JSON (without `error`) defaults cleanly to None.
        let legacy: Response = serde_json::from_str(
            r#"{"type":"status","state":"stopped","volume":80,"authenticated":true}"#,
        )
        .unwrap();
        match legacy {
            Response::Status(s) => assert_eq!(s.error, None),
            other => panic!("unexpected: {other:?}"),
        }

        // 2. Explicit null `error` also deserializes to None.
        let explicit_null: Response =
            serde_json::from_str(r#"{"type":"status","state":"playing","error":null}"#).unwrap();
        match explicit_null {
            Response::Status(s) => assert_eq!(s.error, None),
            other => panic!("unexpected: {other:?}"),
        }

        // 3. New Status JSON with playback error deserializes and round-trips cleanly.
        let msg = "couldn't play track: 403 Forbidden";
        let with_err: Response = serde_json::from_str(&format!(
            r#"{{"type":"status","state":"stopped","error":"{msg}"}}"#
        ))
        .unwrap();
        match &with_err {
            Response::Status(s) => assert_eq!(s.error.as_deref(), Some(msg)),
            other => panic!("unexpected: {other:?}"),
        }
        let round_tripped: Response =
            serde_json::from_str(&serde_json::to_string(&with_err).unwrap()).unwrap();
        match round_tripped {
            Response::Status(s) => assert_eq!(s.error.as_deref(), Some(msg)),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn warm_prefetch_capability_defaults_round_trip_and_ui_warm_songs_wire_json() {
        // 1. Default / all() / none() keep warm_prefetch = false.
        assert!(!BackendCapabilities::default().warm_prefetch);
        assert!(!BackendCapabilities::all().warm_prefetch);
        assert!(!BackendCapabilities::none().warm_prefetch);

        // 2. Legacy Status JSON without warm_prefetch defaults cleanly to false.
        let legacy: Response = serde_json::from_str(
            r#"{"type":"status","provider":"subsonic","capabilities":{"radio":true}}"#,
        )
        .unwrap();
        match legacy {
            Response::Status(s) => {
                assert!(!s.capabilities.warm_prefetch);
                assert!(s.capabilities.radio);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 3. warm_prefetch: true deserializes and round-trips cleanly.
        let warm_enabled: Response = serde_json::from_str(
            r#"{"type":"status","provider":"ytmusic","capabilities":{"warm_prefetch":true}}"#,
        )
        .unwrap();
        match &warm_enabled {
            Response::Status(s) => assert!(s.capabilities.warm_prefetch),
            other => panic!("unexpected: {other:?}"),
        }
        let round_tripped: Response =
            serde_json::from_str(&serde_json::to_string(&warm_enabled).unwrap()).unwrap();
        match round_tripped {
            Response::Status(s) => assert!(s.capabilities.warm_prefetch),
            other => panic!("unexpected: {other:?}"),
        }

        // 4. ui_warm_songs skips empty slices and serializes exact wire JSON for non-empty slices.
        let (watch_client, _watch_server) = UnixStream::pair().unwrap();
        let (rpc_client, mut rpc_server) = UnixStream::pair().unwrap();
        rpc_server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut client = DaemonClient::from_streams(watch_client, rpc_client);

        let songs = vec![
            Song {
                id: "yt-1".to_owned(),
                title: "Track One".to_owned(),
                artist: "Artist".to_owned(),
                ..Song::default()
            },
            Song {
                id: "yt-2".to_owned(),
                title: "Track Two".to_owned(),
                artist: "Artist".to_owned(),
                ..Song::default()
            },
        ];
        client.ui_warm_songs(&[]);
        client.ui_warm_songs(&songs);

        let mut buf = [0u8; 1024];
        let n = rpc_server.read(&mut buf).unwrap();
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&buf[..n])
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0],
            json!({
                "cmd": "ui-warm-songs",
                "songs": songs,
            })
        );
    }

    #[test]
    fn omni_item_source_status_profiles_providers_and_filtered_commands() {
        // 1. ItemSource round-trips in camelCase and is omitted when None.
        let src_json = r#"{"id":"s1","title":"Track","source":{"profileId":"local:default","provider":"local","label":"~/Music"}}"#;
        let song: Song = serde_json::from_str(src_json).unwrap();
        let src = song.source.as_deref().unwrap();
        assert_eq!(src.profile_id, "local:default");
        assert_eq!(src.provider, "local");
        assert_eq!(src.label, "~/Music");
        let serialized = serde_json::to_value(&song).unwrap();
        assert_eq!(
            serialized["source"],
            json!({"profileId": "local:default", "provider": "local", "label": "~/Music"})
        );
        let plain_song = Song {
            id: "s2".into(),
            title: "Plain".into(),
            ..Song::default()
        };
        assert!(serde_json::to_value(&plain_song).unwrap().get("source").is_none());

        // 2. Status with omni_profiles and UiProviders with omni_mode & omni_excluded.
        let st_resp: Response = serde_json::from_str(
            r#"{
                "type":"status",
                "provider":"omni",
                "profile_id":"omni",
                "omni_profiles":[
                    {"id":"local:default","provider":"local","label":"~/Music","capabilities":{"radio":false}},
                    {"id":"ytmusic:guest","provider":"ytmusic","label":"YouTube Music","capabilities":{"starred":false}}
                ]
            }"#,
        )
        .unwrap();
        match st_resp {
            Response::Status(s) => {
                assert_eq!(s.profile_id.as_deref(), Some("omni"));
                assert_eq!(s.omni_profiles.len(), 2);
                assert_eq!(s.omni_profiles[0].id, "local:default");
                assert!(!s.omni_profiles[0].capabilities.radio);
                assert!(s.omni_profiles[0].capabilities.browse_albums);
                assert_eq!(s.omni_profiles[1].provider, "ytmusic");
                assert!(!s.omni_profiles[1].capabilities.starred);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let prov_resp: Response = serde_json::from_str(
            r#"{
                "type":"ui-providers",
                "active":"omni",
                "active_profile":"omni",
                "omni_mode":true,
                "omni_excluded":["radio:default"]
            }"#,
        )
        .unwrap();
        match prov_resp {
            Response::UiProviders {
                omni_mode,
                omni_excluded,
                ..
            } => {
                assert!(omni_mode);
                assert_eq!(omni_excluded, vec!["radio:default"]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 3. Filtered ui_home, ui_albums, ui_search, and ui_set_omni_profile wire JSON.
        let (watch_client, _watch_server) = UnixStream::pair().unwrap();
        let (rpc_client, mut rpc_server) = UnixStream::pair().unwrap();
        rpc_server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut client = DaemonClient::from_streams(watch_client, rpc_client);

        client.ui_home(None);
        client.ui_home(Some("local:default"));
        client.ui_albums("newest", 48, 48, Some("ytmusic:guest"));
        client.ui_search("air", 0, 0, 0, 10, 20, 30, Some("subsonic:home"));
        client.ui_set_omni_profile("radio:default", false);

        let mut buf = [0u8; 2048];
        let n = rpc_server.read(&mut buf).unwrap();
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&buf[..n])
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], json!({"cmd": "ui-home"}));
        assert_eq!(
            lines[1],
            json!({"cmd": "ui-home", "source": "local:default"})
        );
        assert_eq!(
            lines[2],
            json!({
                "cmd": "ui-albums",
                "list": "newest",
                "offset": 48,
                "count": 48,
                "source": "ytmusic:guest",
            })
        );
        assert_eq!(
            lines[3],
            json!({
                "cmd": "ui-search",
                "query": "air",
                "artist_offset": 0,
                "album_offset": 0,
                "song_offset": 0,
                "artist_count": 10,
                "album_count": 20,
                "song_count": 30,
                "source": "subsonic:home",
            })
        );
        assert_eq!(
            lines[4],
            json!({
                "cmd": "ui-set-omni-profile",
                "id": "radio:default",
                "enabled": false,
            })
        );
    }
}
