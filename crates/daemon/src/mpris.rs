//! MPRIS on the session bus, so media keys, `playerctl`, Waybar and
//! notification daemons can observe and steer `velplayd`.

use crate::ipc::{IncomingRequest, Published, Sink, ask};
use std::collections::HashMap;
use std::path::PathBuf;
use velplay_core::control::{Command, PlayState, Radio, Response, Status, WindowCommand};
use velplay_core::queue::Repeat;
use tokio::sync::watch;
use zbus::fdo;
use zbus::object_server::{InterfaceRef, SignalEmitter};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

const NAME: &str = "org.mpris.MediaPlayer2.velplay";
const PATH: &str = "/org/mpris/MediaPlayer2";
const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";

/// Serves until the bus goes away; without a session bus there's no MPRIS.
pub async fn serve(sink: Sink, status: watch::Receiver<Published>) {
    if let Err(e) = run(sink, status).await {
        eprintln!("velplayd: MPRIS is unavailable: {e}");
    }
}

async fn run(sink: Sink, mut status: watch::Receiver<Published>) -> zbus::Result<()> {
    let conn = zbus::connection::Builder::session()?
        .name(NAME)?
        .serve_at(PATH, Root { sink: sink.clone() })?
        .serve_at(
            PATH,
            Player {
                sink,
                status: status.clone(),
            },
        )?
        .build()
        .await?;
    let player: InterfaceRef<Player> = conn.object_server().interface(PATH).await?;
    let mut last = Snapshot::from_published(&status.borrow_and_update());
    while status.changed().await.is_ok() {
        let diff = {
            let borrowed = status.borrow_and_update();
            last.diff_and_update(&borrowed)
        };
        if diff.any_property() {
            announce(&player, &diff).await?;
        }
        if let Some(pos) = diff.seeked {
            player.seeked(pos).await?;
        }
    }
    Ok(())
}

/// Compact MPRIS-relevant snapshot used to diff `watch::Receiver<Published>`
/// without cloning full `Status` values on every update.
struct Snapshot {
    playback_status: &'static str,
    volume: f64,
    repeat: Repeat,
    can_seek: bool,
    can_go_next: bool,
    can_go_previous: bool,
    can_play: bool,
    seeks: u64,
    radio: Option<Radio>,
    duration: u64,
    cover: Option<PathBuf>,
    song: Option<SongMeta>,
}

#[derive(PartialEq, Eq)]
struct SongMeta {
    id: String,
    title: String,
    artist: String,
    album: String,
    track: Option<u32>,
    disc_number: Option<u32>,
}

struct Diff {
    playback_status: bool,
    metadata: bool,
    volume: bool,
    loop_status: bool,
    can_seek: bool,
    can_go_next: bool,
    can_go_previous: bool,
    can_play: bool,
    seeked: Option<i64>,
}

impl Diff {
    fn any_property(&self) -> bool {
        self.playback_status
            || self.metadata
            || self.volume
            || self.loop_status
            || self.can_seek
            || self.can_go_next
            || self.can_go_previous
            || self.can_play
    }
}

impl Snapshot {
    fn from_published(published: &Published) -> Self {
        let s = &published.status;
        Self {
            playback_status: playback_status_str(s.state),
            volume: effective_volume(s),
            repeat: s.repeat,
            can_seek: s.can_seek(),
            can_go_next: s.can_go_next(),
            can_go_previous: s.can_go_previous(),
            can_play: s.can_play(),
            seeks: published.seeks,
            radio: s.radio.clone(),
            duration: s.duration,
            cover: s.cover.clone(),
            song: song_meta(s),
        }
    }

    fn diff_and_update(&mut self, published: &Published) -> Diff {
        let s = &published.status;
        let playback_status = playback_status_str(s.state);
        let volume = effective_volume(s);
        let can_seek = s.can_seek();
        let can_go_next = s.can_go_next();
        let can_go_previous = s.can_go_previous();
        let can_play = s.can_play();
        let metadata = self.metadata_differs(s);

        let diff = Diff {
            playback_status: self.playback_status != playback_status,
            metadata,
            volume: self.volume != volume,
            loop_status: self.repeat != s.repeat,
            can_seek: self.can_seek != can_seek,
            can_go_next: self.can_go_next != can_go_next,
            can_go_previous: self.can_go_previous != can_go_previous,
            can_play: self.can_play != can_play,
            seeked: (self.seeks != published.seeks).then(|| micros(s.position)),
        };

        self.playback_status = playback_status;
        self.volume = volume;
        self.repeat = s.repeat;
        self.can_seek = can_seek;
        self.can_go_next = can_go_next;
        self.can_go_previous = can_go_previous;
        self.can_play = can_play;
        self.seeks = published.seeks;
        if metadata {
            self.radio = s.radio.clone();
            self.duration = s.duration;
            self.cover = s.cover.clone();
            self.song = song_meta(s);
        }

        diff
    }

