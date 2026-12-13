//! How a running velplay is controlled from outside: wire protocol types,
//! status capabilities, duration formatting, and core command dispatch.
//!
//! ```text
//! → {"cmd":"add","target":{"kind":"album","query":"moon safari"},"next":true}
//! ← {"type":"ok","message":"playing next: 10 tracks"}
//! ```
//!
//! `watch` is the exception: it's answered with a `status` line straight
//! away and another whenever anything but the position changes.

pub use crate::backend::OmniProfileInfo;
use crate::backend::{BackendCapabilities, MusicBackend, ProviderDescriptor};
use crate::catalog::{BackendCatalog, Catalog};
use crate::engine::{Engine, Notice};
use crate::library::{Item, MixSeed, find_station_with};
use crate::login::{BrowserOption, ProfileSummary};
use crate::model::{Album, AlbumList, Artist, Found, Playlist, Song, StarKind, Station};
use crate::queue::{Queue, Repeat};
#[cfg(feature = "backend-subsonic")]
use crate::subsonic::Client;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Where the running instance listens.
pub fn socket_path() -> PathBuf {
    match dirs::runtime_dir() {
        Some(dir) => dir.join("velplay.sock"),
        None => {
            let user = std::env::var("USER").unwrap_or_else(|_| "user".to_owned());
            std::env::temp_dir().join(format!("velplay-{user}.sock"))
        }
    }
}

/// Formats a duration in seconds as `M:SS`, or `H:MM:SS` once it reaches an hour.
pub fn clock(secs: u64) -> String {
    match secs / 3600 {
        0 => format!("{}:{:02}", secs / 60, secs % 60),
        h => format!("{h}:{:02}:{:02}", (secs % 3600) / 60, secs % 60),
    }
}

// ── wire protocol (split in Rust, flat `{"cmd": "..."}` on the wire) ────────

/// Wire-compatible JSON-lines request envelope.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Request {
    Transport(TransportRequest),
    Window(WindowCommand),
    Command(Command),
    Ui(UiRequest),
}

impl From<TransportRequest> for Request {
    fn from(r: TransportRequest) -> Self {
        Request::Transport(r)
    }
}

impl From<WindowCommand> for Request {
    fn from(w: WindowCommand) -> Self {
        Request::Window(w)
    }
}

impl From<Command> for Request {
    fn from(c: Command) -> Self {
        Request::Command(c)
    }
}

impl From<UiRequest> for Request {
    fn from(u: UiRequest) -> Self {
        Request::Ui(u)
    }
}

impl<'de> Deserialize<'de> for Request {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let cmd = value
            .get("cmd")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| serde::de::Error::missing_field("cmd"))?;
        match cmd {
            "status" | "watch" => serde_json::from_value(value)
                .map(Request::Transport)
                .map_err(serde::de::Error::custom),
            "show" | "hide" | "quit" => serde_json::from_value(value)
                .map(Request::Window)
                .map_err(serde::de::Error::custom),
            c if c.starts_with("ui-") => serde_json::from_value(value)
                .map(Request::Ui)
                .map_err(serde::de::Error::custom),
            _ => serde_json::from_value(value)
                .map(Request::Command)
                .map_err(serde::de::Error::custom),
        }
    }
}

/// Handled directly at the socket transport without waking the application loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum TransportRequest {
    Status,
    /// Status now and after every change, until the connection closes.
    Watch,
}

/// Handled by the host desktop instance (window lifecycle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum WindowCommand {
    /// Opens the window, or brings it forward.
    Show,
    /// Closes the window; playback carries on.
    Hide,
    Quit,
}

/// All playback, queue, mix, station, star, and catalog commands handled by `dispatch`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Command {
    Queue,

    /// Plays `target` in place of the queue, or resumes.
    Play {
        #[serde(default)]
        target: Option<Target>,
    },
    Pause,
    Toggle,
    Stop,
    Next,
    Prev,
    Seek {
        secs: f64,
        #[serde(default)]
        relative: bool,
    },
    Volume {
        percent: i32,
        #[serde(default)]
        relative: bool,
    },
    /// Toggles when `on` is left out.
    Mute {
        #[serde(default)]
        on: Option<bool>,
    },
    /// Cycles when `mode` is left out.
    Repeat {
        #[serde(default)]
        mode: Option<Repeat>,
    },
    Shuffle,

    /// Queue positions count from 0.
    Jump {
        index: usize,
    },
    Remove {
        index: usize,
    },
    Move {
        from: usize,
        to: usize,
    },
    Clear,
    Add {
        target: Target,
        /// After the current song instead of at the end.
        #[serde(default)]
        next: bool,
    },
    /// A mix grown from `seed`, or from the current song.
    Mix {
        #[serde(default)]
        seed: Option<Target>,
    },
    Radio {
        station: String,
    },
    /// Stars (or unstars) `target`, or the current song.
    Star {
        #[serde(default)]
        target: Option<Target>,
        on: bool,
    },

    Search {
        query: String,
    },
    Playlists,
    Stations,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "AlbumList", rename_all = "lowercase")]
enum AlbumListSerde {
    Newest,
    Recent,
    Frequent,
    Random,
    Alphabetical,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "StarKind", rename_all = "lowercase")]
enum StarKindSerde {
    Song,
    Album,
    Artist,
}

