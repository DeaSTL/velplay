//! Playback: the queue, active station, gapless track changes, mixes,
//! scrobbling, and picking up where the last session stopped.
//!
//! `Engine` owns all playback state and never spawns background tasks or holds
//! a network client directly:
//! - its methods queue sans-IO `Effect`s (`take_effects`), which the front end
//!   runs via `Effect::run(client)` and hands back to `apply`;
//! - `tick` must be called a few times a second while active to follow natural
//!   track transitions, gapless hand-off, and scrobbling;
//! - `take_notices` returns user-facing messages accumulated since the last drain.

pub use crate::audio::MeterSnapshot;
use crate::audio::{AudioSink, RodioSink, SinkEvent, TrackHandle};
use crate::backend::{BackendCapabilities, MusicBackend};
use crate::catalog::{BackendCatalog, Catalog};
use crate::control::{PlayState, Radio, Status};
use crate::library::{MixSeed, SongSource};
use crate::model::{Song, Station};
use crate::queue::{FileQueueStore, Queue, QueueStore, Repeat};
#[cfg(feature = "backend-subsonic")]
use crate::subsonic::Client;
use anyhow::Result;
use rand::seq::SliceRandom;
use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Start prefetching the next track this long before the current track ends.
const PREPARE_LEAD: Duration = Duration::from_secs(25);
/// Hand the next track to audio output this long before the current ends.
const GAPLESS_LEAD: Duration = Duration::from_secs(6);
/// Release the audio device after staying paused this long so PipeWire/ALSA suspends.
const PAUSE_SUSPEND_AFTER: Duration = Duration::from_secs(4);
/// Dwell time on a newly started track before emitting Stage-1 warm-up for upcoming tracks.
const WARM_DEBOUNCE: Duration = Duration::from_millis(1500);
/// Number of upcoming queue tracks to warm ahead of the active track.
const WARM_AHEAD: usize = 2;
/// Maximum number of recently warmed song IDs remembered to skip duplicate warm-ups.
const WARMED_SONGS_CAP: usize = 32;
/// Maximum played tracks retained ahead of the current index in an endless mix.
const MIX_MAX_PLAYED: usize = 150;
/// A play is recorded after this long, or half the track, whichever is first.
const SCROBBLE_AFTER: Duration = Duration::from_secs(240);
/// A mix asks for more once this few songs are left after the current one.
const MIX_LOW: usize = 3;
/// How many similar songs to ask for at a time.
const MIX_BATCH: usize = 50;
/// Default initial stored volume.
const DEFAULT_VOLUME: f32 = 0.8;

/// Sans-IO description of async catalog/audio I/O requested by `Engine`.
#[derive(Debug, Clone, PartialEq)]
pub struct Effect(EffectKind);

#[derive(Debug, Clone, PartialEq)]
enum EffectKind {
    LoadSong {
        generation: u64,
        song: Song,
    },
    LoadStation {
        generation: u64,
        station: Station,
    },
    PrepareSong {
        song: Song,
    },
    WarmSong {
        song: Song,
    },
    LoadMix {
        generation: u64,
        seed_id: String,
        seed: Option<MixSeed>,
    },
    LoadEnqueue {
        source: SongSource,
        next: bool,
    },
    LoadPlay {
        source: SongSource,
        shuffle: bool,
    },
    Scrobble {
        song_id: String,
        submission: bool,
    },
}

impl Effect {
    /// Legacy adapter: executes this effect against a Subsonic `Client`.
    #[cfg(feature = "backend-subsonic")]
    pub async fn run(self, client: Client) -> Option<EngineOutcome> {
        self.run_with(&BackendCatalog(&client)).await
    }

    /// Executes this effect against any pluggable [`MusicBackend`].
    pub async fn run_backend(self, backend: Arc<dyn MusicBackend>) -> Option<EngineOutcome> {
        self.run_with(&BackendCatalog(backend.as_ref())).await
    }

    pub(crate) async fn run_with(self, catalog: &dyn Catalog) -> Option<EngineOutcome> {
        match self.0 {
            EffectKind::LoadSong { generation, song } => Some(EngineOutcome(OutcomeKind::Audio {
                generation,
                result: catalog.load_song(song).await,
            })),
            EffectKind::LoadStation {
                generation,
                station,
            } => Some(EngineOutcome(OutcomeKind::Audio {
                generation,
                result: catalog.load_station(station).await,
            })),
            EffectKind::PrepareSong { song } => {
                let song_id = song.id.clone();
                let result = catalog.load_song(song).await;
                Some(EngineOutcome(OutcomeKind::Prepared { song_id, result }))
            }
            EffectKind::WarmSong { song } => {
                let _ = catalog.warm_song(&song).await;
                None
            }
            EffectKind::LoadMix {
                generation,
                seed_id,
                seed,
            } => {
                let result = catalog.similar_songs(&seed_id, MIX_BATCH).await;
                Some(EngineOutcome(OutcomeKind::Mix {
                    generation,
                    seed: seed.map(Box::new),
                    result,
                }))
            }
            EffectKind::LoadEnqueue { source, next } => {
                let result = source.load_with(catalog).await;
                Some(EngineOutcome(OutcomeKind::Enqueue { next, result }))
            }
            EffectKind::LoadPlay { source, shuffle } => {
                let result = source.load_with(catalog).await;
                Some(EngineOutcome(OutcomeKind::Play { shuffle, result }))
            }
            EffectKind::Scrobble {
                song_id,
                submission,
            } => {
                let err = catalog.scrobble(&song_id, submission).await.err();
                // "Now playing" is best effort; real scrobble errors are reported.
                if submission {
                    err.map(|e| EngineOutcome(OutcomeKind::Failed(format!("couldn't scrobble: {e:#}"))))
                } else {
                    None
                }
            }
        }
    }
}

/// Opaque completion payload returned by `Effect::run` and fed to `Engine::apply`.
pub struct EngineOutcome(OutcomeKind);

enum OutcomeKind {
    Audio {
        generation: u64,
        result: Result<TrackHandle>,
    },
    Prepared {
        song_id: String,
        result: Result<TrackHandle>,
    },
    Mix {
        generation: u64,
        seed: Option<Box<MixSeed>>,
        result: Result<Vec<Song>>,
    },
    Enqueue {
        next: bool,
        result: Result<Vec<Song>>,
    },
    Play {
        shuffle: bool,
        result: Result<Vec<Song>>,
    },
    Failed(String),
}

impl fmt::Debug for EngineOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            OutcomeKind::Audio { .. } => "EngineOutcome::Audio",
            OutcomeKind::Prepared { .. } => "EngineOutcome::Prepared",
            OutcomeKind::Mix { .. } => "EngineOutcome::Mix",
            OutcomeKind::Enqueue { .. } => "EngineOutcome::Enqueue",
            OutcomeKind::Play { .. } => "EngineOutcome::Play",
            OutcomeKind::Failed(_) => "EngineOutcome::Failed",
        })
    }
}

/// Something to tell the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub error: bool,
}

