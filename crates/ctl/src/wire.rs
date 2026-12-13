//! Blocking Unix-socket JSON-lines wire client for `velplayd`.
//!
//! Wire types mirror `velplay_core::control` verbatim without pulling in
//! `velplay-core`, `tokio`, `reqwest`, `rodio`, `zbus`, or GUI crates.

use anyhow::{Result, bail};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default read timeout for a single request, which may involve the Subsonic server.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// Where the running daemon listens (`$XDG_RUNTIME_DIR/velplay.sock`,
/// falling back to `$TMPDIR/velplay-$USER.sock`).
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

fn deserialize_starred<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = bool;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a boolean, null, or timestamp string")
        }
        fn visit_bool<E>(self, v: bool) -> std::result::Result<bool, E> {
            Ok(v)
        }
        fn visit_str<E>(self, _v: &str) -> std::result::Result<bool, E> {
            Ok(true)
        }
        fn visit_none<E>(self) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_unit<E>(self) -> std::result::Result<bool, E> {
            Ok(false)
        }
    }
    deserializer.deserialize_any(Visitor)
}

// ── wire protocol ────────────────────────────────────────────────────────────

/// Wire-compatible JSON-lines request (`{"cmd": "..."}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Request {
    Status,
    Watch,
    Show,
    Hide,
    Quit,
    Queue,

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
    Mute {
        #[serde(default)]
        on: Option<bool>,
    },
    Repeat {
        #[serde(default)]
        mode: Option<Repeat>,
    },
    Shuffle,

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
        #[serde(default)]
        next: bool,
    },
    Mix {
        #[serde(default)]
        seed: Option<Target>,
    },
    Radio {
        station: String,
    },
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

/// Something in the library, found by searching for `query`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl Repeat {
    pub fn as_str(self) -> &'static str {
        match self {
            Repeat::Off => "off",
            Repeat::All => "all",
            Repeat::One => "one",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Repeat::Off => "repeat off",
            Repeat::All => "repeat all",
            Repeat::One => "repeat one",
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
    Loading,
}

impl PlayState {
    pub fn as_str(self) -> &'static str {
        match self {
            PlayState::Playing => "playing",
            PlayState::Paused => "paused",
            PlayState::Stopped => "stopped",
            PlayState::Loading => "loading",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            PlayState::Playing => "\u{25b6}",
            PlayState::Paused => "\u{23f8}",
            PlayState::Stopped => "\u{25a0}",
            PlayState::Loading => "\u{2026}",
        }
    }
}

/// Identifies which saved profile/provider owns a catalog item when running
/// under All Providers (`omni`) mode.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemSource {
    pub profile_id: String,
    pub provider: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artist {
    pub id: String,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Album {
    pub id: String,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Song {
    pub id: String,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub song_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Station {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub stream_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    #[serde(
        default,
        rename(deserialize = "artist", serialize = "artists"),
        alias = "artists"
    )]
    pub artists: Vec<Artist>,
    #[serde(
        default,
        rename(deserialize = "album", serialize = "albums"),
        alias = "albums"
    )]
    pub albums: Vec<Album>,
    #[serde(
        default,
        rename(deserialize = "song", serialize = "songs"),
        alias = "songs"
    )]
    pub songs: Vec<Song>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Radio {
    pub station: String,
    #[serde(default)]
    pub title: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Feature flags advertised by the active music backend.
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
}

/// Summary of an active child profile participating in an All Providers (`omni`)
/// session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmniProfileInfo {
    pub id: String,
    pub provider: String,
    pub label: String,
    pub capabilities: BackendCapabilities,
}

/// What's playing, and how.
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