    fn metadata_differs(&self, status: &Status) -> bool {
        self.radio != status.radio
            || self.duration != status.duration
            || self.cover != status.cover
            || match (&self.song, &status.song) {
                (Some(prev), Some(now)) => {
                    prev.id != now.id
                        || prev.title != now.title
                        || prev.artist != now.artist
                        || prev.album != now.album
                        || prev.track != now.track
                        || prev.disc_number != now.disc_number
                }
                (None, None) => false,
                _ => true,
            }
    }
}

fn song_meta(status: &Status) -> Option<SongMeta> {
    status.song.as_ref().map(|s| SongMeta {
        id: s.id.clone(),
        title: s.title.clone(),
        artist: s.artist.clone(),
        album: s.album.clone(),
        track: s.track,
        disc_number: s.disc_number,
    })
}

/// Emits PropertiesChanged only for the properties that actually changed.
async fn announce(player: &InterfaceRef<Player>, diff: &Diff) -> zbus::Result<()> {
    let emitter = player.signal_emitter();
    let iface = player.get().await;
    if diff.playback_status {
        iface.playback_status_changed(emitter).await?;
    }
    if diff.metadata {
        iface.metadata_changed(emitter).await?;
    }
    if diff.volume {
        iface.volume_changed(emitter).await?;
    }
    if diff.loop_status {
        iface.loop_status_changed(emitter).await?;
    }
    if diff.can_seek {
        iface.can_seek_changed(emitter).await?;
    }
    if diff.can_go_next {
        iface.can_go_next_changed(emitter).await?;
    }
    if diff.can_go_previous {
        iface.can_go_previous_changed(emitter).await?;
    }
    if diff.can_play {
        iface.can_play_changed(emitter).await?;
    }
    Ok(())
}

fn playback_status_str(state: PlayState) -> &'static str {
    match state {
        PlayState::Playing | PlayState::Loading => "Playing",
        PlayState::Paused => "Paused",
        PlayState::Stopped => "Stopped",
    }
}

fn effective_volume(status: &Status) -> f64 {
    if status.muted {
        0.0
    } else {
        f64::from(status.volume) / 100.0
    }
}

/// Sends a request to the daemon loop and waits until it's been handled.
async fn send(sink: &Sink, request: IncomingRequest) -> fdo::Result<()> {
    match ask(sink, request).await {
        Response::Error { message } => Err(fdo::Error::Failed(message)),
        _ => Ok(()),
    }
}

struct Root {
    sink: Sink,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    async fn raise(&self) -> fdo::Result<()> {
        send(&self.sink, IncomingRequest::Window(WindowCommand::Show)).await
    }