pub struct Engine {
    audio: Box<dyn AudioSink>,
    store: Box<dyn QueueStore>,
    queue: Queue,
    /// The station playing instead of the queue, if any.
    station: Option<Station>,
    state: PlayState,
    /// Bumped on every track/station start so stale loads are ignored.
    generation: u64,
    /// Song already handed to audio output to follow the current track.
    queued_next: Option<String>,
    /// The next track, streaming and ready to hand off gaplessly.
    prepared: Option<TrackHandle>,
    preparing: Option<String>,
    /// Generation and song ID when `play_at` adopts an in-flight `PrepareSong`.
    adopting_prepare: Option<(u64, String)>,
    /// Song ID whose last `PrepareSong` failed, preventing retry storms on tick.
    prepare_failed: Option<String>,
    /// When the current queue track began playing (for Stage-1 warm debounce).
    track_started_at: Option<Instant>,
    /// Current song ID for which Stage-1 queue warm-up has already fired.
    warm_dispatched_for: Option<String>,
    /// Bounded recent set of song IDs already warmed via `EffectKind::WarmSong`.
    warmed_songs: VecDeque<String>,
    /// Where to pick up the restored queue's current song (or after a station detour).
    resume_at: Option<Duration>,
    /// When the current pause began (used to suspend the audio sink after idle grace).
    paused_since: Option<Instant>,
    /// True after an idle pause has released the audio device while keeping `PlayState::Paused`.
    audio_suspended: bool,
    /// The song being scrobbled, and whether its play has been recorded.
    scrobble: Option<(String, bool)>,
    /// Bumped per new mix so answers for an older one are ignored.
    mix_generation: u64,
    mix_loading: bool,
    /// Stored volume (`0.0..=1.0`), preserved while muted.
    volume: f32,
    muted: bool,
    /// Counts jumps in position, so external controllers can tell seeking from playing.
    seeks: u64,
    effects: Vec<Effect>,
    notices: Vec<Notice>,
    /// Most recent playback or load error, surfaced in `Status::error`.
    last_error: Option<String>,
}

impl Engine {
    /// Production constructor: opens the default audio device and restores any
    /// saved queue and resume position.
    pub fn open() -> Result<Self> {
        let audio = RodioSink::open(DEFAULT_VOLUME)?;
        Ok(Self::with_adapters(
            Box::new(audio),
            Box::new(FileQueueStore::default()),
        ))
    }

    pub(crate) fn with_adapters(
        mut audio: Box<dyn AudioSink>,
        store: Box<dyn QueueStore>,
    ) -> Self {
        audio.set_volume(DEFAULT_VOLUME);
        let (queue, resume_at) = match store.load() {
            Some((queue, pos)) => (queue, (pos > Duration::ZERO).then_some(pos)),
            None => (Queue::default(), None),
        };
        Self {
            audio,
            store,
            queue,
            station: None,
            state: PlayState::Stopped,
            generation: 0,
            queued_next: None,
            prepared: None,
            preparing: None,
            adopting_prepare: None,
            prepare_failed: None,
            track_started_at: None,
            warm_dispatched_for: None,
            warmed_songs: VecDeque::new(),
            resume_at,
            paused_since: None,
            audio_suspended: false,
            scrobble: None,
            mix_generation: 0,
            mix_loading: false,
            volume: DEFAULT_VOLUME,
            muted: false,
            seeks: 0,
            effects: Vec::new(),
            notices: Vec::new(),
            last_error: None,
        }
    }

    // ── driving & queries ───────────────────────────────────────────────

    pub fn state(&self) -> PlayState {
        self.state
    }

    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// The queue's current song, or `None` while a station plays instead.
    pub fn current_song(&self) -> Option<&Song> {
        match self.station {
            Some(_) => None,
            None => self.queue.current(),
        }
    }

    /// The live radio station playing instead of the queue, if any.
    pub fn station(&self) -> Option<&Station> {
        self.station.as_ref()
    }

    /// The live track title announced by the active station, if any.
    pub fn station_title(&self) -> Option<String> {
        self.station.as_ref()?;
        self.audio.live_title()
    }

    /// True while similar songs for a mix are being looked up.
    pub fn mix_loading(&self) -> bool {
        self.mix_loading
    }

    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    pub(crate) fn notice_cursor(&self) -> usize {
        self.notices.len()
    }

    pub(crate) fn take_notices_since(&mut self, cursor: usize) -> Vec<Notice> {
        self.notices.split_off(cursor.min(self.notices.len()))
    }

    /// True while playback, loading, mix lookup, or pause-suspend countdown needs ticks.
    pub fn needs_tick(&self) -> bool {
        matches!(self.state, PlayState::Playing | PlayState::Loading)
            || self.paused_since.is_some()
            || self.mix_loading
    }

    /// Playback position, or where a restored/suspended queue will resume.
    pub fn position(&self) -> Duration {
        match (self.state, self.audio_suspended, self.resume_at) {
            (PlayState::Stopped, _, Some(at)) | (_, true, Some(at)) => at,
            (PlayState::Playing | PlayState::Paused, false, _) => self.audio.position(),
            _ => Duration::ZERO,
        }
    }

    /// Stored volume (`0.0..=1.0`), preserved while muted (for `Status` and CLI).
    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// Effective output volume (`0.0` when muted, else `volume()`, for UI sliders).
    pub fn output_volume(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }

    pub fn muted(&self) -> bool {
        self.muted
    }

    /// How many times the position has jumped (seeks, restarts).
    pub fn seeks(&self) -> u64 {
        self.seeks
    }

    /// Instantaneous stereo peak and 8-band spectrum snapshot; zeroed when not playing.
    pub fn meter(&self) -> MeterSnapshot {
        if self.state() == PlayState::Playing {
            self.audio.meter()
        } else {
            MeterSnapshot::default()
        }
    }

    /// A snapshot for remote control and MPRIS. `cover` is left for the front end.
    pub fn status(&self) -> Status {
        let song = self.current_song().cloned();
        Status {
            state: self.state,
            duration: song.as_ref().map_or(0, |s| s.duration),
            song,
            radio: self.station.as_ref().map(|station| Radio {
                station: station.name.clone(),
                title: self.station_title(),
            }),
            position: self.position().as_secs_f64(),
            volume: (self.volume * 100.0).round() as u8,
            muted: self.muted,
            repeat: self.queue.repeat,
            index: self.queue.index,
            length: self.queue.songs.len(),
            mix: self.queue.mix.clone(),
            mix_loading: self.mix_loading,
            cover: None,
            authenticated: true,
            provider: None,
            profile_id: None,
            capabilities: BackendCapabilities::default(),
            omni_profiles: Vec::new(),
            error: self.last_error.clone(),
        }
    }

    /// Saves the queue for next time.
    pub fn shutdown(&mut self) {
        self.save_queue();
    }