/// Wire-compatible JSON-lines response (`{"type": "..."}`), preserving unknown
/// or UI-only response variants losslessly as `Response::Other`.
#[derive(Debug, Clone, PartialEq)]
pub enum Response {
    Ok { message: Option<String> },
    Error { message: String },
    Status(Box<Status>),
    Queue(Queue),
    Found(Found),
    Playlists { playlists: Vec<Playlist> },
    Stations { stations: Vec<Station> },
    Other(serde_json::Value),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum TaggedResponse {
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
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum TaggedResponseRef<'a> {
    Ok { message: &'a Option<String> },
    Error { message: &'a str },
    Status(&'a Status),
    Queue(&'a Queue),
    Found(&'a Found),
    Playlists { playlists: &'a [Playlist] },
    Stations { stations: &'a [Station] },
}

impl Serialize for Response {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Response::Ok { message } => TaggedResponseRef::Ok { message }.serialize(serializer),
            Response::Error { message } => TaggedResponseRef::Error { message }.serialize(serializer),
            Response::Status(status) => TaggedResponseRef::Status(status).serialize(serializer),
            Response::Queue(queue) => TaggedResponseRef::Queue(queue).serialize(serializer),
            Response::Found(found) => TaggedResponseRef::Found(found).serialize(serializer),
            Response::Playlists { playlists } => {
                TaggedResponseRef::Playlists { playlists }.serialize(serializer)
            }
            Response::Stations { stations } => {
                TaggedResponseRef::Stations { stations }.serialize(serializer)
            }
            Response::Other(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Response {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let kind = value.get("type").and_then(serde_json::Value::as_str);
        match kind {
            Some("ok" | "error" | "status" | "queue" | "found" | "playlists" | "stations") => {
                let tagged: TaggedResponse =
                    serde_json::from_value(value).map_err(serde::de::Error::custom)?;
                Ok(match tagged {
                    TaggedResponse::Ok { message } => Response::Ok { message },
                    TaggedResponse::Error { message } => Response::Error { message },
                    TaggedResponse::Status(status) => Response::Status(status),
                    TaggedResponse::Queue(queue) => Response::Queue(queue),
                    TaggedResponse::Found(found) => Response::Found(found),
                    TaggedResponse::Playlists { playlists } => Response::Playlists { playlists },
                    TaggedResponse::Stations { stations } => Response::Stations { stations },
                })
            }
            _ => Ok(Response::Other(value)),
        }
    }
}

// ── blocking Unix socket client ──────────────────────────────────────────────

/// A blocking connection to the running `velplayd` control socket.
pub struct Conn {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

const MAX_IPC_LINE_BYTES: usize = 16 * 1024 * 1024;

fn read_bounded_line(reader: &mut impl BufRead, max_bytes: usize) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut limited = reader.take(max_bytes as u64 + 1);
    let n = limited.read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("IPC line exceeded {max_bytes} bytes"),
        ));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

impl Conn {
    pub fn connect() -> std::io::Result<Self> {
        Self::connect_at(&socket_path())
    }

    pub fn connect_at(path: &Path) -> std::io::Result<Self> {
        let writer = UnixStream::connect(path)?;
        writer.set_read_timeout(Some(PATIENCE))?;
        let reader = BufReader::new(writer.try_clone()?);
        Ok(Self { reader, writer })
    }

    /// Overrides the read timeout; `None` waits forever (used by `watch`).
    pub fn patience(&self, limit: Option<Duration>) -> Result<()> {
        Ok(self.reader.get_ref().set_read_timeout(limit)?)
    }

    /// Sends one JSON-line request and reads the matching response line.
    pub fn ask(&mut self, request: &Request) -> Result<Response> {
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        self.next()
    }

    /// Reads the next JSON-line response from the daemon.
    pub fn next(&mut self) -> Result<Response> {
        match read_bounded_line(&mut self.reader, MAX_IPC_LINE_BYTES) {
            Ok(None) => bail!("velplay closed the connection"),
            Ok(Some(line)) => Ok(serde_json::from_str(&line)?),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                bail!("velplay didn't answer in time")
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Subscribes to status updates until the connection closes or `on_status` returns `Err`.
    pub fn watch(&mut self, mut on_status: impl FnMut(Status) -> Result<()>) -> Result<()> {
        self.patience(None)?;
        let mut response = self.ask(&Request::Watch);
        while let Ok(Response::Status(status)) = response {
            on_status(*status)?;
            response = self.next();
        }
        match response {
            Ok(Response::Error { message }) => bail!("{message}"),
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn request_wire_format_roundtrips() {
        let cases = vec![
            (Request::Status, serde_json::json!({"cmd": "status"})),
            (Request::Watch, serde_json::json!({"cmd": "watch"})),
            (Request::Show, serde_json::json!({"cmd": "show"})),
            (Request::Hide, serde_json::json!({"cmd": "hide"})),
            (Request::Quit, serde_json::json!({"cmd": "quit"})),
            (Request::Queue, serde_json::json!({"cmd": "queue"})),
            (
                Request::Play { target: None },
                serde_json::json!({"cmd": "play", "target": null}),
            ),
            (
                Request::Add {
                    target: Target {
                        kind: Kind::Album,
                        query: "moon safari".into(),
                    },
                    next: true,
                },
                serde_json::json!({
                    "cmd": "add",
                    "target": {"kind": "album", "query": "moon safari"},
                    "next": true
                }),
            ),
            (
                Request::Seek {
                    secs: -10.0,
                    relative: true,
                },
                serde_json::json!({"cmd": "seek", "secs": -10.0, "relative": true}),
            ),
            (
                Request::Volume {
                    percent: 60,
                    relative: false,
                },
                serde_json::json!({"cmd": "volume", "percent": 60, "relative": false}),
            ),
            (
                Request::Mute { on: Some(true) },
                serde_json::json!({"cmd": "mute", "on": true}),
            ),
            (
                Request::Repeat {
                    mode: Some(Repeat::One),
                },
                serde_json::json!({"cmd": "repeat", "mode": "one"}),
            ),
            (
                Request::Move { from: 0, to: 3 },
                serde_json::json!({"cmd": "move", "from": 0, "to": 3}),
            ),
            (
                Request::Star {
                    target: None,
                    on: false,
                },
                serde_json::json!({"cmd": "star", "target": null, "on": false}),
            ),
            (
                Request::Radio {
                    station: "FIP".into(),
                },
                serde_json::json!({"cmd": "radio", "station": "FIP"}),
            ),
            (
                Request::Search {
                    query: "air".into(),
                },
                serde_json::json!({"cmd": "search", "query": "air"}),
            ),
            (Request::Playlists, serde_json::json!({"cmd": "playlists"})),
            (Request::Stations, serde_json::json!({"cmd": "stations"})),
        ];
        for (req, expected) in cases {
            let val = serde_json::to_value(&req).unwrap();
            assert_eq!(val, expected);
            let parsed: Request = serde_json::from_value(val).unwrap();
            assert_eq!(parsed, req);
        }
    }

    #[test]
    fn response_wire_format_and_unknown_fallback() {
        let ok: Response = serde_json::from_str(r#"{"type":"ok","message":"paused"}"#).unwrap();
        assert_eq!(
            ok,
            Response::Ok {
                message: Some("paused".into())
            }
        );
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            serde_json::json!({"type": "ok", "message": "paused"})
        );

        let err: Response = serde_json::from_str(r#"{"type":"error","message":"boom"}"#).unwrap();
        assert_eq!(
            err,
            Response::Error {
                message: "boom".into()
            }
        );

        let status_json = serde_json::json!({
            "type": "status",
            "state": "playing",
            "song": {
                "id": "s1",
                "title": "Sexy Boy",
                "artist": "Air",
                "album": "Moon Safari",
                "duration": 298,
                "starred": true
            },
            "radio": null,
            "position": 61.4,
            "duration": 298,
            "volume": 80,
            "muted": false,
            "repeat": "all",
            "index": 0,
            "length": 10,
            "mix": "Air",
            "cover": "/tmp/cover.jpg"
        });
        let resp: Response = serde_json::from_value(status_json).unwrap();
        let Response::Status(st) = &resp else {
            panic!("expected status");
        };
        assert_eq!(st.state, PlayState::Playing);
        assert_eq!(st.song.as_ref().unwrap().title, "Sexy Boy");
        assert_eq!(st.repeat, Repeat::All);
        assert_eq!(st.mix.as_deref(), Some("Air"));
        let roundtrip: Response =
            serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert_eq!(roundtrip, resp);

        // Unknown / UI-only variant preserved losslessly
        let unknown_json = r#"{"type":"ui-cover","id":"c1","path":"/tmp/x.jpg"}"#;
        let unknown: Response = serde_json::from_str(unknown_json).unwrap();
        assert!(matches!(unknown, Response::Other(_)));
        assert_eq!(
            serde_json::to_value(&unknown).unwrap(),
            serde_json::json!({"type": "ui-cover", "id": "c1", "path": "/tmp/x.jpg"})
        );
    }

    #[test]
    fn found_accepts_singular_and_plural_keys() {
        let plural: Response = serde_json::from_value(serde_json::json!({
            "type": "found",
            "artists": [{"id": "a1", "name": "Air"}],
            "albums": [{"id": "al1", "name": "Moon Safari", "artist": "Air", "year": 1998}],
            "songs": [{"id": "s1", "title": "Sexy Boy", "artist": "Air", "duration": 298}]
        }))
        .unwrap();
        let Response::Found(found) = plural else {
            panic!("expected found");
        };
        assert_eq!(found.artists.len(), 1);
        assert_eq!(found.albums.len(), 1);
        assert_eq!(found.songs.len(), 1);
    }

    #[test]
    fn conn_ask_and_watch_roundtrip_over_unix_socket() {
        let sock = std::env::temp_dir().join(format!(
            "velplay-wire-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            // 1. Handle one ask()
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let line = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)
                .unwrap()
                .unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(req, Request::Pause);
            let mut out = serde_json::to_vec(&Response::Ok {
                message: Some("paused".into()),
            })
            .unwrap();
            out.push(b'\n');
            stream.write_all(&out).unwrap();
            drop(stream);

            // 2. Handle watch() sending two statuses then closing
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let line = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)
                .unwrap()
                .unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(req, Request::Watch);
            for state in [PlayState::Playing, PlayState::Paused] {
                let resp = Response::Status(Box::new(Status {
                    state,
                    volume: 75,
                    ..Status::default()
                }));
                let mut out = serde_json::to_vec(&resp).unwrap();
                out.push(b'\n');
                stream.write_all(&out).unwrap();
            }
        });

        let mut conn = Conn::connect_at(&sock).unwrap();
        let resp = conn.ask(&Request::Pause).unwrap();
        assert_eq!(
            resp,
            Response::Ok {
                message: Some("paused".into())
            }
        );

        let mut conn = Conn::connect_at(&sock).unwrap();
        let mut seen = Vec::new();
        let _ = conn.watch(|st| {
            seen.push(st.state);
            Ok(())
        });
        assert_eq!(seen, vec![PlayState::Playing, PlayState::Paused]);

        server.join().unwrap();
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn status_roundtrips_mix_loading_and_authenticated() {
        let raw = r#"{"type":"status","state":"stopped","mix_loading":false,"authenticated":false}"#;
        let resp: Response = serde_json::from_str(raw).unwrap();
        let Response::Status(st) = &resp else {
            panic!("expected status");
        };
        assert!(!st.mix_loading);
        assert!(!st.authenticated);

        let val = serde_json::to_value(&resp).unwrap();
        assert_eq!(val["mix_loading"], serde_json::json!(false));
        assert_eq!(val["authenticated"], serde_json::json!(false));

        let roundtrip: Response = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip, resp);

        // Omitted fields fall back to mix_loading = false, authenticated = true (matching Default).
        let omitted: Response = serde_json::from_str(r#"{"type":"status"}"#).unwrap();
        let Response::Status(st_default) = omitted else {
            panic!("expected status");
        };
        assert_eq!(*st_default, Status::default());
        assert!(!st_default.mix_loading);
        assert!(st_default.authenticated);

        // Explicit mix_loading = true round-trips as well.
        let loading: Response =
            serde_json::from_str(r#"{"type":"status","mix_loading":true,"authenticated":true}"#)
                .unwrap();
        let Response::Status(st_loading) = &loading else {
            panic!("expected status");
        };
        assert!(st_loading.mix_loading);
        assert!(st_loading.authenticated);
        let loading_rt: Response =
            serde_json::from_str(&serde_json::to_string(&loading).unwrap()).unwrap();
        assert_eq!(loading_rt, loading);
    }

    #[test]
    fn status_deserializes_legacy_and_provider_capabilities_and_roundtrips() {
        // Legacy JSON without `provider` or `capabilities` defaults cleanly.
        let legacy: Response =
            serde_json::from_str(r#"{"type":"status","state":"playing","volume":70}"#).unwrap();
        let Response::Status(st_legacy) = &legacy else {
            panic!("expected status");
        };
        assert_eq!(st_legacy.state, PlayState::Playing);
        assert_eq!(st_legacy.volume, 70);
        assert_eq!(st_legacy.provider, None);
        assert_eq!(st_legacy.profile_id, None);
        assert_eq!(st_legacy.error, None);
        assert_eq!(st_legacy.capabilities, BackendCapabilities::default());
        assert!(st_legacy.capabilities.radio);
        assert!(st_legacy.capabilities.scrobble);
        assert!(!st_legacy.capabilities.warm_prefetch);

        // New JSON with `provider`, `profile_id` and partial `capabilities` fills omitted flags
        // with their defaults (`true` for browse/playback flags, `false` for `warm_prefetch`).
        let modern: Response = serde_json::from_value(serde_json::json!({
            "type": "status",
            "state": "paused",
            "provider": "Subsonic",
            "profile_id": "subsonic:alice@https://music.example",
            "capabilities": {
                "radio": false,
                "scrobble": false
            }
        }))
        .unwrap();
        let Response::Status(st_modern) = &modern else {
            panic!("expected status");
        };
        assert_eq!(st_modern.provider.as_deref(), Some("Subsonic"));
        assert_eq!(
            st_modern.profile_id.as_deref(),
            Some("subsonic:alice@https://music.example")
        );
        assert!(!st_modern.capabilities.radio);
        assert!(!st_modern.capabilities.scrobble);
        assert!(st_modern.capabilities.browse_home);
        assert!(st_modern.capabilities.browse_artists);
        assert!(st_modern.capabilities.browse_albums);
        assert!(st_modern.capabilities.playlists);
        assert!(st_modern.capabilities.starred);
        assert!(st_modern.capabilities.search);
        assert!(st_modern.capabilities.similar_mix);
        assert!(!st_modern.capabilities.warm_prefetch);

        let roundtrip: Response =
            serde_json::from_str(&serde_json::to_string(&modern).unwrap()).unwrap();
        assert_eq!(roundtrip, modern);

        // Explicit `"warm_prefetch": true` deserializes and round-trips cleanly.
        let warm: Response = serde_json::from_value(serde_json::json!({
            "type": "status",
            "state": "playing",
            "provider": "YouTube Music",
            "capabilities": {
                "warm_prefetch": true
            }
        }))
        .unwrap();
        let Response::Status(st_warm) = &warm else {
            panic!("expected status");
        };
        assert!(st_warm.capabilities.warm_prefetch);
        let warm_val = serde_json::to_value(&warm).unwrap();
        assert_eq!(warm_val["capabilities"]["warm_prefetch"], serde_json::json!(true));
        let warm_rt: Response =
            serde_json::from_str(&serde_json::to_string(&warm).unwrap()).unwrap();
        assert_eq!(warm_rt, warm);
    }

    #[test]
    fn status_roundtrips_error_field() {
        let with_err: Response = serde_json::from_value(serde_json::json!({
            "type": "status",
            "state": "stopped",
            "error": "couldn't play track: 403 Forbidden"
        }))
        .unwrap();
        let Response::Status(st) = &with_err else {
            panic!("expected status");
        };
        assert_eq!(
            st.error.as_deref(),
            Some("couldn't play track: 403 Forbidden")
        );
        let roundtrip: Response =
            serde_json::from_str(&serde_json::to_string(&with_err).unwrap()).unwrap();
        assert_eq!(roundtrip, with_err);
    }

    #[test]
    fn clock_formats_minutes_and_hours() {
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(83), "1:23");
        assert_eq!(clock(3723), "1:02:03");
    }

    #[test]
    fn omni_status_and_item_sources_roundtrip() {
        let raw = serde_json::json!({
            "type": "status",
            "state": "playing",
            "provider": "All Providers",
            "profile_id": "omni",
            "omni_profiles": [
                {
                    "id": "local:abc",
                    "provider": "local",
                    "label": "~/Music",
                    "capabilities": {
                        "radio": false,
                        "scrobble": false,
                        "warm_prefetch": false
                    }
                },
                {
                    "id": "ytmusic:guest",
                    "provider": "ytmusic",
                    "label": "YouTube Music (Guest)",
                    "capabilities": {
                        "warm_prefetch": true
                    }
                }
            ],
            "song": {
                "id": "omni:a1b2c3d4:vid1",
                "title": "Midnight City",
                "artist": "M83",
                "album": "Hurry Up",
                "duration": 243,
                "source": {
                    "profileId": "ytmusic:guest",
                    "provider": "ytmusic",
                    "label": "YouTube Music (Guest)"
                }
            }
        });
        let resp: Response = serde_json::from_value(raw).unwrap();
        let Response::Status(st) = &resp else {
            panic!("expected status");
        };
        assert_eq!(st.provider.as_deref(), Some("All Providers"));
        assert_eq!(st.profile_id.as_deref(), Some("omni"));
        assert_eq!(st.omni_profiles.len(), 2);
        assert_eq!(st.omni_profiles[0].id, "local:abc");
        assert!(!st.omni_profiles[0].capabilities.radio);
        assert!(st.omni_profiles[1].capabilities.warm_prefetch);
        let src = st.song.as_ref().unwrap().source.as_deref().unwrap();
        assert_eq!(src.profile_id, "ytmusic:guest");
        assert_eq!(src.provider, "ytmusic");

        // Serializes profileId in camelCase and roundtrips losslessly.
        let serialized = serde_json::to_value(&resp).unwrap();
        assert_eq!(serialized["song"]["source"]["profileId"], "ytmusic:guest");
        assert_eq!(serialized["omni_profiles"][0]["id"], "local:abc");
        let rt: Response = serde_json::from_value(serialized).unwrap();
        assert_eq!(rt, resp);

        // Catalog items carry optional source and omit it when None.
        let found: Response = serde_json::from_value(serde_json::json!({
            "type": "found",
            "artists": [{"id": "a1", "name": "Air", "source": {"profileId": "local:abc", "provider": "local", "label": "Local"}}],
            "albums": [{"id": "al1", "name": "Moon Safari", "artist": "Air", "source": {"profileId": "subsonic:u@h", "provider": "subsonic", "label": "Sub"}}],
            "songs": [{"id": "s1", "title": "Sexy Boy", "artist": "Air"}]
        }))
        .unwrap();
        let found_val = serde_json::to_value(&found).unwrap();
        assert_eq!(found_val["artists"][0]["source"]["provider"], "local");
        assert_eq!(found_val["albums"][0]["source"]["provider"], "subsonic");
        assert!(found_val["songs"][0].get("source").is_none());
        let found_rt: Response = serde_json::from_value(found_val).unwrap();
        assert_eq!(found_rt, found);
    }
}