    async fn quit(&self) -> fdo::Result<()> {
        send(&self.sink, IncomingRequest::Window(WindowCommand::Quit)).await
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn identity(&self) -> String {
        "velplay".to_owned()
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        "velplay".to_owned()
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player {
    sink: Sink,
    status: watch::Receiver<Published>,
}

impl Player {
    fn with_status<R>(&self, f: impl FnOnce(&Status) -> R) -> R {
        f(&self.status.borrow().status)
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    async fn next(&self) -> fdo::Result<()> {
        send(&self.sink, IncomingRequest::Command(Command::Next)).await
    }

    async fn previous(&self) -> fdo::Result<()> {
        send(&self.sink, IncomingRequest::Command(Command::Prev)).await
    }

    async fn pause(&self) -> fdo::Result<()> {
        send(&self.sink, IncomingRequest::Command(Command::Pause)).await
    }

    async fn play_pause(&self) -> fdo::Result<()> {
        send(&self.sink, IncomingRequest::Command(Command::Toggle)).await
    }

    async fn stop(&self) -> fdo::Result<()> {
        send(&self.sink, IncomingRequest::Command(Command::Stop)).await
    }

    async fn play(&self) -> fdo::Result<()> {
        send(
            &self.sink,
            IncomingRequest::Command(Command::Play { target: None }),
        )
        .await
    }

    /// `offset` is in microseconds.
    async fn seek(&self, offset: i64) -> fdo::Result<()> {
        let secs = offset as f64 / 1e6;
        send(
            &self.sink,
            IncomingRequest::Command(Command::Seek {
                secs,
                relative: true,
            }),
        )
        .await
    }

    /// Ignored unless `track_id` is still the current track, as the spec asks.
    async fn set_position(&self, track_id: ObjectPath<'_>, position: i64) -> fdo::Result<()> {
        let current = self.with_status(track_path);
        if track_id.as_str() != current.as_str() || position < 0 {
            return Ok(());
        }
        let secs = position as f64 / 1e6;
        send(
            &self.sink,
            IncomingRequest::Command(Command::Seek {
                secs,
                relative: false,
            }),
        )
        .await
    }

    async fn open_uri(&self, _uri: String) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(
            "velplay plays from its server, not from URIs".to_owned(),
        ))
    }

    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.with_status(|s| playback_status_str(s.state)).to_owned()
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        self.with_status(|s| match s.repeat {
            Repeat::Off => "None",
            Repeat::One => "Track",
            Repeat::All => "Playlist",
        })
        .to_owned()
    }

    #[zbus(property)]
    async fn set_loop_status(&mut self, value: String) -> fdo::Result<()> {
        let mode = match value.as_str() {
            "None" => Repeat::Off,
            "Track" => Repeat::One,
            "Playlist" => Repeat::All,
            other => {
                return Err(fdo::Error::InvalidArgs(format!(
                    "unknown loop status {other:?}"
                )));
            }
        };
        send(
            &self.sink,
            IncomingRequest::Command(Command::Repeat { mode: Some(mode) }),
        )
        .await
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn set_rate(&mut self, _rate: f64) {}

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        self.with_status(metadata)
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.with_status(effective_volume)
    }

    #[zbus(property)]
    async fn set_volume(&mut self, volume: f64) -> fdo::Result<()> {
        let percent = (volume.clamp(0.0, 1.0) * 100.0).round() as i32;
        send(
            &self.sink,
            IncomingRequest::Command(Command::Volume {
                percent,
                relative: false,
            }),
        )
        .await
    }

    /// Microseconds. Not announced as it changes; players ask for it.
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        self.with_status(|s| micros(s.position))
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.with_status(Status::can_go_next)
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.with_status(Status::can_go_previous)
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.with_status(Status::can_play)
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.with_status(Status::can_seek)
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn can_control(&self) -> bool {
        true
    }
}

fn micros(secs: f64) -> i64 {
    (secs * 1e6) as i64
}

/// Track ids are object paths, which allow only `[A-Za-z0-9_]` per element.
fn track_path(status: &Status) -> ObjectPath<'static> {
    let path = match (&status.radio, &status.song) {
        (Some(_), _) => "/org/velplay/radio".to_owned(),
        (None, Some(song)) => {
            let id: String = song
                .id
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            format!("/org/velplay/track/t{id}")
        }
        (None, None) => NO_TRACK.to_owned(),
    };
    ObjectPath::try_from(path).unwrap_or_else(|_| ObjectPath::from_static_str_unchecked(NO_TRACK))
}

fn metadata(status: &Status) -> HashMap<String, OwnedValue> {
    let mut map = HashMap::new();
    let mut put = |key: &str, value: Value<'_>| {
        if let Ok(value) = OwnedValue::try_from(value) {
            map.insert(key.to_owned(), value);
        }
    };
    put("mpris:trackid", Value::from(track_path(status)));
    if let Some(radio) = &status.radio {
        put(
            "xesam:title",
            Value::from(radio.title.clone().unwrap_or_else(|| radio.station.clone())),
        );
        put("xesam:album", Value::from(radio.station.clone()));
    } else if let Some(song) = &status.song {
        put("xesam:title", Value::from(song.title.clone()));
        put("xesam:artist", Value::from(vec![song.artist.clone()]));
        put("xesam:album", Value::from(song.album.clone()));
        if let Some(track) = song.track {
            put("xesam:trackNumber", Value::from(track as i32));
        }
        if let Some(disc) = song.disc_number {
            put("xesam:discNumber", Value::from(disc as i32));
        }
        if song.duration > 0 {
            put("mpris:length", Value::from(micros(song.duration as f64)));
        }
        if let Some(cover) = &status.cover {
            put(
                "mpris:artUrl",
                Value::from(format!("file://{}", cover.display())),
            );
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_ids_are_valid_object_paths() {
        let song = serde_json::from_value(serde_json::json!({ "id": "al-3/x y", "title": "t" }));
        let status = Status {
            song: Some(song.unwrap()),
            ..Status::default()
        };
        assert_eq!(track_path(&status).as_str(), "/org/velplay/track/tal_3_x_y");
        assert_eq!(track_path(&Status::default()).as_str(), NO_TRACK);
        let radio = Status {
            radio: Some(Radio {
                station: "KEXP".into(),
                title: None,
            }),
            ..status
        };
        assert_eq!(track_path(&radio).as_str(), "/org/velplay/radio");
    }
}