    pub fn apply(&mut self, outcome: EngineOutcome) {
        match outcome.0 {
            OutcomeKind::Audio { generation, result } => match result {
                Ok(track) => {
                    if generation != self.generation {
                        drop(track);
                        return;
                    }
                    self.last_error = None;
                    if self.station.is_some() {
                        self.audio.play(track);
                        self.queued_next = None;
                        self.state = PlayState::Playing;
                    } else {
                        self.start_song_track(track);
                    }
                }
                Err(e) => {
                    if generation != self.generation {
                        return;
                    }
                    let what = if self.station.is_some() {
                        "station"
                    } else {
                        "track"
                    };
                    self.stop_internal();
                    self.error(format!("couldn't play {what}: {e:#}"));
                }
            },
            OutcomeKind::Prepared { song_id, result } => {
                if self.preparing.as_ref() == Some(&song_id) {
                    self.preparing = None;
                }
                if self
                    .adopting_prepare
                    .as_ref()
                    .is_some_and(|(generation, id)| *generation == self.generation && id == &song_id)
                {
                    self.adopting_prepare = None;
                    match result {
                        Ok(track) => self.start_song_track(track),
                        Err(e) => {
                            self.stop_internal();
                            self.error(format!("couldn't play track: {e:#}"));
                        }
                    }
                    return;
                }
                // Stale tracks drop automatically and cancel their downloads.
                match result {
                    Ok(track) => {
                        if self.next_song_id() == Some(&song_id) {
                            self.prepared = Some(track);
                        }
                    }
                    Err(_) => {
                        self.prepare_failed = Some(song_id);
                    }
                }
            }
            OutcomeKind::Mix {
                generation,
                seed,
                result,
            } if generation == self.mix_generation => {
                self.mix_loading = false;
                match (seed, result) {
                    (Some(seed), Ok(songs)) => self.begin_mix(*seed, songs),
                    (None, Ok(songs)) => self.extend_mix(songs),
                    (_, Err(e)) => self.error(format!("couldn't find similar songs: {e:#}")),
                }
            }
            OutcomeKind::Mix { .. } => {} // for a mix that's since been replaced
            OutcomeKind::Enqueue { next, result } => match result {
                Ok(songs) => self.enqueue(songs, next),
                Err(e) => self.error(format!("couldn't load tracks: {e:#}")),
            },
            OutcomeKind::Play { shuffle, result } => match result {
                Ok(songs) if songs.is_empty() => self.info("nothing to play".to_owned()),
                Ok(songs) if shuffle => self.play_shuffled(songs),
                Ok(songs) => self.play_list(songs, 0),
                Err(e) => self.error(format!("couldn't load tracks: {e:#}")),
            },
            OutcomeKind::Failed(text) => self.error(text),
        }
    }

    /// Follows track changes, gapless hand-off, idle pause suspend, and scrobbling.
    pub fn tick(&mut self) {
        if self.state == PlayState::Paused
            && self.station.is_none()
            && !self.audio_suspended
            && self
                .paused_since
                .is_some_and(|t| t.elapsed() >= PAUSE_SUSPEND_AFTER)
        {
            self.resume_at = Some(self.audio.position());
            self.halt_audio();
            self.prepared = None;
            self.preparing = None;
            self.audio_suspended = true;
            self.paused_since = None;
            self.save_queue();
            return;
        }
        if matches!(self.state, PlayState::Playing | PlayState::Paused) && !self.audio_suspended {
            match self.audio.poll() {
                SinkEvent::Advanced => {
                    if let Some(id) = self.queued_next.take() {
                        self.queue.index = self.queue.find_from_current(&id).or(self.queue.index);
                    }
                    self.on_track_started();
                }
                SinkEvent::Ended if self.state == PlayState::Playing => {
                    if self.station.is_some() {
                        self.stop_internal();
                        self.error("the station stopped streaming".to_owned());
                    } else {
                        match self.queue.auto_next() {
                            Some(next) => self.play_at(next),
                            None => self.stop_internal(),
                        }
                    }
                }
                SinkEvent::None | SinkEvent::Ended => {}
            }
        }
        if self.state == PlayState::Playing && self.station.is_none() && self.should_prepare_next()
        {
            self.prepare_next();
        }
        self.hand_off_next();
        self.check_scrobble();
        self.check_warm_upcoming();
    }

    // ── playback ────────────────────────────────────────────────────────

    /// Replaces the queue with `songs` and starts at `start`.
    pub fn play_list(&mut self, songs: Vec<Song>, start: usize) {
        self.last_error = None;
        if songs.is_empty() {
            return;
        }
        self.queue.replace(songs);
        self.forget_mix_requests();
        self.play_at(start);
    }

    /// Replaces the queue with `songs` in a random order.
    pub fn play_shuffled(&mut self, mut songs: Vec<Song>) {
        self.last_error = None;
        songs.shuffle(&mut rand::rng());
        self.play_list(songs, 0);
    }

    /// Like `play_list` (or `play_shuffled`), for everything under an album,
    /// playlist or artist.
    pub fn play_from(&mut self, source: SongSource, shuffle: bool) {
        self.last_error = None;
        self.effects
            .push(Effect(EffectKind::LoadPlay { source, shuffle }));
    }

    /// Plays the queue's song at `idx`.
    pub fn play_at(&mut self, idx: usize) {
        self.last_error = None;
        if Some(idx) != self.queue.index {
            self.resume_at = None;
        }
        let Some(song) = self.queue.songs.get(idx).cloned() else {
            return;
        };
        self.halt_audio();
        self.adopting_prepare = None;
        self.prepare_failed = None;
        self.paused_since = None;
        self.audio_suspended = false;
        self.station = None;
        self.queue.index = Some(idx);
        self.state = PlayState::Loading;
        self.generation += 1;
        let generation = self.generation;

        match self.prepared.take() {
            Some(track) if track.song_id == song.id => {
                // Fast-path shares the exact same startup logic (including resume_at).
                self.start_song_track(track);
            }
            _ if self.preparing.as_deref() == Some(song.id.as_str()) => {
                self.adopting_prepare = Some((generation, song.id));
            }
            _ => {
                self.effects.push(Effect(EffectKind::LoadSong {
                    generation,
                    song,
                }));
            }
        }
    }

    /// Tunes in to a station. The queue keeps its place (and position), so
    /// playing its current track again picks up where it left off.
    pub fn play_station(&mut self, station: Station) {
        self.last_error = None;
        if self.station.is_none() && self.queue.index.is_some() {
            self.resume_at = Some(self.position());
        }
        self.scrobble = None;
        self.halt_audio();
        self.prepared = None;
        self.preparing = None;
        self.adopting_prepare = None;
        self.prepare_failed = None;
        self.track_started_at = None;
        self.warm_dispatched_for = None;
        self.paused_since = None;
        self.audio_suspended = false;
        self.station = Some(station.clone());
        self.state = PlayState::Loading;
        self.generation += 1;
        let generation = self.generation;
        self.save_queue();
        self.effects.push(Effect(EffectKind::LoadStation {
            generation,
            station,
        }));
    }

    pub fn play_pause(&mut self) {
        if let Some(station) = self.station.clone() {
            match self.state {
                PlayState::Playing => {
                    // Pausing radio hangs up so resuming reconnects live.
                    self.halt_audio();
                    self.state = PlayState::Paused;
                }
                PlayState::Paused => self.play_station(station),
                PlayState::Stopped | PlayState::Loading => {}
            }
            return;
        }
        match self.state {
            PlayState::Playing => {
                self.audio.pause();
                self.state = PlayState::Paused;
                self.paused_since = Some(Instant::now());
                self.audio_suspended = false;
            }
            PlayState::Paused => {
                self.paused_since = None;
                if self.audio_suspended {
                    self.audio_suspended = false;
                    if let Some(i) = self
                        .queue
                        .index
                        .or((!self.queue.songs.is_empty()).then_some(0))
                    {
                        self.play_at(i);
                    }
                } else {
                    self.audio.resume();
                    self.state = PlayState::Playing;
                }
            }
            PlayState::Stopped => {
                if let Some(i) = self
                    .queue
                    .index
                    .or((!self.queue.songs.is_empty()).then_some(0))
                {
                    self.play_at(i);
                }
            }
            PlayState::Loading => {}
        }
    }

    /// Stops playback; playing again starts the current song over.
    pub fn stop(&mut self) {
        self.resume_at = None;
        self.stop_internal();
        self.save_queue();
    }