/// Headless UI RPC requests shared between `velplayd` and `velplayui`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum UiRequest {
    UiQueue,
    UiMeter,
    UiHome {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    UiArtists,
    UiAlbums {
        #[serde(with = "AlbumListSerde")]
        list: AlbumList,
        #[serde(default)]
        offset: usize,
        count: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    UiAlbum {
        id: String,
    },
    UiArtist {
        id: String,
    },
    UiPlaylists,
    UiPlaylist {
        id: String,
    },
    UiStarred,
    UiStations,
    UiSearch {
        query: String,
        #[serde(default)]
        artist_offset: usize,
        #[serde(default)]
        album_offset: usize,
        #[serde(default)]
        song_offset: usize,
        #[serde(default)]
        artist_count: Option<usize>,
        #[serde(default)]
        album_count: Option<usize>,
        #[serde(default)]
        song_count: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    UiCover {
        id: String,
    },
    UiPlayAlbum {
        id: String,
        #[serde(default)]
        start: usize,
        #[serde(default)]
        shuffle: bool,
    },
    UiPlayPlaylist {
        id: String,
        #[serde(default)]
        start: usize,
        #[serde(default)]
        shuffle: bool,
    },
    UiPlayStarred {
        #[serde(default)]
        start: usize,
        #[serde(default)]
        shuffle: bool,
    },
    UiPlayStation {
        id: String,
    },
    UiPlaySongList {
        songs: Vec<Song>,
        #[serde(default)]
        start: usize,
    },
    UiStar {
        #[serde(with = "StarKindSerde")]
        kind: StarKind,
        id: String,
        on: bool,
    },
    UiEnqueueSongs {
        songs: Vec<Song>,
        #[serde(default)]
        next: bool,
    },
    UiEnqueueAlbum {
        id: String,
        #[serde(default)]
        next: bool,
    },
    UiEnqueuePlaylist {
        id: String,
        #[serde(default)]
        next: bool,
    },
    UiToggleMix,
    UiLogin {
        #[serde(default)]
        provider: Option<String>,
        url: String,
        #[serde(default)]
        paths: Vec<String>,
        username: String,
        password: String,
        #[serde(default = "default_true")]
        remember: bool,
        #[serde(default)]
        browser: Option<String>,
    },
    UiProviders,
    UiSwitchProfile {
        id: String,
    },
    UiForgetProfile {
        id: String,
    },
    UiSetOmniProfile {
        id: String,
        enabled: bool,
    },
    UiWarmSongs {
        songs: Vec<Song>,
    },
}

fn default_true() -> bool {
    true
}

/// Something in the library, found by searching for `query`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Target {
    pub kind: Kind,
    /// Unused for `starred`.
    #[serde(default)]
    pub query: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Song,
    Album,
    Artist,
    Playlist,
    /// All starred songs.
    Starred,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::Song => "song",
            Kind::Album => "album",
            Kind::Artist => "artist",
            Kind::Playlist => "playlist",
            Kind::Starred => "starred songs",
        })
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
        message: String,
    },
    Status(Box<Status>),
    Queue(Queue),
    Found(Found),
    Playlists {
        playlists: Vec<Playlist>,
    },
    Stations {
        stations: Vec<Station>,
    },
    UiQueue {
        songs: Vec<Song>,
        index: Option<usize>,
        repeat: Repeat,
        #[serde(default)]
        mix: Option<String>,
        position: f64,
        state: PlayState,
        volume: u8,
        muted: bool,
    },
    UiHome {
        newest: Vec<Album>,
        recent: Vec<Album>,
        frequent: Vec<Album>,
        random: Vec<Album>,
    },
    UiArtists {
        artists: Vec<Artist>,
    },
    UiAlbums {
        albums: Vec<Album>,
        more: bool,
    },
    UiAlbum {
        album: Album,
        songs: Vec<Song>,
    },
    UiArtist {
        artist: Artist,
        albums: Vec<Album>,
        #[serde(default)]
        about: Option<String>,
        #[serde(default)]
        top_songs: Vec<Song>,
    },
    UiPlaylists {
        playlists: Vec<Playlist>,
    },
    UiSongs {
        songs: Vec<Song>,
    },
    UiFound(Found),
    UiStations {
        stations: Vec<Station>,
    },
    UiCover {
        id: String,
        #[serde(default)]
        path: Option<PathBuf>,
    },
    UiMeter {
        left: u8,
        right: u8,
        bands: [u8; 8],
    },
    UiProviders {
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

impl Response {
    pub fn ok(message: impl Into<String>) -> Self {
        Response::Ok {
            message: Some(message.into()),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Response::Error {
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlayState {
    Playing,
    Paused,
    #[default]
    Stopped,
    /// Waiting for a track or station to start.
    Loading,
}

/// What's playing, and how.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub state: PlayState,
    /// The queue's current song; none while a station plays.
    pub song: Option<Song>,
    pub radio: Option<Radio>,
    /// Seconds into the song.
    pub position: f64,
    /// Seconds; 0 if unknown (and for radio).
    pub duration: u64,
    /// 0 to 100 (stored level, preserved while muted).
    pub volume: u8,
    pub muted: bool,
    pub repeat: Repeat,
    /// The current song's place in the queue, from 0.
    pub index: Option<usize>,
    pub length: usize,
    /// What the endless mix grew from, while one plays.
    pub mix: Option<String>,
    /// True while similar songs for a mix are being looked up.
    #[serde(default)]
    pub mix_loading: bool,
    /// The current cover art, once it's been downloaded.
    pub cover: Option<PathBuf>,
    /// Whether the daemon currently holds an authenticated server session.
    #[serde(default = "default_true")]
    pub authenticated: bool,
    /// Active music backend identifier (e.g. `"subsonic"`), if connected.
    #[serde(default)]
    pub provider: Option<String>,
    /// Active saved profile identifier, if connected via a saved profile.
    #[serde(default)]
    pub profile_id: Option<String>,
    /// Capabilities advertised by the active music backend.
    #[serde(default)]
    pub capabilities: BackendCapabilities,
    /// Active child profiles when connected in All Providers (`omni`) mode.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omni_profiles: Vec<OmniProfileInfo>,
    /// Most recent playback or load error, cleared on the next play action or successful start.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Radio {
    pub station: String,
    /// What the station says is playing.
    pub title: Option<String>,
}

impl Status {
    /// Whether anything but the position differs.
    pub fn differs(&self, other: &Status) -> bool {
        self.state != other.state
            || self.song != other.song
            || self.radio != other.radio
            || self.duration != other.duration
            || self.volume != other.volume
            || self.muted != other.muted
            || self.repeat != other.repeat
            || self.index != other.index
            || self.length != other.length
            || self.mix != other.mix
            || self.mix_loading != other.mix_loading
            || self.cover != other.cover
            || self.authenticated != other.authenticated
            || self.provider != other.provider
            || self.profile_id != other.profile_id
            || self.capabilities != other.capabilities
            || self.omni_profiles != other.omni_profiles
            || self.error != other.error
    }

    /// Whether a manual `Next` can advance to another song.
    pub fn can_go_next(&self) -> bool {
        self.radio.is_none()
            && self
                .index
                .is_some_and(|i| i + 1 < self.length || self.repeat == Repeat::All)
    }

    /// Whether `Prev` can act (restarts track 0 or steps to the previous track).
    pub fn can_go_previous(&self) -> bool {
        self.radio.is_none() && self.index.is_some()
    }

    /// Whether `Play` has a queue song or station to start/resume.
    pub fn can_play(&self) -> bool {
        self.length > 0 || self.radio.is_some()
    }

    /// Whether seeking is currently permitted (active queue song playing or paused).
    pub fn can_seek(&self) -> bool {
        self.radio.is_none()
            && self.song.is_some()
            && matches!(self.state, PlayState::Playing | PlayState::Paused)
    }
}

// ── sibling command dispatch module ─────────────────────────────────────────

/// Domain events emitted by `dispatch` / `finish` so front ends keep notices
/// and `LibraryStore` synchronized across GUI, CLI, and MPRIS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlEvent {
    Notice(Notice),
    Starred {
        kind: StarKind,
        id: String,
        on: bool,
    },
}

#[derive(Debug, Clone)]
pub struct CommandOutcome {
    pub response: Response,
    pub events: Vec<ControlEvent>,
}

impl CommandOutcome {
    fn ok(response: Response) -> Self {
        Self {
            response,
            events: Vec::new(),
        }
    }

    fn err(message: impl Into<String>) -> Self {
        Self {
            response: Response::error(message),
            events: Vec::new(),
        }
    }
}

/// Result of dispatching a `Command` synchronously against `Engine`.
#[derive(Debug)]
pub enum Dispatch {
    /// Completed immediately without network I/O.
    Done(CommandOutcome),
    /// Requires async catalog resolution before completing.
    Pending(PendingCommand),
}

/// Opaque sans-IO descriptor for async command resolution.
#[derive(Debug)]
pub struct PendingCommand(PendingOp);

#[derive(Debug)]
enum PendingOp {
    Play(Target),
    Add { target: Target, next: bool },
    Mix(Target),
    Radio(String),
    StarTarget { target: Target, on: bool },
    StarSong { id: String, name: String, on: bool },
    Search(String),
    Playlists,
    Stations,
}

/// Opaque resolved payload for `finish`.
pub struct CommandResolution(ResolvedOp);

impl fmt::Debug for CommandResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CommandResolution")
    }
}

enum ResolvedOp {
    Immediate(Response),
    Play { name: String, songs: Vec<Song> },
    Add { songs: Vec<Song>, next: bool },
    Mix(Box<MixSeed>),
    Radio(Station),
    Starred {
        kind: StarKind,
        id: String,
        name: String,
        on: bool,
    },
}

impl PendingCommand {
    /// Legacy adapter: resolves targets, stations, star mutations, or
    /// read-only catalog queries against a Subsonic `Client`.
    #[cfg(feature = "backend-subsonic")]
    pub async fn resolve(self, client: Client) -> CommandResolution {
        self.resolve_with(&BackendCatalog(&client)).await
    }

    /// Resolves targets, stations, star mutations, or read-only catalog
    /// queries against any pluggable [`MusicBackend`].
    pub async fn resolve_backend(self, backend: Arc<dyn MusicBackend>) -> CommandResolution {
        self.resolve_with(&BackendCatalog(backend.as_ref())).await
    }

    pub(crate) async fn resolve_with(self, catalog: &dyn Catalog) -> CommandResolution {
        match self.0 {
            PendingOp::Play(target) => match resolve_songs(catalog, &target).await {
                Ok((name, songs)) => CommandResolution(ResolvedOp::Play { name, songs }),
                Err(e) => CommandResolution(ResolvedOp::Immediate(Response::error(format!("{e:#}")))),
            },
            PendingOp::Add { target, next } => match resolve_songs(catalog, &target).await {
                Ok((_, songs)) => CommandResolution(ResolvedOp::Add { songs, next }),
                Err(e) => CommandResolution(ResolvedOp::Immediate(Response::error(format!("{e:#}")))),
            },
            PendingOp::Mix(target) => match resolve_mix_seed(catalog, &target).await {
                Ok(seed) => CommandResolution(ResolvedOp::Mix(Box::new(seed))),
                Err(e) => CommandResolution(ResolvedOp::Immediate(Response::error(format!("{e:#}")))),
            },
            PendingOp::Radio(name) => match find_station_with(catalog, &name).await {
                Ok(station) => CommandResolution(ResolvedOp::Radio(station)),
                Err(e) => CommandResolution(ResolvedOp::Immediate(Response::error(format!("{e:#}")))),
            },
            PendingOp::StarTarget { target, on } => match resolve_star_target(catalog, &target, on).await {
                Ok((kind, id, name)) => CommandResolution(ResolvedOp::Starred {
                    kind,
                    id,
                    name,
                    on,
                }),
                Err(e) => CommandResolution(ResolvedOp::Immediate(Response::error(format!("{e:#}")))),
            },
            PendingOp::StarSong { id, name, on } => match catalog.set_starred(StarKind::Song, &id, on).await {
                Ok(()) => CommandResolution(ResolvedOp::Starred {
                    kind: StarKind::Song,
                    id,
                    name,
                    on,
                }),
                Err(e) => CommandResolution(ResolvedOp::Immediate(Response::error(format!("{e:#}")))),
            },
            PendingOp::Search(query) => {
                let resp = match catalog.search(&query).await {
                    Ok(found) => Response::Found(found),
                    Err(e) => Response::error(format!("{e:#}")),
                };
                CommandResolution(ResolvedOp::Immediate(resp))
            }
            PendingOp::Playlists => {
                let resp = match catalog.playlists().await {
                    Ok(playlists) => Response::Playlists { playlists },
                    Err(e) => Response::error(format!("{e:#}")),
                };
                CommandResolution(ResolvedOp::Immediate(resp))
            }
            PendingOp::Stations => {
                let resp = match catalog.stations().await {
                    Ok(stations) => Response::Stations { stations },
                    Err(e) => Response::error(format!("{e:#}")),
                };
                CommandResolution(ResolvedOp::Immediate(resp))
            }
        }
    }
}

async fn resolve_songs(catalog: &dyn Catalog, target: &Target) -> Result<(String, Vec<Song>)> {
    let item = Item::find_with(catalog, target).await?;
    let name = item.describe();
    let songs = item.songs_with(catalog).await?;
    if songs.is_empty() {
        return Err(anyhow!("{name} has no tracks"));
    }
    Ok((name, songs))
}

async fn resolve_mix_seed(catalog: &dyn Catalog, target: &Target) -> Result<MixSeed> {
    let item = Item::find_with(catalog, target).await?;
    item.seed()
        .ok_or_else(|| anyhow!("mixes grow from a song, album or artist"))
}

async fn resolve_star_target(
    catalog: &dyn Catalog,
    target: &Target,
    on: bool,
) -> Result<(StarKind, String, String)> {
    let item = Item::find_with(catalog, target).await?;
    let name = item.describe();
    let (kind, id) = item
        .star()
        .ok_or_else(|| anyhow!("only songs, albums and artists can be starred"))?;
    let id = id.to_owned();
    catalog.set_starred(kind, &id, on).await?;
    Ok((kind, id, name))
}

/// Dispatches any `Command` synchronously against `Engine`.
///
/// Validation and caller-only errors return `Dispatch::Done(CommandOutcome {
/// response: Response::Error, events: [] })` without emitting window notices.
pub fn dispatch(command: Command, engine: &mut Engine) -> Dispatch {
    let cursor = engine.notice_cursor();
    let state = engine.state();
    let active = matches!(state, PlayState::Playing | PlayState::Paused);

    let fallback = match command {
        Command::Queue => return Dispatch::Done(CommandOutcome::ok(Response::Queue(engine.queue().clone()))),

        Command::Play { target: None } => {
            if engine.queue().songs.is_empty() && engine.station().is_none() {
                return Dispatch::Done(CommandOutcome::err("the queue is empty"));
            }
            if state != PlayState::Playing {
                engine.play_pause();
            }
            None
        }
        Command::Play {
            target: Some(target),
        } => return Dispatch::Pending(PendingCommand(PendingOp::Play(target))),
        Command::Pause => {
            if state == PlayState::Playing {
                engine.play_pause();
            }
            Some("paused".to_owned())
        }
        Command::Toggle => {
            engine.play_pause();
            None
        }
        Command::Stop => {
            engine.stop();
            Some("stopped".to_owned())
        }
        Command::Next => {
            if engine.station().is_some() {
                return Dispatch::Done(CommandOutcome::err("a station has no next track"));
            }
            if engine.queue().skip_next().is_none() {
                return Dispatch::Done(CommandOutcome::err("already on the last track"));
            }
            engine.next();
            engine.current_song().map(|s| format!("playing {}", s.title))
        }
        Command::Prev => {
            if engine.station().is_some() {
                return Dispatch::Done(CommandOutcome::err("a station has no previous track"));
            }
            engine.prev();
            None
        }
        Command::Seek { secs, relative } => {
            if !active {
                return Dispatch::Done(CommandOutcome::err("nothing is playing"));
            }
            if engine.station().is_some() {
                return Dispatch::Done(CommandOutcome::err("radio is live; there's nothing to seek"));
            }
            if relative {
                engine.seek_by(secs.round() as i64);
            } else {
                engine.seek_to(Duration::from_secs_f64(secs.max(0.0)));
            }
            None
        }
        Command::Volume { percent, relative } => {
            let level = if relative {
                (engine.volume() * 100.0).round() as i32 + percent
            } else {
                percent
            }
            .clamp(0, 100);
            engine.set_volume(level as f32 / 100.0);
            Some(format!("volume {level}%"))
        }
        Command::Mute { on } => {
            let mute = on.unwrap_or(!engine.muted());
            engine.set_muted(mute);
            Some(if mute { "muted" } else { "unmuted" }.to_owned())
        }
        Command::Repeat { mode } => {
            match mode {
                Some(m) => engine.set_repeat(m),
                None => engine.cycle_repeat(),
            }
            None
        }
        Command::Shuffle => {
            engine.shuffle_upcoming();
            None
        }
        Command::Jump { index } => {
            if index >= engine.queue().songs.len() {
                return Dispatch::Done(out_of_range(index, engine.queue().songs.len()));
            }
            let title = engine.queue().songs[index].title.clone();
            engine.play_at(index);
            Some(format!("playing {title}"))
        }
        Command::Remove { index } => {
            let len = engine.queue().songs.len();
            if index >= len {
                return Dispatch::Done(out_of_range(index, len));
            }
            if engine.queue().index == Some(index) {
                return Dispatch::Done(CommandOutcome::err("can't remove the track that's playing"));
            }
            let title = engine.queue().songs[index].title.clone();
            engine.remove(index);
            Some(format!("removed {title}"))
        }
        Command::Move { from, to } => {
            let len = engine.queue().songs.len();
            if from >= len {
                return Dispatch::Done(out_of_range(from, len));
            }
            if to >= len {
                return Dispatch::Done(out_of_range(to, len));
            }
            engine.move_to(from, to);
            Some(format!("moved #{} to #{}", from + 1, to + 1))
        }
        Command::Clear => {
            engine.clear();
            None
        }
        Command::Add { target, next } => {
            return Dispatch::Pending(PendingCommand(PendingOp::Add { target, next }));
        }
        Command::Mix { seed: None } => {
            let Some(song) = engine.current_song().cloned() else {
                return Dispatch::Done(CommandOutcome::err("nothing is playing to seed a mix from"));
            };
            engine.start_mix(MixSeed::song(&song));
            None
        }
        Command::Mix { seed: Some(target) } => {
            return Dispatch::Pending(PendingCommand(PendingOp::Mix(target)));
        }
        Command::Radio { station } => {
            return Dispatch::Pending(PendingCommand(PendingOp::Radio(station)));
        }
        Command::Star { target: None, on } => {
            let Some(song) = engine.current_song() else {
                return Dispatch::Done(CommandOutcome::err("nothing is playing to star"));
            };
            return Dispatch::Pending(PendingCommand(PendingOp::StarSong {
                id: song.id.clone(),
                name: song.title.clone(),
                on,
            }));
        }
        Command::Star {
            target: Some(target),
            on,
        } => {
            return Dispatch::Pending(PendingCommand(PendingOp::StarTarget { target, on }));
        }
        Command::Search { query } => {
            return Dispatch::Pending(PendingCommand(PendingOp::Search(query)));
        }
        Command::Playlists => return Dispatch::Pending(PendingCommand(PendingOp::Playlists)),
        Command::Stations => return Dispatch::Pending(PendingCommand(PendingOp::Stations)),
    };

    Dispatch::Done(settle(engine, cursor, fallback, Vec::new()))
}

/// Applies a resolved `PendingCommand` to `Engine` and returns the wire
/// `Response` plus any `ControlEvent`s for front-end synchronization.
pub fn finish(resolution: CommandResolution, engine: &mut Engine) -> CommandOutcome {
    let cursor = engine.notice_cursor();
    let mut extra_events = Vec::new();
    let fallback = match resolution.0 {
        ResolvedOp::Immediate(response) => return CommandOutcome::ok(response),
        ResolvedOp::Play { name, songs } => {
            engine.play_list(songs, 0);
            Some(format!("playing {name}"))
        }
        ResolvedOp::Add { songs, next } => {
            engine.enqueue(songs, next);
            None
        }
        ResolvedOp::Mix(seed) => {
            engine.start_mix(*seed);
            None
        }
        ResolvedOp::Radio(station) => {
            let name = station.name.clone();
            engine.play_station(station);
            Some(format!("playing {name}"))
        }
        ResolvedOp::Starred {
            kind,
            id,
            name,
            on,
        } => {
            if kind == StarKind::Song {
                engine.mark_starred(&id, on);
            }
            extra_events.push(ControlEvent::Starred { kind, id, on });
            let verb = if on { "starred" } else { "unstarred" };
            Some(format!("{verb} {name}"))
        }
    };

    settle(engine, cursor, fallback, extra_events)
}

fn settle(
    engine: &mut Engine,
    cursor: usize,
    fallback: Option<String>,
    mut extra_events: Vec<ControlEvent>,
) -> CommandOutcome {
    let notices = engine.take_notices_since(cursor);
    let mut error = None;
    let mut info = None;
    let mut events = Vec::with_capacity(notices.len() + extra_events.len());
    for notice in notices {
        if notice.error {
            error.get_or_insert_with(|| notice.text.clone());
        } else {
            info = Some(notice.text.clone());
        }
        events.push(ControlEvent::Notice(notice));
    }
    events.append(&mut extra_events);
    let response = match error {
        Some(msg) => Response::error(msg),
        None => Response::Ok {
            message: info.or(fallback),
        },
    };
    CommandOutcome { response, events }
}

fn out_of_range(index: usize, len: usize) -> CommandOutcome {
    CommandOutcome::err(match len {
        0 => "the queue is empty".to_owned(),
        _ => format!("position {} is past the end ({len} in the queue)", index + 1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::fake::FakeAudio;
    use crate::catalog::fake::FakeCatalog;
    use crate::engine::tests::{drive, song, station};
    use crate::queue::MemoryQueueStore;
    use futures::FutureExt;

    fn run_cmd(cmd: Command, engine: &mut Engine, catalog: &FakeCatalog) -> CommandOutcome {
        match dispatch(cmd, engine) {
            Dispatch::Done(outcome) => outcome,
            Dispatch::Pending(pending) => {
                let res = pending
                    .resolve_with(catalog)
                    .now_or_never()
                    .expect("FakeCatalog completes immediately");
                finish(res, engine)
            }
        }
    }

    #[test]
    fn requests_read_as_documented_and_split_cleanly() {
        let r: Request = serde_json::from_str(
            r#"{"cmd":"add","target":{"kind":"album","query":"moon safari"},"next":true}"#,
        )
        .unwrap();
        assert!(matches!(
            r,
            Request::Command(Command::Add {
                target: Target { kind: Kind::Album, ref query },
                next: true,
            }) if query == "moon safari"
        ));
        let r: Request = serde_json::from_str(r#"{"cmd":"play"}"#).unwrap();
        assert!(matches!(r, Request::Command(Command::Play { target: None })));
        let r: Request = serde_json::from_str(r#"{"cmd":"repeat","mode":"one"}"#).unwrap();
        assert!(matches!(
            r,
            Request::Command(Command::Repeat {
                mode: Some(Repeat::One)
            })
        ));
        let r: Request = serde_json::from_str(r#"{"cmd":"status"}"#).unwrap();
        assert!(matches!(r, Request::Transport(TransportRequest::Status)));
        let r: Request = serde_json::from_str(r#"{"cmd":"quit"}"#).unwrap();
        assert!(matches!(r, Request::Window(WindowCommand::Quit)));

        // Round-trip serialization preserves flat `{"cmd": "..."}` wire shape.
        let wire = serde_json::to_string(&Request::from(Command::Next)).unwrap();
        assert_eq!(wire, r#"{"cmd":"next"}"#);

        // Missing or invalid `cmd` yields a specific error message.
        let err = serde_json::from_str::<Request>(r#"{"cmd":"nope"}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown variant `nope`"), "got: {err}");
    }

    #[test]
    fn responses_carry_their_type() {
        let text = serde_json::to_string(&Response::ok("done")).unwrap();
        assert_eq!(text, r#"{"type":"ok","message":"done"}"#);
        let status = serde_json::to_value(Response::Status(Box::default())).unwrap();
        assert_eq!(status["type"], "status");
        assert_eq!(status["state"], "stopped");
    }

    #[test]
    fn found_survives_the_round_trip() {
        let server = r#"{"artist":[{"id":"ar1","name":"Air"}],"song":[{"id":"s1","title":"t"}]}"#;
        let found: Found = serde_json::from_str(server).unwrap();
        let line = serde_json::to_string(&Response::Found(found)).unwrap();
        let Response::Found(back) = serde_json::from_str(&line).unwrap() else {
            panic!("not found");
        };
        assert_eq!(
            (back.artists.len(), back.albums.len(), back.songs.len()),
            (1, 0, 1)
        );
    }

    #[test]
    fn position_alone_isnt_a_change() {
        let a = Status {
            position: 1.0,
            ..Status::default()
        };
        let b = Status {
            position: 9.0,
            ..Status::default()
        };
        assert!(!a.differs(&b));
        assert!(a.differs(&Status { volume: 5, ..b }));
    }

    #[test]
    fn status_capabilities_and_clock_formatting() {
        let mut s = Status {
            state: PlayState::Stopped,
            song: Some(song("a", 100)),
            index: Some(0),
            length: 2,
            ..Status::default()
        };
        assert!(s.can_play());
        assert!(s.can_go_next());
        assert!(s.can_go_previous());
        assert!(!s.can_seek(), "cannot seek while stopped");

        s.state = PlayState::Loading;
        assert!(!s.can_seek(), "cannot seek while loading");

        s.state = PlayState::Playing;
        assert!(s.can_seek());

        s.radio = Some(Radio {
            station: "NTS".into(),
            title: None,
        });
        assert!(!s.can_seek());
        assert!(!s.can_go_next());
        assert!(!s.can_go_previous());
        assert!(s.can_play());

        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(65), "1:05");
        assert_eq!(clock(3661), "1:01:01");
    }

    #[test]
    fn dispatch_validation_and_lookup_errors_never_emit_window_notices() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let mut engine =
            Engine::with_adapters(Box::new(audio), Box::new(MemoryQueueStore::empty()));

        for cmd in [
            Command::Play { target: None },
            Command::Next,
            Command::Seek { secs: 10.0, relative: false },
            Command::Jump { index: 0 },
            Command::Remove { index: 0 },
            Command::Move { from: 0, to: 1 },
            Command::Mix { seed: None },
            Command::Star { target: None, on: true },
            Command::Radio { station: "missing".into() },
            Command::Play {
                target: Some(Target {
                    kind: Kind::Album,
                    query: "missing".into(),
                }),
            },
        ] {
            let out = run_cmd(cmd, &mut engine, &catalog);
            assert!(
                matches!(out.response, Response::Error { .. }),
                "expected error response"
            );
            assert!(
                out.events.is_empty(),
                "caller-only errors must not emit GUI events"
            );
        }
    }

    #[test]
    fn dispatch_next_on_prequeued_track_reports_new_song_title() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        engine.play_list(vec![song("a", 100), song("b", 100)], 0);
        drive(&mut engine, &catalog);
        audio.set_position(Duration::from_secs(80));
        engine.tick();
        drive(&mut engine, &catalog);
        audio.set_position(Duration::from_secs(96));
        engine.tick();
        assert_eq!(audio.queued_id().as_deref(), Some("b"));

        let out = run_cmd(Command::Next, &mut engine, &catalog);
        assert!(
            matches!(out.response, Response::Ok { message: Some(ref m) } if m == "playing Track b"),
            "got: {:?}",
            out.response
        );
    }

    #[test]
    fn dispatch_star_emits_starred_event_for_song_album_and_artist() {
        let audio = FakeAudio::new();
        let mut catalog = FakeCatalog::default();
        catalog.albums.push(Album {
            id: "al1".into(),
            name: "Moon Safari".into(),
            artist: "Air".into(),
            artist_id: Some("ar1".into()),
            year: Some(1998),
            song_count: 10,
            duration: 2600,
            cover_art: None,
            starred: false,
            source: None,
        });
        catalog.artists.push(Artist {
            id: "ar1".into(),
            name: "Air".into(),
            album_count: 1,
            cover_art: None,
            starred: false,
            source: None,
        });
        let mut engine =
            Engine::with_adapters(Box::new(audio), Box::new(MemoryQueueStore::empty()));
        engine.play_list(vec![song("s1", 100)], 0);
        drive(&mut engine, &catalog);

        // Star current song -> updates Engine queue AND emits ControlEvent::Starred.
        let out = run_cmd(Command::Star { target: None, on: true }, &mut engine, &catalog);
        assert!(matches!(out.response, Response::Ok { .. }));
        assert_eq!(
            out.events,
            vec![ControlEvent::Starred {
                kind: StarKind::Song,
                id: "s1".into(),
                on: true,
            }]
        );
        assert!(engine.current_song().unwrap().starred);

        // Star album by target -> emits ControlEvent::Starred for Album.
        let out = run_cmd(
            Command::Star {
                target: Some(Target {
                    kind: Kind::Album,
                    query: "moon safari".into(),
                }),
                on: true,
            },
            &mut engine,
            &catalog,
        );
        assert_eq!(
            out.events,
            vec![ControlEvent::Starred {
                kind: StarKind::Album,
                id: "al1".into(),
                on: true,
            }]
        );

        // Star artist by target -> emits ControlEvent::Starred for Artist.
        let out = run_cmd(
            Command::Star {
                target: Some(Target {
                    kind: Kind::Artist,
                    query: "air".into(),
                }),
                on: false,
            },
            &mut engine,
            &catalog,
        );
        assert_eq!(
            out.events,
            vec![ControlEvent::Starred {
                kind: StarKind::Artist,
                id: "ar1".into(),
                on: false,
            }]
        );
        assert_eq!(
            catalog.star_calls(),
            vec![
                (StarKind::Song, "s1".into(), true),
                (StarKind::Album, "al1".into(), true),
                (StarKind::Artist, "ar1".into(), false),
            ]
        );
    }

    #[test]
    fn dispatch_radio_plays_matching_station_and_search_returns_found() {
        let audio = FakeAudio::new();
        let mut catalog = FakeCatalog::default();
        catalog.stations.push(station("st1", "NTS 1"));
        catalog.songs.push(song("s1", 100));
        let mut engine =
            Engine::with_adapters(Box::new(audio), Box::new(MemoryQueueStore::empty()));

        let out = run_cmd(
            Command::Radio {
                station: "nts".into(),
            },
            &mut engine,
            &catalog,
        );
        assert!(matches!(out.response, Response::Ok { message: Some(ref m) } if m == "playing NTS 1"));
        assert_eq!(engine.station().map(|s| s.id.as_str()), Some("st1"));

        let out = run_cmd(
            Command::Search {
                query: "track".into(),
            },
            &mut engine,
            &catalog,
        );
        assert!(matches!(out.response, Response::Found(ref f) if f.songs.len() == 1));
        assert!(out.events.is_empty());
    }

    #[test]
    fn ui_requests_and_responses_round_trip_flat_wire_format() {
        let sample_song = song("s1", 210);
        let sample_album = Album {
            id: "al1".into(),
            name: "Moon Safari".into(),
            artist: "Air".into(),
            artist_id: Some("ar1".into()),
            year: Some(1998),
            song_count: 10,
            duration: 2600,
            starred: true,
            cover_art: Some("al-1".into()),
            source: None,
        };
        let sample_artist = Artist {
            id: "ar1".into(),
            name: "Air".into(),
            album_count: 4,
            starred: false,
            cover_art: Some("ar-1".into()),
            source: None,
        };
        let sample_playlist = Playlist {
            id: "pl1".into(),
            name: "Late Night".into(),
            song_count: 12,
            source: None,
        };
        let sample_station = station("st1", "NTS 1");

        let requests = vec![
            (UiRequest::UiQueue, "ui-queue"),
            (UiRequest::UiHome { source: None }, "ui-home"),
            (UiRequest::UiArtists, "ui-artists"),
            (
                UiRequest::UiAlbums {
                    list: AlbumList::Frequent,
                    offset: 24,
                    count: 12,
                    source: None,
                },
                "ui-albums",
            ),
            (UiRequest::UiAlbum { id: "al1".into() }, "ui-album"),
            (UiRequest::UiArtist { id: "ar1".into() }, "ui-artist"),
            (UiRequest::UiPlaylists, "ui-playlists"),
            (UiRequest::UiPlaylist { id: "pl1".into() }, "ui-playlist"),
            (UiRequest::UiStarred, "ui-starred"),
            (UiRequest::UiStations, "ui-stations"),
            (
                UiRequest::UiSearch {
                    query: "air".into(),
                    artist_offset: 0,
                    album_offset: 0,
                    song_offset: 0,
                    artist_count: None,
                    album_count: None,
                    song_count: None,
                    source: None,
                },
                "ui-search",
            ),
            (UiRequest::UiCover { id: "al-1".into() }, "ui-cover"),
            (
                UiRequest::UiPlayAlbum {
                    id: "al1".into(),
                    start: 2,
                    shuffle: true,
                },
                "ui-play-album",
            ),
            (
                UiRequest::UiPlayPlaylist {
                    id: "pl1".into(),
                    start: 0,
                    shuffle: false,
                },
                "ui-play-playlist",
            ),
            (
                UiRequest::UiPlayStarred {
                    start: 1,
                    shuffle: true,
                },
                "ui-play-starred",
            ),
            (UiRequest::UiPlayStation { id: "st1".into() }, "ui-play-station"),
            (
                UiRequest::UiPlaySongList {
                    songs: vec![sample_song.clone()],
                    start: 0,
                },
                "ui-play-song-list",
            ),
            (
                UiRequest::UiStar {
                    kind: StarKind::Album,
                    id: "al1".into(),
                    on: true,
                },
                "ui-star",
            ),
            (
                UiRequest::UiEnqueueSongs {
                    songs: vec![sample_song.clone()],
                    next: true,
                },
                "ui-enqueue-songs",
            ),
            (
                UiRequest::UiEnqueueAlbum {
                    id: "al1".into(),
                    next: false,
                },
                "ui-enqueue-album",
            ),
            (
                UiRequest::UiEnqueuePlaylist {
                    id: "pl1".into(),
                    next: true,
                },
                "ui-enqueue-playlist",
            ),
            (UiRequest::UiToggleMix, "ui-toggle-mix"),
            (
                UiRequest::UiLogin {
                    provider: None,
                    url: "https://music.example".into(),
                    paths: Vec::new(),
                    username: "alice".into(),
                    password: "secret".into(),
                    remember: false,
                    browser: None,
                },
                "ui-login",
            ),
            (UiRequest::UiProviders, "ui-providers"),
            (
                UiRequest::UiSwitchProfile {
                    id: "subsonic:alice@https://music.example".into(),
                },
                "ui-switch-profile",
            ),
            (
                UiRequest::UiForgetProfile {
                    id: "local:01234567".into(),
                },
                "ui-forget-profile",
            ),
            (
                UiRequest::UiSetOmniProfile {
                    id: "local:01234567".into(),
                    enabled: false,
                },
                "ui-set-omni-profile",
            ),
            (
                UiRequest::UiWarmSongs {
                    songs: vec![sample_song.clone()],
                },
                "ui-warm-songs",
            ),
        ];

        for (ui_req, expected_cmd) in requests {
            let wire = serde_json::to_string(&Request::from(ui_req)).unwrap();
            let val: serde_json::Value = serde_json::from_str(&wire).unwrap();
            assert_eq!(val["cmd"], expected_cmd);
            let parsed: Request = serde_json::from_str(&wire).unwrap();
            assert!(matches!(parsed, Request::Ui(_)), "expected Request::Ui for {wire}");
        }

        // Verify optional fields default cleanly when omitted.
        let parsed: Request =
            serde_json::from_str(r#"{"cmd":"ui-play-album","id":"al1"}"#).unwrap();
        assert!(matches!(
            parsed,
            Request::Ui(UiRequest::UiPlayAlbum {
                ref id,
                start: 0,
                shuffle: false,
            }) if id == "al1"
        ));

        let responses = vec![
            (
                Response::UiQueue {
                    songs: vec![sample_song.clone()],
                    index: Some(0),
                    repeat: Repeat::All,
                    mix: Some("Air".into()),
                    position: 42.5,
                    state: PlayState::Playing,
                    volume: 80,
                    muted: false,
                },
                "ui-queue",
            ),
            (
                Response::UiHome {
                    newest: vec![sample_album.clone()],
                    recent: vec![],
                    frequent: vec![],
                    random: vec![],
                },
                "ui-home",
            ),
            (
                Response::UiArtists {
                    artists: vec![sample_artist.clone()],
                },
                "ui-artists",
            ),
            (
                Response::UiAlbums {
                    albums: vec![sample_album.clone()],
                    more: true,
                },
                "ui-albums",
            ),
            (
                Response::UiAlbum {
                    album: sample_album.clone(),
                    songs: vec![sample_song.clone()],
                },
                "ui-album",
            ),
            (
                Response::UiArtist {
                    artist: sample_artist.clone(),
                    albums: vec![sample_album.clone()],
                    about: Some("French duo.".into()),
                    top_songs: vec![sample_song.clone()],
                },
                "ui-artist",
            ),
            (
                Response::UiPlaylists {
                    playlists: vec![sample_playlist],
                },
                "ui-playlists",
            ),
            (
                Response::UiSongs {
                    songs: vec![sample_song.clone()],
                },
                "ui-songs",
            ),
            (
                Response::UiFound(Found {
                    artists: vec![sample_artist],
                    albums: vec![sample_album],
                    songs: vec![sample_song],
                }),
                "ui-found",
            ),
            (
                Response::UiStations {
                    stations: vec![sample_station],
                },
                "ui-stations",
            ),
            (
                Response::UiCover {
                    id: "al-1".into(),
                    path: Some(PathBuf::from("/tmp/al-1.jpg")),
                },
                "ui-cover",
            ),
            (
                Response::UiProviders {
                    providers: vec![ProviderDescriptor {
                        id: "subsonic".into(),
                        name: "Subsonic / Navidrome".into(),
                        auth: crate::backend::AuthKind::Credentials,
                        capabilities: BackendCapabilities::all(),
                    }],
                    active: Some("subsonic".into()),
                    profiles: vec![ProfileSummary {
                        id: "subsonic:alice@https://music.example".into(),
                        provider: "subsonic".into(),
                        label: "alice@music.example".into(),
                        detail: "https://music.example".into(),
                        paths: Vec::new(),
                    }],
                    active_profile: Some("subsonic:alice@https://music.example".into()),
                    browsers: vec![BrowserOption {
                        id: "firefox".into(),
                        name: "Firefox".into(),
                    }],
                    omni_mode: false,
                    omni_excluded: Vec::new(),
                },
                "ui-providers",
            ),
        ];

        for (resp, expected_type) in responses {
            let wire = serde_json::to_string(&resp).unwrap();
            let val: serde_json::Value = serde_json::from_str(&wire).unwrap();
            assert_eq!(val["type"], expected_type);
            let round_tripped: Response = serde_json::from_str(&wire).unwrap();
            let val2 = serde_json::to_value(&round_tripped).unwrap();
            assert_eq!(val, val2);
        }
    }

    #[test]
    fn ui_search_deserializes_legacy_and_paginated_requests() {
        let legacy: Request =
            serde_json::from_str(r#"{"cmd":"ui-search","query":"jazz"}"#).unwrap();
        assert!(matches!(
            legacy,
            Request::Ui(UiRequest::UiSearch {
                ref query,
                artist_offset: 0,
                album_offset: 0,
                song_offset: 0,
                artist_count: None,
                album_count: None,
                song_count: None,
                source: None,
            }) if query == "jazz"
        ));

        let paginated: Request = serde_json::from_str(
            r#"{"cmd":"ui-search","query":"jazz","album_offset":48,"song_offset":100,"album_count":48,"song_count":100}"#,
        )
        .unwrap();
        assert!(matches!(
            paginated,
            Request::Ui(UiRequest::UiSearch {
                ref query,
                artist_offset: 0,
                album_offset: 48,
                song_offset: 100,
                artist_count: None,
                album_count: Some(48),
                song_count: Some(100),
                source: None,
            }) if query == "jazz"
        ));
    }

    #[test]
    fn ui_enqueue_toggle_mix_and_login_defaults_round_trip() {
        let enqueue_songs: Request = serde_json::from_str(&format!(
            r#"{{"cmd":"ui-enqueue-songs","songs":[{}]}}"#,
            serde_json::to_string(&song("s1", 120)).unwrap()
        ))
        .unwrap();
        assert!(matches!(
            enqueue_songs,
            Request::Ui(UiRequest::UiEnqueueSongs { ref songs, next: false })
                if songs.len() == 1 && songs[0].id == "s1"
        ));

        let enqueue_album: Request =
            serde_json::from_str(r#"{"cmd":"ui-enqueue-album","id":"al1"}"#).unwrap();
        assert!(matches!(
            enqueue_album,
            Request::Ui(UiRequest::UiEnqueueAlbum { ref id, next: false }) if id == "al1"
        ));

        let enqueue_playlist: Request =
            serde_json::from_str(r#"{"cmd":"ui-enqueue-playlist","id":"pl1","next":true}"#)
                .unwrap();
        assert!(matches!(
            enqueue_playlist,
            Request::Ui(UiRequest::UiEnqueuePlaylist { ref id, next: true }) if id == "pl1"
        ));

        let toggle_mix: Request = serde_json::from_str(r#"{"cmd":"ui-toggle-mix"}"#).unwrap();
        assert!(matches!(toggle_mix, Request::Ui(UiRequest::UiToggleMix)));

        let login_default: Request = serde_json::from_str(
            r#"{"cmd":"ui-login","url":"https://music.example","username":"alice","password":"pw"}"#,
        )
        .unwrap();
        assert!(matches!(
            login_default,
            Request::Ui(UiRequest::UiLogin {
                provider: None,
                ref url,
                ref paths,
                ref username,
                ref password,
                remember: true,
                browser: None,
            }) if url == "https://music.example" && paths.is_empty() && username == "alice" && password == "pw"
        ));

        let login_explicit: Request = serde_json::from_str(
            r#"{"cmd":"ui-login","provider":"subsonic","url":"https://music.example","username":"alice","password":"pw","remember":false}"#,
        )
        .unwrap();
        assert!(matches!(
            login_explicit,
            Request::Ui(UiRequest::UiLogin {
                provider: Some(ref p),
                ref paths,
                remember: false,
                ..
            }) if p == "subsonic" && paths.is_empty()
        ));

        let login_multi_paths: Request = serde_json::from_str(
            r#"{"cmd":"ui-login","provider":"local","url":"","paths":["/a","/b"],"username":"","password":"","remember":true}"#,
        )
        .unwrap();
        assert!(matches!(
            login_multi_paths,
            Request::Ui(UiRequest::UiLogin {
                provider: Some(ref p),
                ref url,
                ref paths,
                remember: true,
                browser: None,
                ..
            }) if p == "local" && url.is_empty() && paths == &["/a".to_owned(), "/b".to_owned()]
        ));

        let login_browser: Request = serde_json::from_str(
            r#"{"cmd":"ui-login","provider":"ytmusic","url":"","username":"","password":"","browser":"chrome","remember":true}"#,
        )
        .unwrap();
        assert!(matches!(
            login_browser,
            Request::Ui(UiRequest::UiLogin {
                provider: Some(ref p),
                browser: Some(ref b),
                remember: true,
                ..
            }) if p == "ytmusic" && b == "chrome"
        ));
    }

    #[test]
    fn status_mix_loading_and_authenticated_serde_and_differs() {
        // Legacy Status JSON without mix_loading/authenticated/provider/capabilities defaults cleanly.
        let legacy = r#"{
            "state": "stopped",
            "song": null,
            "radio": null,
            "position": 0.0,
            "duration": 0,
            "volume": 80,
            "muted": false,
            "repeat": "off",
            "index": null,
            "length": 0,
            "mix": null,
            "cover": null
        }"#;
        let parsed: Status = serde_json::from_str(legacy).unwrap();
        assert!(!parsed.mix_loading);
        assert!(parsed.authenticated);
        assert_eq!(parsed.provider, None);
        assert_eq!(parsed.capabilities, BackendCapabilities::all());

        // Explicit false/true round-trip and trigger differs().
        let mut unauth = parsed.clone();
        unauth.authenticated = false;
        assert!(parsed.differs(&unauth));
        let wire = serde_json::to_string(&unauth).unwrap();
        let back: Status = serde_json::from_str(&wire).unwrap();
        assert!(!back.authenticated);
        assert!(!back.mix_loading);

        let mut loading = parsed.clone();
        loading.mix_loading = true;
        assert!(parsed.differs(&loading));
        let wire = serde_json::to_string(&loading).unwrap();
        let back: Status = serde_json::from_str(&wire).unwrap();
        assert!(back.mix_loading);
        assert!(back.authenticated);

        // Provider and capability changes trigger differs() and survive serde round-trips.
        let mut custom = parsed.clone();
        custom.provider = Some("spotify".into());
        assert!(parsed.differs(&custom));
        let wire = serde_json::to_string(&custom).unwrap();
        let back: Status = serde_json::from_str(&wire).unwrap();
        assert_eq!(back.provider.as_deref(), Some("spotify"));
        assert_eq!(back.capabilities, BackendCapabilities::all());

        let mut restricted = custom.clone();
        restricted.capabilities.radio = false;
        restricted.capabilities.scrobble = false;
        assert!(custom.differs(&restricted));
        let wire = serde_json::to_string(&restricted).unwrap();
        let back: Status = serde_json::from_str(&wire).unwrap();
        assert!(!back.capabilities.radio);
        assert!(!back.capabilities.scrobble);
        assert!(back.capabilities.search);

        // `profile_id` defaults to None on legacy JSON, triggers differs(), and round-trips.
        assert_eq!(parsed.profile_id, None);
        let mut with_profile = parsed.clone();
        with_profile.profile_id = Some("local:deadbeef".into());
        assert!(parsed.differs(&with_profile));
        let wire = serde_json::to_string(&with_profile).unwrap();
        let back: Status = serde_json::from_str(&wire).unwrap();
        assert_eq!(back.profile_id.as_deref(), Some("local:deadbeef"));

        // `error` defaults to None on legacy JSON, triggers differs(), and round-trips.
        assert_eq!(parsed.error, None);
        let mut with_error = parsed.clone();
        with_error.error = Some("couldn't play track: 403 Forbidden".into());
        assert!(parsed.differs(&with_error));
        let wire = serde_json::to_string(&with_error).unwrap();
        let back: Status = serde_json::from_str(&wire).unwrap();
        assert_eq!(
            back.error.as_deref(),
            Some("couldn't play track: 403 Forbidden")
        );
    }

    #[test]
    fn ui_profile_requests_and_providers_backwards_compat() {
        let switch: Request = serde_json::from_str(
            r#"{"cmd":"ui-switch-profile","id":"subsonic:alice@https://music.example"}"#,
        )
        .unwrap();
        assert!(matches!(
            switch,
            Request::Ui(UiRequest::UiSwitchProfile { ref id })
                if id == "subsonic:alice@https://music.example"
        ));

        let forget: Request =
            serde_json::from_str(r#"{"cmd":"ui-forget-profile","id":"radio:default"}"#).unwrap();
        assert!(matches!(
            forget,
            Request::Ui(UiRequest::UiForgetProfile { ref id }) if id == "radio:default"
        ));

        // Legacy UiProviders payload without `profiles`, `active_profile`, or `browsers` defaults cleanly.
        let legacy: Response =
            serde_json::from_str(r#"{"type":"ui-providers","providers":[],"active":"subsonic"}"#)
                .unwrap();
        assert!(matches!(
            legacy,
            Response::UiProviders {
                ref providers,
                active: Some(ref active),
                ref profiles,
                active_profile: None,
                ref browsers,
                omni_mode: false,
                ref omni_excluded,
            } if providers.is_empty() && active == "subsonic" && profiles.is_empty() && browsers.is_empty() && omni_excluded.is_empty()
        ));

        // Modern UiProviders with local profile `paths` omits empty `paths` on non-local profiles.
        let modern = Response::UiProviders {
            providers: Vec::new(),
            active: Some("local".into()),
            profiles: vec![
                ProfileSummary {
                    id: "local:a1b2c3d4".into(),
                    provider: "local".into(),
                    label: "~/Music (+1)".into(),
                    detail: "~/Music, /mnt/flac".into(),
                    paths: vec!["/home/alice/Music".into(), "/mnt/flac".into()],
                },
                ProfileSummary {
                    id: "radio:default".into(),
                    provider: "radio".into(),
                    label: "Radio Browser".into(),
                    detail: "40,000+ live stations".into(),
                    paths: Vec::new(),
                },
            ],
            active_profile: Some("local:a1b2c3d4".into()),
            browsers: vec![
                BrowserOption {
                    id: "chrome".into(),
                    name: "Chrome".into(),
                },
                BrowserOption {
                    id: "firefox".into(),
                    name: "Firefox".into(),
                },
            ],
            omni_mode: false,
            omni_excluded: Vec::new(),
        };
        let val = serde_json::to_value(&modern).unwrap();
        assert_eq!(val["type"], "ui-providers");
        assert_eq!(val["active_profile"], "local:a1b2c3d4");
        assert_eq!(val["profiles"][0]["paths"].as_array().unwrap().len(), 2);
        assert!(val["profiles"][1].get("paths").is_none());
        assert_eq!(val["browsers"].as_array().unwrap().len(), 2);
        let decoded: Response = serde_json::from_value(val).unwrap();
        let Response::UiProviders {
            profiles,
            active_profile,
            browsers,
            ..
        } = decoded
        else {
            panic!("expected UiProviders");
        };
        assert_eq!(active_profile.as_deref(), Some("local:a1b2c3d4"));
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[1].paths, Vec::<String>::new());
        assert_eq!(
            browsers,
            vec![
                BrowserOption {
                    id: "chrome".into(),
                    name: "Chrome".into(),
                },
                BrowserOption {
                    id: "firefox".into(),
                    name: "Firefox".into(),
                },
            ]
        );
    }

    #[test]
    fn ui_meter_request_and_response_round_trip() {
        let req_wire = serde_json::to_string(&Request::from(UiRequest::UiMeter)).unwrap();
        let req_val: serde_json::Value = serde_json::from_str(&req_wire).unwrap();
        assert_eq!(req_val["cmd"], "ui-meter");
        let req_parsed: Request = serde_json::from_str(&req_wire).unwrap();
        assert!(matches!(req_parsed, Request::Ui(UiRequest::UiMeter)));

        let resp = Response::UiMeter {
            left: 192,
            right: 164,
            bands: [10, 42, 128, 220, 180, 95, 48, 16],
        };
        let resp_wire = serde_json::to_string(&resp).unwrap();
        let resp_val: serde_json::Value = serde_json::from_str(&resp_wire).unwrap();
        assert_eq!(resp_val["type"], "ui-meter");
        let resp_parsed: Response = serde_json::from_str(&resp_wire).unwrap();
        assert!(matches!(
            resp_parsed,
            Response::UiMeter {
                left: 192,
                right: 164,
                bands: [10, 42, 128, 220, 180, 95, 48, 16],
            }
        ));
    }

    #[test]
    fn ui_warm_songs_and_warm_prefetch_capability_serde_compat() {
        let s1 = song("vid-1", 180);
        let s2 = song("vid-2", 210);
        let req = Request::from(UiRequest::UiWarmSongs {
            songs: vec![s1, s2],
        });
        let wire = serde_json::to_string(&req).unwrap();
        let val: serde_json::Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(val["cmd"], "ui-warm-songs");
        assert_eq!(val["songs"].as_array().unwrap().len(), 2);

        let parsed: Request = serde_json::from_str(&wire).unwrap();
        assert!(matches!(
            parsed,
            Request::Ui(UiRequest::UiWarmSongs { ref songs })
                if songs.len() == 2 && songs[0].id == "vid-1" && songs[1].id == "vid-2"
        ));

        // Legacy BackendCapabilities JSON without `warm_prefetch` defaults to `false`.
        let legacy_caps: BackendCapabilities = serde_json::from_str(
            r#"{
                "browse_home": true,
                "browse_artists": true,
                "browse_albums": true,
                "playlists": true,
                "starred": true,
                "radio": false,
                "search": true,
                "similar_mix": true,
                "scrobble": false
            }"#,
        )
        .unwrap();
        assert!(!legacy_caps.warm_prefetch);
        assert!(!BackendCapabilities::default().warm_prefetch);
        assert!(!BackendCapabilities::all().warm_prefetch);
        assert!(!BackendCapabilities::none().warm_prefetch);

        // Explicit `warm_prefetch: true` round-trips and triggers Status::differs().
        let mut status_a = Status::default();
        let mut status_b = Status::default();
        status_b.capabilities.warm_prefetch = true;
        assert!(status_a.differs(&status_b));
        let wire = serde_json::to_string(&status_b).unwrap();
        let decoded: Status = serde_json::from_str(&wire).unwrap();
        assert!(decoded.capabilities.warm_prefetch);
        status_a.capabilities.warm_prefetch = true;
        assert!(!status_a.differs(&decoded));
    }

    #[test]
    fn omni_wire_protocol_fields_and_backwards_compat_round_trip() {
        // Legacy UiHome without `source` deserializes cleanly; serializing `source: None` omits `source`.
        let home_legacy: Request = serde_json::from_str(r#"{"cmd":"ui-home"}"#).unwrap();
        assert!(matches!(
            home_legacy,
            Request::Ui(UiRequest::UiHome { source: None })
        ));
        let home_wire = serde_json::to_value(Request::from(UiRequest::UiHome { source: None })).unwrap();
        assert_eq!(home_wire, serde_json::json!({"cmd": "ui-home"}));

        let home_filtered = Request::from(UiRequest::UiHome {
            source: Some("subsonic:a".into()),
        });
        let home_filtered_wire = serde_json::to_string(&home_filtered).unwrap();
        let home_filtered_back: Request = serde_json::from_str(&home_filtered_wire).unwrap();
        assert!(matches!(
            home_filtered_back,
            Request::Ui(UiRequest::UiHome { source: Some(ref s) }) if s == "subsonic:a"
        ));

        // UiAlbums & UiSearch with explicit `source`.
        let albums_req: Request = serde_json::from_str(
            r#"{"cmd":"ui-albums","list":"newest","offset":0,"count":24,"source":"local:abc"}"#,
        )
        .unwrap();
        assert!(matches!(
            albums_req,
            Request::Ui(UiRequest::UiAlbums {
                list: AlbumList::Newest,
                offset: 0,
                count: 24,
                source: Some(ref s),
            }) if s == "local:abc"
        ));

        let search_req: Request = serde_json::from_str(
            r#"{"cmd":"ui-search","query":"air","source":"plex:home"}"#,
        )
        .unwrap();
        assert!(matches!(
            search_req,
            Request::Ui(UiRequest::UiSearch {
                ref query,
                source: Some(ref s),
                ..
            }) if query == "air" && s == "plex:home"
        ));

        // UiSetOmniProfile round-trip.
        let toggle = Request::from(UiRequest::UiSetOmniProfile {
            id: "radio:default".into(),
            enabled: false,
        });
        let toggle_wire = serde_json::to_string(&toggle).unwrap();
        let toggle_val: serde_json::Value = serde_json::from_str(&toggle_wire).unwrap();
        assert_eq!(toggle_val["cmd"], "ui-set-omni-profile");
        let toggle_back: Request = serde_json::from_str(&toggle_wire).unwrap();
        assert!(matches!(
            toggle_back,
            Request::Ui(UiRequest::UiSetOmniProfile {
                ref id,
                enabled: false,
            }) if id == "radio:default"
        ));

        // Status.omni_profiles omitted when empty, round-trips when populated, and triggers differs().
        let empty_status = Status::default();
        let empty_val = serde_json::to_value(&empty_status).unwrap();
        assert!(empty_val.get("omni_profiles").is_none());

        let mut omni_status = empty_status.clone();
        omni_status.omni_profiles.push(OmniProfileInfo {
            id: "subsonic:a".into(),
            provider: "subsonic".into(),
            label: "Server A".into(),
            capabilities: BackendCapabilities::all(),
        });
        assert!(empty_status.differs(&omni_status));
        let omni_wire = serde_json::to_string(&omni_status).unwrap();
        let omni_back: Status = serde_json::from_str(&omni_wire).unwrap();
        assert_eq!(omni_back.omni_profiles, omni_status.omni_profiles);
        assert!(!omni_back.differs(&omni_status));

        // Response::UiProviders omni_mode + omni_excluded round-trip.
        let prov = Response::UiProviders {
            providers: Vec::new(),
            active: Some("omni".into()),
            profiles: Vec::new(),
            active_profile: Some("omni".into()),
            browsers: Vec::new(),
            omni_mode: true,
            omni_excluded: vec!["radio:default".into()],
        };
        let prov_wire = serde_json::to_string(&prov).unwrap();
        let prov_back: Response = serde_json::from_str(&prov_wire).unwrap();
        assert!(matches!(
            prov_back,
            Response::UiProviders {
                omni_mode: true,
                ref omni_excluded,
                ..
            } if omni_excluded == &["radio:default".to_owned()]
        ));

        // ItemSource is omitted when None on Song/Album/Artist/Playlist/Station and round-trips when Some.
        let plain_song = song("s1", 100);
        assert!(serde_json::to_value(&plain_song).unwrap().get("source").is_none());
        let mut tagged_song = plain_song;
        tagged_song.source = Some(Box::new(crate::model::ItemSource {
            profile_id: "subsonic:a".into(),
            provider: "subsonic".into(),
            label: "Home".into(),
        }));
        let song_wire = serde_json::to_string(&tagged_song).unwrap();
        let song_back: Song = serde_json::from_str(&song_wire).unwrap();
        assert_eq!(song_back.source, tagged_song.source);
    }
}