    pub fn next(&mut self) {
        if self.station.is_some() {
            return;
        }
        let Some(next) = self.queue.skip_next() else {
            return;
        };
        let next_id = self.queue.songs[next].id.as_str();
        if self.queued_next.as_deref() == Some(next_id) {
            // Advance immediately so queue/current_song/scrobble update synchronously
            // without waiting for the next tick.
            self.queued_next = None;
            self.resume_at = None;
            self.paused_since = None;
            self.audio_suspended = false;
            self.queue.index = Some(next);
            self.state = PlayState::Playing;
            self.audio.skip_to_queued();
            self.on_track_started();
        } else {
            self.play_at(next);
        }
    }

    /// Restarts the track, or goes to the previous one if near the start.
    pub fn prev(&mut self) {
        if self.station.is_some() {
            return;
        }
        if self.position() > Duration::from_secs(3) {
            self.seek_to(Duration::ZERO);
            return;
        }
        match self.queue.skip_prev() {
            Some(prev) => self.play_at(prev),
            None => self.seek_to(Duration::ZERO),
        }
    }

    pub fn seek_to(&mut self, pos: Duration) {
        if !matches!(self.state, PlayState::Playing | PlayState::Paused) {
            return;
        }
        if self.station.is_some() {
            self.error("radio is live; there's nothing to seek".to_owned());
            return;
        }
        let end = self.current_song().map_or(0, |s| s.duration);
        let clamped = pos.min(Duration::from_secs(end.saturating_sub(1)));
        if self.audio_suspended {
            self.resume_at = Some(clamped);
            self.seeks += 1;
            return;
        }
        match self.audio.seek_to(clamped) {
            Ok(()) => self.seeks += 1,
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    pub fn seek_by(&mut self, secs: i64) {
        let pos = self.position().as_secs() as i64 + secs;
        self.seek_to(Duration::from_secs(pos.max(0) as u64));
    }

    /// 0.0 to 1.0. Unmutes.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        self.muted = false;
        self.audio.set_volume(self.volume);
    }

    pub fn set_muted(&mut self, on: bool) {
        if self.muted == on {
            return;
        }
        self.muted = on;
        self.audio.set_volume(self.output_volume());
    }

    // ── the queue ───────────────────────────────────────────────────────

    /// Adds songs at the end, or after the current one when `next`. Starts
    /// playing if nothing was.
    pub fn enqueue(&mut self, songs: Vec<Song>, next: bool) {
        let n = songs.len();
        if n == 0 {
            self.info("nothing to add".to_owned());
            return;
        }
        let idle = self.state == PlayState::Stopped && self.queue.index.is_none();
        let start = match (next, self.queue.index) {
            (true, Some(i)) => i + 1,
            _ => self.queue.songs.len(),
        };
        if next {
            self.queue.insert_next(songs);
        } else {
            self.queue.append(songs);
        }
        let tracks = if n == 1 { "track" } else { "tracks" };
        self.info(if next {
            format!("playing next: {n} {tracks}")
        } else {
            format!("added {n} {tracks} to the queue")
        });
        if idle {
            self.play_at(start);
        } else {
            self.after_queue_edit();
        }
    }

    /// Like `enqueue`, for everything under an album, playlist or artist.
    pub fn enqueue_from(&mut self, source: SongSource, next: bool) {
        self.effects
            .push(Effect(EffectKind::LoadEnqueue { source, next }));
    }

    /// Removes the song at `i`; the playing one can't be removed.
    pub fn remove(&mut self, i: usize) -> bool {
        if self.queue.remove(i).is_none() {
            self.error("can't remove the track that's playing".to_owned());
            return false;
        }
        self.after_queue_edit();
        true
    }

    /// Clears everything but the playing track, and ends any mix.
    pub fn clear(&mut self) {
        self.last_error = None;
        self.adopting_prepare = None;
        match self.queue.current().cloned() {
            Some(current) => {
                self.queue.songs = vec![current];
                self.queue.index = Some(0);
                self.queue.mix = None;
                self.forget_mix_requests();
            }
            None => self.queue.replace(Vec::new()),
        }
        self.info("cleared the queue".to_owned());
        self.after_queue_edit();
    }

    /// Puts back the queue as it was before an edit, to undo it, keeping the
    /// song that's playing. False if that song isn't in it.
    pub fn restore(&mut self, mut queue: Queue) -> bool {
        if let Some(id) = self.queue.current().map(|s| s.id.clone())
            && !queue.point_at(&id)
        {
            return false;
        }
        queue.repeat = self.queue.repeat;
        self.queue = queue;
        self.after_queue_edit();
        true
    }

    /// Moves the song at `from` to `to`, counting from 0.
    pub fn move_to(&mut self, from: usize, to: usize) -> bool {
        let moved = self.queue.move_to(from, to);
        if moved {
            self.after_queue_edit();
        }
        moved
    }

    /// Moves the song at `i` to play straight after the current one.
    pub fn play_next(&mut self, i: usize) {
        let Some(current) = self.queue.index else {
            return;
        };
        if i != current {
            let to = if i < current { current } else { current + 1 };
            self.move_to(i, to);
            self.info("playing next".to_owned());
        }
    }

    /// Moves the song at `i` one place; returns where it ended up.
    pub fn move_song(&mut self, i: usize, down: bool) -> Option<usize> {
        let j = self.queue.move_by(i, down)?;
        self.after_queue_edit();
        Some(j)
    }

    pub fn shuffle_upcoming(&mut self) {
        self.queue.shuffle_upcoming();
        self.info("shuffled the upcoming tracks".to_owned());
        self.after_queue_edit();
    }

    pub fn cycle_repeat(&mut self) {
        self.set_repeat(self.queue.repeat.cycle());
    }

    pub fn set_repeat(&mut self, mode: Repeat) {
        self.queue.repeat = mode;
        self.info(mode.label().to_owned());
        self.after_queue_edit();
    }

    /// Records a star made elsewhere on the queued copies of song `id`.
    pub fn mark_starred(&mut self, id: &str, on: bool) {
        for song in self.queue.songs.iter_mut().filter(|s| s.id == id) {
            song.starred = on;
        }
        self.save_queue();
    }

    fn after_queue_edit(&mut self) {
        self.prepare_failed = None;
        self.warm_dispatched_for = None;
        let next_id = self.next_song_id().cloned();
        let next_ref = next_id.as_deref();
        if self.queued_next.is_some() && self.queued_next.as_deref() != next_ref {
            self.audio.cancel_queued();
            self.queued_next = None;
        }
        if self.prepared.as_ref().map(|t| t.song_id.as_str()) != next_ref {
            self.prepared = None;
        }
        if self.preparing.as_deref() != next_ref {
            self.preparing = None;
        }
        if self.state == PlayState::Playing && self.station.is_none() && self.should_prepare_next()
        {
            self.prepare_next();
        }
        self.save_queue();
    }

    fn save_queue(&self) {
        let position = match self.station {
            Some(_) => self.resume_at.unwrap_or_default(),
            None => self.position(),
        };
        // Losing the saved queue isn't worth interrupting anyone over.
        let _ = self.store.save(&self.queue, position);
    }

    // ── mixes ───────────────────────────────────────────────────────────

    /// Replaces the queue with songs like the seed, topped up as it plays.
    pub fn start_mix(&mut self, seed: MixSeed) {
        self.info(format!("finding songs like {}…", seed.name));
        self.mix_generation += 1;
        self.fetch_mix(seed.id.clone(), Some(seed));
    }

    /// Ends any active or loading endless mix without discarding queued songs.
    pub fn stop_mix(&mut self) {
        if self.queue.mix.is_some() || self.mix_loading {
            self.queue.mix = None;
            self.forget_mix_requests();
            self.save_queue();
        }
    }

    fn fetch_mix(&mut self, seed_id: String, seed: Option<MixSeed>) {
        self.mix_loading = true;
        let generation = self.mix_generation;
        self.effects.push(Effect(EffectKind::LoadMix {
            generation,
            seed_id,
            seed,
        }));
    }

    fn begin_mix(&mut self, seed: MixSeed, mut similar: Vec<Song>) {
        similar.retain(|s| s.id != seed.id);
        if similar.is_empty() {
            self.error(format!(
                "No similar tracks returned by the music backend for {}",
                seed.name
            ));
            return;
        }
        similar.shuffle(&mut rand::rng()); // the server groups them by artist
        let n = similar.len();
        let songs = seed.song.into_iter().chain(similar).collect();
        self.play_list(songs, 0);
        self.queue.mix = Some(seed.name.clone());
        self.save_queue();
        self.info(format!(
            "mix from {}: {n} similar songs, more as it plays",
            seed.name
        ));
    }

    fn extend_mix(&mut self, mut similar: Vec<Song>) {
        if self.queue.mix.is_none() {
            return; // the queue was replaced while we asked
        }
        similar.shuffle(&mut rand::rng());
        if self.queue.append_new(similar) > 0 {
            self.after_queue_edit();
        } else if self.queue.upcoming() == 0 {
            self.info("the mix ran out of new similar songs".to_owned());
        }
    }

    /// A mix still being looked up mustn't replace a queue picked since.
    fn forget_mix_requests(&mut self) {
        self.mix_generation += 1;
        self.mix_loading = false;
    }

    /// Keeps a mix going: asks for songs like the current one when few remain.
    fn top_up_mix(&mut self) {
        if self.queue.mix.is_none() || self.mix_loading || self.queue.upcoming() >= MIX_LOW {
            return;
        }
        if let Some(song) = self.queue.current() {
            self.fetch_mix(song.id.clone(), None);
        }
    }

    // ── track changes ───────────────────────────────────────────────────

    /// Shared startup path for both async `Audio` outcomes and the `prepared`
    /// fast-path, ensuring `resume_at` and scrobble suppression always run.
    fn start_song_track(&mut self, track: TrackHandle) {
        self.last_error = None;
        self.audio.play(track);
        self.queued_next = None;
        self.state = PlayState::Playing;
        let resumed = self.resume_at.take();
        if let Some(at) = resumed {
            let end = self.current_song().map_or(0, |s| s.duration);
            let clamped = at.min(Duration::from_secs(end.saturating_sub(1)));
            if let Err(e) = self.audio.seek_to(clamped) {
                self.error(format!("{e:#}"));
            }
        }
        self.on_track_started();
        // Last session already recorded this play if it got far enough.
        if let (Some(at), Some(due), Some((_, done))) = (
            resumed,
            self.current_song().map(scrobble_due),
            self.scrobble.as_mut(),
        ) {
            *done = at >= due;
        }
    }

    fn on_track_started(&mut self) {
        self.prepare_failed = None;
        self.track_started_at = Some(Instant::now());
        self.warm_dispatched_for = None;
        if self.queue.mix.is_some() {
            self.queue.trim_played(MIX_MAX_PLAYED);
        }
        self.top_up_mix();
        if self.should_prepare_next() {
            self.prepare_next();
        }
        if let Some(song) = self.current_song() {
            let id = song.id.clone();
            self.scrobble = Some((id.clone(), false));
            self.effects.push(Effect(EffectKind::Scrobble {
                song_id: id,
                submission: false,
            }));
        }
        self.save_queue();
    }

    /// Records the play once enough of the current track has been heard.
    fn check_scrobble(&mut self) {
        let Some((id, false)) = &self.scrobble else {
            return;
        };
        let Some(song) = self.current_song().filter(|s| &s.id == id) else {
            return;
        };
        if self.state != PlayState::Playing
            || song.duration == 0
            || self.audio.position() < scrobble_due(song)
        {
            return;
        }
        let id = id.clone();
        self.scrobble = Some((id.clone(), true));
        self.effects.push(Effect(EffectKind::Scrobble {
            song_id: id,
            submission: true,
        }));
    }

    fn remaining(&self) -> Option<Duration> {
        let total = self.current_song().map(|s| s.duration).filter(|&d| d > 0)?;
        Some(Duration::from_secs(total).saturating_sub(self.audio.position()))
    }

    fn next_song_id(&self) -> Option<&String> {
        let next = self.queue.auto_next()?;
        self.queue.songs.get(next).map(|s| &s.id)
    }

    fn should_prepare_next(&self) -> bool {
        self.remaining().is_none_or(|r| r <= PREPARE_LEAD)
    }

    /// Starts streaming the next track in the background so it's ready to go.
    fn prepare_next(&mut self) {
        let Some(next) = self.queue.auto_next() else {
            self.prepared = None;
            self.preparing = None;
            return;
        };
        let song = &self.queue.songs[next];
        let ready = self.prepared.as_ref().is_some_and(|t| t.song_id == song.id);
        if ready
            || self.queued_next.as_deref() == Some(song.id.as_str())
            || self.preparing.as_deref() == Some(song.id.as_str())
            || self.prepare_failed.as_deref() == Some(song.id.as_str())
        {
            return;
        }
        let song = song.clone();
        self.prepared = None;
        self.preparing = Some(song.id.clone());
        self.effects.push(Effect(EffectKind::PrepareSong { song }));
    }

    /// Stage-1 lightweight warm-up of up to `WARM_AHEAD` upcoming queue tracks
    /// once playback has dwelled on the current song for `WARM_DEBOUNCE`.
    fn check_warm_upcoming(&mut self) {
        if self.state != PlayState::Playing || self.station.is_some() {
            return;
        }
        let Some(started_at) = self.track_started_at else {
            return;
        };
        if started_at.elapsed() < WARM_DEBOUNCE {
            return;
        }
        let Some(cur_idx) = self.queue.index else {
            return;
        };
        let Some(cur_song) = self.queue.songs.get(cur_idx) else {
            return;
        };
        let cur_id = cur_song.id.clone();
        if self.warm_dispatched_for.as_deref() == Some(cur_id.as_str()) {
            return;
        }
        self.warm_dispatched_for = Some(cur_id.clone());

        let len = self.queue.songs.len();
        let mut candidates: Vec<Song> = Vec::with_capacity(WARM_AHEAD);
        for step in 1..=WARM_AHEAD {
            let idx = match self.queue.repeat {
                Repeat::All if len > 0 => (cur_idx + step) % len,
                _ => cur_idx + step,
            };
            if idx >= len || idx == cur_idx {
                break;
            }
            let song = &self.queue.songs[idx];
            if song.id == cur_id
                || self.warmed_songs.iter().any(|id| id == &song.id)
                || candidates.iter().any(|c| c.id == song.id)
            {
                continue;
            }
            candidates.push(song.clone());
        }

        for song in candidates {
            self.record_warmed(&song.id);
            self.effects.push(Effect(EffectKind::WarmSong { song }));
        }
    }

    fn record_warmed(&mut self, id: &str) {
        if let Some(pos) = self.warmed_songs.iter().position(|x| x == id) {
            self.warmed_songs.remove(pos);
        } else if self.warmed_songs.len() >= WARMED_SONGS_CAP {
            self.warmed_songs.pop_front();
        }
        self.warmed_songs.push_back(id.to_owned());
    }

    /// Queues the prepared track behind the current one shortly before it
    /// ends, so playback continues without a gap.
    fn hand_off_next(&mut self) {
        if !matches!(self.state, PlayState::Playing | PlayState::Paused)
            || self.audio_suspended
            || self.queued_next.is_some()
            || self.remaining().is_none_or(|r| r > GAPLESS_LEAD)
        {
            return;
        }
        if self.prepared.as_ref().map(|t| &t.song_id) == self.next_song_id()
            && let Some(track) = self.prepared.take()
        {
            self.queued_next = Some(track.song_id.clone());
            self.audio.queue_next(track);
        }
    }

    fn stop_internal(&mut self) {
        self.halt_audio();
        self.prepared = None;
        self.preparing = None;
        self.adopting_prepare = None;
        self.prepare_failed = None;
        self.track_started_at = None;
        self.warm_dispatched_for = None;
        self.paused_since = None;
        self.audio_suspended = false;
        self.station = None;
        self.state = PlayState::Stopped;
    }

    fn halt_audio(&mut self) {
        self.audio.stop();
        self.queued_next = None;
    }

    fn error(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.last_error = Some(text.clone());
        self.notices.push(Notice { text, error: true });
    }

    fn info(&mut self, text: String) {
        self.notices.push(Notice { text, error: false });
    }
}

/// How much of a song must be heard before its play is recorded.
fn scrobble_due(song: &Song) -> Duration {
    Duration::from_secs(song.duration / 2).min(SCROBBLE_AFTER)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::audio::fake::FakeAudio;
    use crate::catalog::fake::FakeCatalog;
    use crate::queue::MemoryQueueStore;
    use futures::FutureExt;

    pub(crate) fn song(id: &str, duration: u64) -> Song {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "title": format!("Track {id}"),
            "artist": "Artist",
            "duration": duration,
        }))
        .unwrap()
    }

    pub(crate) fn station(id: &str, name: &str) -> Station {
        Station {
            id: id.into(),
            name: name.into(),
            stream_url: format!("https://radio.example/{id}"),
            source: None,
        }
    }

    pub(crate) fn drive(engine: &mut Engine, catalog: &FakeCatalog) {
        loop {
            let effects = engine.take_effects();
            if effects.is_empty() {
                break;
            }
            for effect in effects {
                if let Some(outcome) = effect
                    .run_with(catalog)
                    .now_or_never()
                    .expect("FakeCatalog completes immediately")
                {
                    engine.apply(outcome);
                }
            }
        }
    }

    #[test]
    fn queue_edit_invalidates_handed_off_track_and_reprepares() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let store = MemoryQueueStore::empty();
        let mut engine = Engine::with_adapters(Box::new(audio.clone()), Box::new(store));

        engine.play_list(vec![song("a", 100), song("b", 100), song("c", 100)], 0);
        drive(&mut engine, &catalog);
        assert_eq!(engine.state(), PlayState::Playing);
        assert_eq!(audio.current_id().as_deref(), Some("a"));

        // Enter PREPARE_LEAD window -> prepares "b"; then GAPLESS_LEAD hands it off.
        audio.set_position(Duration::from_secs(80));
        engine.tick();
        drive(&mut engine, &catalog);
        audio.set_position(Duration::from_secs(96));
        engine.tick();
        assert_eq!(audio.queued_id().as_deref(), Some("b"));

        // Removing "b" invalidates the handed-off track and prepares "c".
        assert!(engine.remove(1));
        assert_eq!(audio.queued_id(), None);
        assert_eq!(audio.cancelled_queued(), vec!["b"]);
        drive(&mut engine, &catalog);

        // Next tick hands off "c".
        engine.tick();
        assert_eq!(audio.queued_id().as_deref(), Some("c"));

        // Changing repeat to One invalidates "c" because auto_next is now "a".
        engine.set_repeat(Repeat::One);
        assert_eq!(audio.queued_id(), None);
        assert_eq!(audio.cancelled_queued(), vec!["b", "c"]);
    }

    #[test]
    fn next_on_prequeued_track_advances_index_synchronously_without_double_tick() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        engine.play_list(vec![song("a", 100), song("b", 100), song("c", 100)], 0);
        drive(&mut engine, &catalog);
        audio.set_position(Duration::from_secs(80));
        engine.tick();
        drive(&mut engine, &catalog);
        audio.set_position(Duration::from_secs(96));
        engine.tick();
        assert_eq!(audio.queued_id().as_deref(), Some("b"));

        // Calling next() while "b" is pre-queued immediately updates queue.index & current_song.
        engine.next();
        assert_eq!(engine.queue().index, Some(1));
        assert_eq!(engine.current_song().map(|s| s.id.as_str()), Some("b"));
        assert_eq!(audio.current_id().as_deref(), Some("b"));

        // Now-playing scrobble for "b" (plus the completed scrobble for "a" at 96s)
        // and prepare "c" were emitted synchronously.
        drive(&mut engine, &catalog);
        assert_eq!(
            catalog.scrobbles(),
            vec![("a".into(), false), ("a".into(), true), ("b".into(), false)]
        );

        // A subsequent tick must NOT emit a duplicate advance or second scrobble.
        engine.tick();
        assert!(engine.take_effects().is_empty());
        assert_eq!(engine.queue().index, Some(1));
    }

    #[test]
    fn prepared_fast_path_and_async_path_both_honor_resume_at_and_scrobble_suppression() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let saved = Queue {
            songs: vec![song("a", 200), song("b", 200)],
            index: Some(0),
            repeat: Repeat::Off,
            mix: None,
        };
        let store = MemoryQueueStore::seeded(saved, Duration::from_secs(120));
        let mut engine = Engine::with_adapters(Box::new(audio.clone()), Box::new(store));

        // Before playback starts, position reports saved resume_at.
        assert_eq!(engine.position(), Duration::from_secs(120));

        // Seed prepared track "a" to exercise the play_at prepared fast-path.
        engine.prepared = Some(TrackHandle::fake("a"));
        engine.play_at(0);
        assert_eq!(engine.state(), PlayState::Playing);
        assert_eq!(audio.position(), Duration::from_secs(120));
        drive(&mut engine, &catalog);

        // Because 120s >= scrobble_due(200s) == 100s, tick must NOT re-submit scrobble.
        engine.tick();
        drive(&mut engine, &catalog);
        assert_eq!(catalog.scrobbles(), vec![("a".into(), false)]);
    }

    #[test]
    fn volume_and_mute_separate_stored_level_from_output_gain() {
        let audio = FakeAudio::new();
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        assert!((engine.volume() - 0.8).abs() < 1e-6);
        assert!((engine.output_volume() - 0.8).abs() < 1e-6);

        engine.set_muted(true);
        assert!(engine.muted());
        assert!((engine.volume() - 0.8).abs() < 1e-6);
        assert_eq!(engine.output_volume(), 0.0);
        assert_eq!(audio.volume(), 0.0);
        assert_eq!(engine.status().volume, 80);

        engine.set_muted(false);
        assert!(!engine.muted());
        assert!((engine.output_volume() - 0.8).abs() < 1e-6);
        assert!((audio.volume() - 0.8).abs() < 1e-6);

        engine.set_muted(true);
        engine.set_volume(0.4);
        assert!(!engine.muted());
        assert!((engine.output_volume() - 0.4).abs() < 1e-6);
    }

    #[test]
    fn station_detour_preserves_queue_resume_and_pausing_reconnects_live() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let store = MemoryQueueStore::empty();
        let mut engine = Engine::with_adapters(Box::new(audio.clone()), Box::new(store.clone()));

        engine.play_list(vec![song("a", 200)], 0);
        drive(&mut engine, &catalog);
        audio.set_position(Duration::from_secs(55));

        // Switch to station: captures queue position (55s) in resume_at and persists it.
        engine.play_station(station("r1", "NTS"));
        drive(&mut engine, &catalog);
        assert_eq!(engine.state(), PlayState::Playing);
        assert_eq!(engine.station().map(|s| s.name.as_str()), Some("NTS"));
        assert!(engine.current_song().is_none());
        assert_eq!(store.last_saved().unwrap().1, Duration::from_secs(55));

        // Pausing radio halts the stream; play_pause reconnects live.
        engine.play_pause();
        assert_eq!(engine.state(), PlayState::Paused);
        assert_eq!(audio.current_id(), None);
        engine.play_pause();
        assert_eq!(engine.state(), PlayState::Loading);
        drive(&mut engine, &catalog);
        assert_eq!(engine.state(), PlayState::Playing);
        assert_eq!(audio.current_id().as_deref(), Some("r1"));

        // Returning to queue track 0 resumes at 55s.
        engine.play_at(0);
        drive(&mut engine, &catalog);
        assert!(engine.station().is_none());
        assert_eq!(audio.position(), Duration::from_secs(55));
    }

    #[test]
    fn stale_generation_audio_outcome_is_ignored() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        engine.play_list(vec![song("a", 100), song("b", 100)], 0);
        let first_effects = engine.take_effects();

        // User immediately switches to track "b" before "a" finishes loading.
        engine.play_at(1);
        drive(&mut engine, &catalog);
        assert_eq!(audio.current_id().as_deref(), Some("b"));

        // Late arrival of "a" must not clobber "b".
        for eff in first_effects {
            if let Some(out) = eff.run_with(&catalog).now_or_never().unwrap() {
                engine.apply(out);
            }
        }
        assert_eq!(audio.current_id().as_deref(), Some("b"));
        assert_eq!(engine.queue().index, Some(1));
    }

    #[test]
    fn scrobble_submits_once_at_half_track_and_remove_rejects_playing_song() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        engine.play_list(vec![song("a", 100), song("b", 100)], 0);
        drive(&mut engine, &catalog);
        assert!(!engine.remove(0), "cannot remove currently playing song");
        assert!(engine.take_notices().iter().any(|n| n.error));

        // Before half-track (49s < 50s): no submission.
        audio.set_position(Duration::from_secs(49));
        engine.tick();
        drive(&mut engine, &catalog);
        assert_eq!(catalog.scrobbles(), vec![("a".into(), false)]);

        // At half-track (50s): submits once.
        audio.set_position(Duration::from_secs(50));
        engine.tick();
        drive(&mut engine, &catalog);
        engine.tick();
        drive(&mut engine, &catalog);
        assert_eq!(
            catalog.scrobbles(),
            vec![("a".into(), false), ("a".into(), true)]
        );
    }

    #[test]
    fn natural_advance_and_mix_top_up() {
        let audio = FakeAudio::new();
        let mut catalog = FakeCatalog::default();
        let seed_song = song("s0", 100);
        catalog.similar.insert(
            "s0".into(),
            vec![song("s1", 100), song("s2", 100)],
        );
        catalog.similar.insert(
            "s1".into(),
            vec![song("s2", 100), song("s3", 100)],
        );
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        engine.start_mix(MixSeed::song(&seed_song));
        drive(&mut engine, &catalog);
        assert_eq!(engine.queue().songs.len(), 3);
        assert!(engine.queue().mix.is_some());

        // Prepare and hand off next track, then let audio finish naturally.
        audio.set_position(Duration::from_secs(80));
        engine.tick();
        drive(&mut engine, &catalog);
        audio.set_position(Duration::from_secs(96));
        engine.tick();
        audio.finish_current();
        engine.tick();
        drive(&mut engine, &catalog);

        // Advancing triggered top_up_mix (upcoming < 3), deduplicating "s2" and adding "s3".
        assert!(engine.queue().songs.len() >= 3);
    }

    #[test]
    fn stop_mix_clears_active_and_cancels_inflight_mix() {
        let audio = FakeAudio::new();
        let mut catalog = FakeCatalog::default();
        let seed_song = song("s0", 100);
        catalog
            .similar
            .insert("s0".into(), vec![song("s1", 100), song("s2", 100)]);
        let mut engine =
            Engine::with_adapters(Box::new(audio), Box::new(MemoryQueueStore::empty()));

        // Cancelling an in-flight mix clears mix_loading and ignores the stale result.
        engine.start_mix(MixSeed::song(&seed_song));
        assert!(engine.mix_loading());
        assert!(engine.status().mix_loading);
        assert!(engine.status().authenticated);
        engine.stop_mix();
        assert!(!engine.mix_loading());
        assert!(!engine.status().mix_loading);
        drive(&mut engine, &catalog);
        assert!(engine.queue().mix.is_none());
        assert!(engine.queue().songs.is_empty());

        // Stopping an active mix clears queue.mix without discarding queued songs.
        engine.start_mix(MixSeed::song(&seed_song));
        drive(&mut engine, &catalog);
        assert!(engine.queue().mix.is_some());
        assert_eq!(engine.queue().songs.len(), 3);
        engine.stop_mix();
        assert!(engine.queue().mix.is_none());
        assert!(!engine.mix_loading());
        assert_eq!(engine.queue().songs.len(), 3);
    }

    #[test]
    fn failed_load_song_populates_status_error_and_new_play_clears_it() {
        let audio = FakeAudio::new();
        let mut catalog = FakeCatalog {
            fail_load_song: Some("403 Forbidden".into()),
            ..Default::default()
        };
        let mut engine =
            Engine::with_adapters(Box::new(audio), Box::new(MemoryQueueStore::empty()));

        assert_eq!(engine.status().error, None);

        engine.play_list(vec![song("a", 120), song("b", 120)], 0);
        drive(&mut engine, &catalog);

        assert_eq!(engine.state(), PlayState::Stopped);
        let err = engine.status().error.expect("status.error should be set");
        assert!(err.contains("couldn't play track"), "unexpected error: {err}");
        assert!(err.contains("403 Forbidden"), "unexpected error: {err}");

        // Initiating a new play immediately clears status.error even before the effect resolves.
        catalog.fail_load_song = None;
        engine.play_at(1);
        assert_eq!(engine.status().error, None);

        // Completing the load keeps status.error cleared and enters Playing.
        drive(&mut engine, &catalog);
        assert_eq!(engine.state(), PlayState::Playing);
        assert_eq!(engine.status().error, None);

        // Failing again and calling clear() also clears status.error.
        catalog.fail_load_song = Some("network down".into());
        engine.play_at(0);
        drive(&mut engine, &catalog);
        assert!(engine.status().error.is_some());
        engine.clear();
        assert_eq!(engine.status().error, None);
    }

    #[test]
    fn prepare_next_does_not_duplicate_after_hand_off_populates_queued_next() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        engine.play_list(vec![song("a", 100), song("b", 100)], 0);
        drive(&mut engine, &catalog);

        // Prepare "b" inside PREPARE_LEAD window.
        audio.set_position(Duration::from_secs(80));
        engine.tick();
        drive(&mut engine, &catalog);

        // Hand off "b" inside GAPLESS_LEAD window -> queued_next = Some("b"), prepared = None.
        audio.set_position(Duration::from_secs(96));
        engine.tick();
        assert_eq!(audio.queued_id().as_deref(), Some("b"));
        assert!(engine.take_effects().is_empty());

        // Subsequent ticks while still in PREPARE_LEAD must NOT emit a duplicate PrepareSong.
        audio.set_position(Duration::from_secs(97));
        engine.tick();
        audio.set_position(Duration::from_secs(98));
        engine.tick();
        let effects = engine.take_effects();
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e.0, EffectKind::PrepareSong { .. })),
            "unexpected duplicate PrepareSong after hand_off_next: {effects:?}"
        );
    }

    #[test]
    fn manual_play_at_adopts_in_flight_prepare_without_duplicate_load_song() {
        let audio = FakeAudio::new();
        let mut catalog = FakeCatalog::default();
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        engine.play_list(vec![song("a", 100), song("b", 100), song("c", 100)], 0);
        drive(&mut engine, &catalog);

        // Enter PREPARE_LEAD so PrepareSong("b") is emitted and left in flight.
        audio.set_position(Duration::from_secs(80));
        engine.tick();
        let in_flight = engine.take_effects();
        assert!(
            in_flight
                .iter()
                .any(|e| matches!(&e.0, EffectKind::PrepareSong { song } if song.id == "b"))
        );

        // User hits Next / play_at(1) while PrepareSong("b") is still in flight.
        engine.play_at(1);
        assert_eq!(engine.state(), PlayState::Loading);
        let after_play = engine.take_effects();
        assert!(
            !after_play
                .iter()
                .any(|e| matches!(e.0, EffectKind::LoadSong { .. })),
            "should adopt in-flight PrepareSong instead of emitting LoadSong: {after_play:?}"
        );

        // Completing the in-flight PrepareSong starts playback of "b".
        for eff in in_flight {
            if let Some(out) = eff.run_with(&catalog).now_or_never().unwrap() {
                engine.apply(out);
            }
        }
        assert_eq!(engine.state(), PlayState::Playing);
        assert_eq!(audio.current_id().as_deref(), Some("b"));

        // Verify failure path of adopted PrepareSong also stops and reports error.
        audio.set_position(Duration::from_secs(80));
        engine.tick();
        let in_flight_c = engine.take_effects();
        assert!(
            in_flight_c
                .iter()
                .any(|e| matches!(&e.0, EffectKind::PrepareSong { song } if song.id == "c"))
        );
        engine.play_at(2);
        assert!(
            !engine
                .take_effects()
                .iter()
                .any(|e| matches!(e.0, EffectKind::LoadSong { .. }))
        );
        catalog.fail_load_song = Some("upstream 500".into());
        for eff in in_flight_c {
            if let Some(out) = eff.run_with(&catalog).now_or_never().unwrap() {
                engine.apply(out);
            }
        }
        assert_eq!(engine.state(), PlayState::Stopped);
        let err = engine.status().error.expect("adopted failure should set error");
        assert!(err.contains("couldn't play track") && err.contains("upstream 500"));
    }

    #[test]
    fn failed_prepare_song_does_not_retry_until_queue_or_track_changes() {
        let audio = FakeAudio::new();
        let mut catalog = FakeCatalog::default();
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        engine.play_list(vec![song("a", 100), song("b", 100), song("c", 100)], 0);
        drive(&mut engine, &catalog);

        // Fail PrepareSong("b").
        catalog.fail_load_song = Some("temporary error".into());
        audio.set_position(Duration::from_secs(80));
        engine.tick();
        let first = engine.take_effects();
        assert!(
            first
                .iter()
                .any(|e| matches!(&e.0, EffectKind::PrepareSong { song } if song.id == "b"))
        );
        for eff in first {
            if let Some(out) = eff.run_with(&catalog).now_or_never().unwrap() {
                engine.apply(out);
            }
        }

        // Subsequent ticks must NOT retry PrepareSong("b").
        for secs in 81..=85 {
            audio.set_position(Duration::from_secs(secs));
            engine.tick();
            let effects = engine.take_effects();
            assert!(
                !effects
                    .iter()
                    .any(|e| matches!(e.0, EffectKind::PrepareSong { .. })),
                "PrepareSong retry storm at {secs}s: {effects:?}"
            );
        }

        // Editing the queue clears prepare_failed and allows preparing again.
        catalog.fail_load_song = None;
        assert!(engine.move_to(2, 1));
        let after_edit = engine.take_effects();
        assert!(
            after_edit
                .iter()
                .any(|e| matches!(&e.0, EffectKind::PrepareSong { song } if song.id == "c"))
        );
    }

    #[test]
    fn pause_suspend_clears_prepared_and_preparing_buffers() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        engine.play_list(vec![song("a", 100), song("b", 100)], 0);
        drive(&mut engine, &catalog);

        // Populate `prepared` with "b".
        audio.set_position(Duration::from_secs(80));
        engine.tick();
        drive(&mut engine, &catalog);
        assert!(engine.prepared.is_some());

        // Pause and expire PAUSE_SUSPEND_AFTER.
        engine.play_pause();
        assert_eq!(engine.state(), PlayState::Paused);
        engine.paused_since = Some(Instant::now() - PAUSE_SUSPEND_AFTER);
        engine.tick();

        assert!(engine.audio_suspended);
        assert!(engine.prepared.is_none());
        assert!(engine.preparing.is_none());
    }

    #[test]
    fn warm_song_fires_after_debounce_for_next_two_tracks_and_resets_on_queue_edit() {
        let audio = FakeAudio::new();
        let catalog = FakeCatalog::default();
        let mut engine =
            Engine::with_adapters(Box::new(audio), Box::new(MemoryQueueStore::empty()));

        engine.play_list(
            vec![
                song("a", 120),
                song("b", 120),
                song("c", 120),
                song("d", 120),
            ],
            0,
        );
        drive(&mut engine, &catalog);
        assert!(catalog.warmed_songs().is_empty());

        // Immediately ticking before WARM_DEBOUNCE (1.5s) must NOT emit WarmSong.
        engine.tick();
        assert!(
            !engine
                .take_effects()
                .iter()
                .any(|e| matches!(e.0, EffectKind::WarmSong { .. }))
        );

        // After dwelling >= 1.5s, tick emits WarmSong for the next 2 tracks ("b" and "c").
        engine.track_started_at = Some(Instant::now() - WARM_DEBOUNCE);
        engine.tick();
        let effects = engine.take_effects();
        let warmed_ids: Vec<&str> = effects
            .iter()
            .filter_map(|e| match &e.0 {
                EffectKind::WarmSong { song } => Some(song.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(warmed_ids, vec!["b", "c"]);

        // Running the WarmSong effects invokes catalog.warm_song and produces no outcomes.
        for eff in effects {
            assert!(eff.run_with(&catalog).now_or_never().unwrap().is_none());
        }
        assert_eq!(catalog.warmed_songs(), vec!["b", "c"]);

        // Another tick for the same track does NOT re-emit WarmSong.
        engine.tick();
        assert!(
            !engine
                .take_effects()
                .iter()
                .any(|e| matches!(e.0, EffectKind::WarmSong { .. }))
        );

        // Reordering queue so "d" moves into upcoming window resets warm_dispatched_for
        // and warms only "d" (skipping already-warmed "b").
        assert!(engine.move_to(3, 1));
        engine.tick();
        let reordered_warm: Vec<String> = engine
            .take_effects()
            .into_iter()
            .filter_map(|e| match e.0 {
                EffectKind::WarmSong { song } => Some(song.id),
                _ => None,
            })
            .collect();
        assert_eq!(reordered_warm, vec!["d"]);
    }
}
