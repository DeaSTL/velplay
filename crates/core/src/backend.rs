//! Pluggable music backend abstraction, provider descriptors, and polymorphic
//! audio sources.

use crate::model::{Album, AlbumList, Artist, ArtistInfo, Found, Playlist, Song, StarKind, Station};
use crate::stream::StreamHandle;
use anyhow::{Result, anyhow};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

fn default_true() -> bool {
    true
}

/// Feature flags advertised by a [`MusicBackend`] so front ends can adapt their
/// navigation, actions, and empty states.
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

/// Authentication mechanism required by a music provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthKind {
    Credentials,
    #[serde(rename = "oauth-pkce")]
    OAuthPkce,
    DeviceCode,
    LocalPath,
    Token,
    None,
}

/// Static metadata describing a compiled-in music provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    pub id: String,
    pub name: String,
    pub auth: AuthKind,
    pub capabilities: BackendCapabilities,
}

/// Summary of an active child profile participating in an [`crate::omni::OmniBackend`]
/// session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmniProfileInfo {
    pub id: String,
    pub provider: String,
    pub label: String,
    pub capabilities: BackendCapabilities,
}

/// Control handle for an active audio stream (cancelling background downloads
/// or decoders, and polling live stream metadata such as ICY titles).
pub trait StreamControl: Send + Sync {
    fn cancel(&self);

    fn live_title(&self) -> Option<String> {
        None
    }
}

impl StreamControl for StreamHandle {
    fn cancel(&self) {
        StreamHandle::cancel(self);
    }

    fn live_title(&self) -> Option<String> {
        StreamHandle::title(self)
    }
}

/// Object-safe interleaved `f32` PCM source for backends that decode audio
/// themselves (e.g. `librespot`) without coupling to `velplay-core`'s `rodio`
/// version.
pub trait PcmSource: Send {
    fn channels(&self) -> u16;
    fn sample_rate(&self) -> u32;

    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }

    fn next_sample(&mut self) -> Option<f32>;

    fn try_seek(&mut self, _pos: Duration) -> std::result::Result<(), String> {
        Err("seeking is not supported".to_owned())
    }
}

/// Audio payload returned by [`MusicBackend::open_song`] or
/// [`MusicBackend::open_station`].
pub enum AudioSource {
    Http {
        response: reqwest::Response,
        suffix: Option<String>,
        mime: Option<String>,
        live: bool,
    },
    File {
        path: PathBuf,
        suffix: Option<String>,
        mime: Option<String>,
    },
    Pcm {
        source: Box<dyn PcmSource>,
        control: Option<Arc<dyn StreamControl>>,
    },
}

/// Heap-allocated `Send` future returned by [`MusicBackend`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Pluggable music catalog and audio streaming backend.
pub trait MusicBackend: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn cache_key(&self) -> String;
    fn capabilities(&self) -> BackendCapabilities;

    /// Active child profiles when this backend aggregates multiple providers
    /// (empty for single-provider backends).
    fn omni_profiles(&self) -> Vec<OmniProfileInfo> {
        Vec::new()
    }

    /// Active child backends keyed by `profile_id` when this backend aggregates
    /// multiple providers (empty for single-provider backends).
    fn child_backends(&self) -> HashMap<String, Arc<dyn MusicBackend>> {
        HashMap::new()
    }

    /// Resolves `(target_backend, raw_cover_id)` for disk cover caching when
    /// this backend delegates covers to a child (e.g. [`crate::omni::OmniBackend`]).
    /// Single backends return `None` (meaning `(self, id)`).
    fn resolve_cover_target<'a>(&'a self, _id: &'a str) -> Option<(&'a dyn MusicBackend, &'a str)> {
        None
    }

    fn open_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<AudioSource>>;

    /// Lightweight Stage-1 resolution warm-up (e.g. stream URL or part key)
    /// without downloading audio bytes. Backends with direct URLs/files keep
    /// the default no-op.
    fn warm_song<'a>(&'a self, _song: &'a Song) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn open_station<'a>(&'a self, _station: &'a Station) -> BoxFuture<'a, Result<AudioSource>> {
        let name = self.display_name();
        Box::pin(std::future::ready(Err(anyhow!(
            "{name} does not support radio stations"
        ))))
    }

    fn cover_art<'a>(&'a self, _id: &'a str, _size: u32) -> BoxFuture<'a, Result<Bytes>> {
        let name = self.display_name();
        Box::pin(std::future::ready(Err(anyhow!(
            "{name} does not provide cover art"
        ))))
    }

    fn artists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Artist>>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    fn artist<'a>(&'a self, _artist_id: &'a str) -> BoxFuture<'a, Result<(Artist, Vec<Album>)>> {
        let name = self.display_name();
        Box::pin(std::future::ready(Err(anyhow!(
            "{name} does not support artist lookup"
        ))))
    }

    fn artist_info<'a>(&'a self, _artist_id: &'a str) -> BoxFuture<'a, Result<ArtistInfo>> {
        Box::pin(std::future::ready(Ok(ArtistInfo::default())))
    }

    fn top_songs<'a>(&'a self, _artist_name: &'a str, _count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    /// Top songs for a specific artist, allowing [`crate::omni::OmniBackend`] to
    /// route directly to the child owning `artist_id`.
    fn artist_top_songs<'a>(
        &'a self,
        _artist_id: &'a str,
        artist_name: &'a str,
        count: usize,
    ) -> BoxFuture<'a, Result<Vec<Song>>> {
        self.top_songs(artist_name, count)
    }

    fn album<'a>(&'a self, _album_id: &'a str) -> BoxFuture<'a, Result<(Album, Vec<Song>)>> {
        let name = self.display_name();
        Box::pin(std::future::ready(Err(anyhow!(
            "{name} does not support album lookup"
        ))))
    }

    fn album_list<'a>(
        &'a self,
        _list: AlbumList,
        _size: usize,
        _offset: usize,
    ) -> BoxFuture<'a, Result<Vec<Album>>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    /// Album shelf query with optional Omni `source` (`profile_id`) filter and
    /// an accurate `more` pagination flag.
    fn album_list_filtered<'a>(
        &'a self,
        list: AlbumList,
        size: usize,
        offset: usize,
        _source: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(Vec<Album>, bool)>> {
        Box::pin(async move {
            let albums = self.album_list(list, size, offset).await?;
            let more = size > 0 && albums.len() >= size;
            Ok((albums, more))
        })
    }

    fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    fn playlist_songs<'a>(&'a self, _playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
        Box::pin(std::future::ready(Ok(Found::default())))
    }

    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Found>> {
        self.search_page(query, 0, 20, 0, 20, 0, 50)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_page<'a>(
        &'a self,
        _query: &'a str,
        _artist_offset: usize,
        _artist_count: usize,
        _album_offset: usize,
        _album_count: usize,
        _song_offset: usize,
        _song_count: usize,
    ) -> BoxFuture<'a, Result<Found>> {
        Box::pin(std::future::ready(Ok(Found::default())))
    }

    /// Paginated search with optional Omni `source` (`profile_id`) filter.
    #[allow(clippy::too_many_arguments)]
    fn search_page_filtered<'a>(
        &'a self,
        query: &'a str,
        artist_offset: usize,
        artist_count: usize,
        album_offset: usize,
        album_count: usize,
        song_offset: usize,
        song_count: usize,
        _source: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Found>> {
        self.search_page(
            query,
            artist_offset,
            artist_count,
            album_offset,
            album_count,
            song_offset,
            song_count,
        )
    }

    fn stations<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Station>>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    fn similar_songs<'a>(&'a self, _id: &'a str, _count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    fn set_starred<'a>(&'a self, _kind: StarKind, _id: &'a str, _on: bool) -> BoxFuture<'a, Result<()>> {
        let name = self.display_name();
        Box::pin(std::future::ready(Err(anyhow!(
            "{name} does not support starring items"
        ))))
    }

    fn scrobble<'a>(&'a self, _song_id: &'a str, _submission: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// Providers compiled into this build of `velplay-core`.
pub fn builtin_providers() -> Vec<ProviderDescriptor> {
    vec![
        #[cfg(feature = "backend-subsonic")]
        ProviderDescriptor {
            id: "subsonic".to_owned(),
            name: "Subsonic / Navidrome".to_owned(),
            auth: AuthKind::Credentials,
            capabilities: BackendCapabilities::all(),
        },
        #[cfg(feature = "backend-local")]
        crate::local::descriptor(),
        #[cfg(feature = "backend-jellyfin")]
        crate::jellyfin::descriptor(),
        #[cfg(feature = "backend-plex")]
        crate::plex::descriptor(),
        #[cfg(feature = "backend-radio")]
        crate::radio::descriptor(),
        #[cfg(feature = "backend-ytmusic")]
        crate::ytmusic::descriptor(),
    ]
}

#[cfg(feature = "backend-subsonic")]
impl MusicBackend for crate::subsonic::Client {
    fn id(&self) -> &'static str {
        "subsonic"
    }

    fn display_name(&self) -> &'static str {
        "Subsonic"
    }

    fn cache_key(&self) -> String {
        crate::subsonic::Client::cache_key(self).to_owned()
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::all()
    }

    fn open_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
        Box::pin(async move {
            let response = self.stream(&song.id).await?;
            Ok(AudioSource::Http {
                response,
                suffix: song.suffix.clone(),
                mime: song.content_type.clone(),
                live: false,
            })
        })
    }

    fn open_station<'a>(&'a self, station: &'a Station) -> BoxFuture<'a, Result<AudioSource>> {
        Box::pin(async move {
            let response = self.radio_stream(&station.stream_url).await?;
            let mime = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            Ok(AudioSource::Http {
                response,
                suffix: None,
                mime,
                live: true,
            })
        })
    }

    fn cover_art<'a>(&'a self, id: &'a str, size: u32) -> BoxFuture<'a, Result<Bytes>> {
        Box::pin(crate::subsonic::Client::cover_art(self, id, size))
    }

    fn artists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Artist>>> {
        Box::pin(crate::subsonic::Client::artists(self))
    }

    fn artist<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<(Artist, Vec<Album>)>> {
        Box::pin(crate::subsonic::Client::artist(self, artist_id))
    }

    fn artist_info<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<ArtistInfo>> {
        Box::pin(crate::subsonic::Client::artist_info(self, artist_id))
    }

    fn top_songs<'a>(&'a self, artist_name: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(crate::subsonic::Client::top_songs(self, artist_name, count))
    }

    fn album<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<(Album, Vec<Song>)>> {
        Box::pin(crate::subsonic::Client::album(self, album_id))
    }

    fn album_list<'a>(
        &'a self,
        list: AlbumList,
        size: usize,
        offset: usize,
    ) -> BoxFuture<'a, Result<Vec<Album>>> {
        Box::pin(crate::subsonic::Client::album_list(self, list, size, offset))
    }

    fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
        Box::pin(crate::subsonic::Client::playlists(self))
    }

    fn playlist_songs<'a>(&'a self, playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(crate::subsonic::Client::playlist_songs(self, playlist_id))
    }

    fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
        Box::pin(crate::subsonic::Client::starred(self))
    }

    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Found>> {
        Box::pin(crate::subsonic::Client::search(self, query))
    }

    fn search_page<'a>(
        &'a self,
        query: &'a str,
        artist_offset: usize,
        artist_count: usize,
        album_offset: usize,
        album_count: usize,
        song_offset: usize,
        song_count: usize,
    ) -> BoxFuture<'a, Result<Found>> {
        Box::pin(crate::subsonic::Client::search_page(
            self,
            query,
            artist_offset,
            artist_count,
            album_offset,
            album_count,
            song_offset,
            song_count,
        ))
    }

    fn stations<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Station>>> {
        Box::pin(crate::subsonic::Client::stations(self))
    }

    fn similar_songs<'a>(&'a self, id: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(crate::subsonic::Client::similar_songs(self, id, count))
    }

    fn set_starred<'a>(&'a self, kind: StarKind, id: &'a str, on: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(crate::subsonic::Client::set_starred(self, kind, id, on))
    }

    fn scrobble<'a>(&'a self, song_id: &'a str, submission: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(crate::subsonic::Client::scrobble(self, song_id, submission))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::fake::FakeAudio;
    use crate::control::{Command, ControlEvent, Dispatch, Kind, Response, Target, dispatch, finish};
    use crate::engine::Engine;
    use crate::library::{MixSeed, SongSource};
    use crate::queue::MemoryQueueStore;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct TestPcm {
        samples: Vec<f32>,
        pos: usize,
        sample_rate: u32,
        channels: u16,
    }

    impl PcmSource for TestPcm {
        fn channels(&self) -> u16 {
            self.channels
        }

        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }

        fn total_duration(&self) -> Option<Duration> {
            let frames = self.samples.len() as u64 / self.channels.max(1) as u64;
            Some(Duration::from_secs_f64(
                frames as f64 / self.sample_rate.max(1) as f64,
            ))
        }

        fn next_sample(&mut self) -> Option<f32> {
            let s = *self.samples.get(self.pos)?;
            self.pos += 1;
            Some(s)
        }
    }

    struct TestControl {
        cancelled: AtomicBool,
        title: Option<String>,
    }

    impl StreamControl for TestControl {
        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }

        fn live_title(&self) -> Option<String> {
            self.title.clone()
        }
    }

    struct MockBackend {
        cache_key: String,
        songs: Vec<Song>,
        album: Album,
        artist: Artist,
        playlists: Vec<Playlist>,
        stations: Vec<Station>,
        scrobbles: Mutex<Vec<(String, bool)>>,
        stars: Mutex<Vec<(StarKind, String, bool)>>,
        cover_fetches: AtomicUsize,
    }

    impl MockBackend {
        fn new(cache_key: impl Into<String>) -> Self {
            let s1 = Song {
                id: "m-s1".into(),
                title: "Mock Song One".into(),
                artist: "Mock Artist".into(),
                album: "Mock Album".into(),
                track: Some(1),
                disc_number: Some(1),
                duration: 120,
                suffix: Some("pcm".into()),
                content_type: None,
                bit_rate: None,
                sampling_rate: Some(44_100),
                bit_depth: None,
                album_id: Some("m-al1".into()),
                artist_id: Some("m-ar1".into()),
                starred: false,
                cover_art: Some("al-42".into()),
                source: None,
            };
            let s2 = Song {
                id: "m-s2".into(),
                title: "Mock Song Two".into(),
                track: Some(2),
                ..s1.clone()
            };
            Self {
                cache_key: cache_key.into(),
                songs: vec![s1, s2],
                album: Album {
                    id: "m-al1".into(),
                    name: "Mock Album".into(),
                    artist: "Mock Artist".into(),
                    artist_id: Some("m-ar1".into()),
                    year: Some(2025),
                    song_count: 2,
                    duration: 240,
                    starred: false,
                    cover_art: Some("al-42".into()),
                    source: None,
                },
                artist: Artist {
                    id: "m-ar1".into(),
                    name: "Mock Artist".into(),
                    album_count: 1,
                    starred: false,
                    cover_art: None,
                    source: None,
                },
                playlists: vec![Playlist {
                    id: "m-pl1".into(),
                    name: "Focus".into(),
                    song_count: 2,
                    source: None,
                }],
                stations: vec![Station {
                    id: "m-st1".into(),
                    name: "Mock FM".into(),
                    stream_url: "mock://fm".into(),
                    source: None,
                }],
                scrobbles: Mutex::new(Vec::new()),
                stars: Mutex::new(Vec::new()),
                cover_fetches: AtomicUsize::new(0),
            }
        }
    }

    impl MusicBackend for MockBackend {
        fn id(&self) -> &'static str {
            "mock"
        }

        fn display_name(&self) -> &'static str {
            "Mock Backend"
        }

        fn cache_key(&self) -> String {
            self.cache_key.clone()
        }

        fn capabilities(&self) -> BackendCapabilities {
            BackendCapabilities {
                radio: true,
                ..BackendCapabilities::all()
            }
        }

        fn open_song<'a>(&'a self, _song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
            let pcm = TestPcm {
                samples: vec![0.25; 512],
                pos: 0,
                sample_rate: 44_100,
                channels: 2,
            };
            let ctrl = Arc::new(TestControl {
                cancelled: AtomicBool::new(false),
                title: None,
            });
            Box::pin(std::future::ready(Ok(AudioSource::Pcm {
                source: Box::new(pcm),
                control: Some(ctrl),
            })))
        }

        fn cover_art<'a>(&'a self, _id: &'a str, _size: u32) -> BoxFuture<'a, Result<Bytes>> {
            self.cover_fetches.fetch_add(1, Ordering::SeqCst);
            // Minimal PNG magic header so covers::extension picks `.png`.
            Box::pin(std::future::ready(Ok(Bytes::from_static(
                b"\x89PNG\r\n\x1a\nmock-png-bytes",
            ))))
        }

        fn album<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<(Album, Vec<Song>)>> {
            let res = if album_id == self.album.id {
                Ok((self.album.clone(), self.songs.clone()))
            } else {
                Err(anyhow!("unknown album {album_id}"))
            };
            Box::pin(std::future::ready(res))
        }

        fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
            Box::pin(std::future::ready(Ok(self.playlists.clone())))
        }

        fn playlist_songs<'a>(&'a self, playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
            let songs = if playlist_id == "m-pl1" {
                self.songs.clone()
            } else {
                Vec::new()
            };
            Box::pin(std::future::ready(Ok(songs)))
        }

        fn search_page<'a>(
            &'a self,
            query: &'a str,
            _artist_offset: usize,
            _artist_count: usize,
            _album_offset: usize,
            _album_count: usize,
            _song_offset: usize,
            _song_count: usize,
        ) -> BoxFuture<'a, Result<Found>> {
            let q = query.to_lowercase();
            let found = Found {
                artists: [self.artist.clone()]
                    .into_iter()
                    .filter(|a| a.name.to_lowercase().contains(&q))
                    .collect(),
                albums: [self.album.clone()]
                    .into_iter()
                    .filter(|a| a.name.to_lowercase().contains(&q))
                    .collect(),
                songs: self
                    .songs
                    .iter()
                    .filter(|s| s.title.to_lowercase().contains(&q))
                    .cloned()
                    .collect(),
            };
            Box::pin(std::future::ready(Ok(found)))
        }

        fn stations<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Station>>> {
            Box::pin(std::future::ready(Ok(self.stations.clone())))
        }

        fn similar_songs<'a>(&'a self, _id: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
            let mut list = self.songs.clone();
            list.truncate(count);
            Box::pin(std::future::ready(Ok(list)))
        }

        fn set_starred<'a>(&'a self, kind: StarKind, id: &'a str, on: bool) -> BoxFuture<'a, Result<()>> {
            self.stars
                .lock()
                .unwrap()
                .push((kind, id.to_owned(), on));
            Box::pin(std::future::ready(Ok(())))
        }

        fn scrobble<'a>(&'a self, song_id: &'a str, submission: bool) -> BoxFuture<'a, Result<()>> {
            self.scrobbles
                .lock()
                .unwrap()
                .push((song_id.to_owned(), submission));
            Box::pin(std::future::ready(Ok(())))
        }
    }

    #[tokio::test]
    async fn mock_backend_works_end_to_end_with_engine_and_control() {
        let mock = Arc::new(MockBackend::new("mock-e2e"));
        let backend: Arc<dyn MusicBackend> = Arc::clone(&mock) as Arc<dyn MusicBackend>;
        let audio = FakeAudio::new();
        let mut engine =
            Engine::with_adapters(Box::new(audio.clone()), Box::new(MemoryQueueStore::empty()));

        // Drive Engine::play_from through Effect::run_backend (zero Subsonic code).
        engine.play_from(SongSource::Album("m-al1".into()), false);
        loop {
            let effects = engine.take_effects();
            if effects.is_empty() {
                break;
            }
            for effect in effects {
                if let Some(outcome) = effect.run_backend(Arc::clone(&backend)).await {
                    engine.apply(outcome);
                }
            }
        }
        assert_eq!(audio.current_id().as_deref(), Some("m-s1"));
        assert_eq!(engine.queue().songs.len(), 2);
        assert_eq!(
            mock.scrobbles.lock().unwrap().as_slice(),
            &[("m-s1".to_owned(), false)]
        );

        // Drive Engine::start_mix through Effect::run_backend.
        engine.start_mix(MixSeed::song(&mock.songs[0]));
        loop {
            let effects = engine.take_effects();
            if effects.is_empty() {
                break;
            }
            for effect in effects {
                if let Some(outcome) = effect.run_backend(Arc::clone(&backend)).await {
                    engine.apply(outcome);
                }
            }
        }
        assert!(engine.queue().mix.is_some());

        // Drive PendingCommand::resolve_backend for Search, Playlists, Stations, and Star.
        let Dispatch::Pending(pending) = dispatch(
            Command::Search {
                query: "mock".into(),
            },
            &mut engine,
        ) else {
            panic!("expected pending search");
        };
        let out = finish(pending.resolve_backend(Arc::clone(&backend)).await, &mut engine);
        assert!(matches!(out.response, Response::Found(ref f) if f.songs.len() == 2));

        let Dispatch::Pending(pending) = dispatch(Command::Playlists, &mut engine) else {
            panic!("expected pending playlists");
        };
        let out = finish(pending.resolve_backend(Arc::clone(&backend)).await, &mut engine);
        assert!(matches!(out.response, Response::Playlists { ref playlists } if playlists.len() == 1));

        let Dispatch::Pending(pending) = dispatch(Command::Stations, &mut engine) else {
            panic!("expected pending stations");
        };
        let out = finish(pending.resolve_backend(Arc::clone(&backend)).await, &mut engine);
        assert!(matches!(out.response, Response::Stations { ref stations } if stations.len() == 1));

        let Dispatch::Pending(pending) = dispatch(
            Command::Star {
                target: Some(Target {
                    kind: Kind::Album,
                    query: "mock album".into(),
                }),
                on: true,
            },
            &mut engine,
        ) else {
            panic!("expected pending star");
        };
        let out = finish(pending.resolve_backend(Arc::clone(&backend)).await, &mut engine);
        assert_eq!(
            out.events,
            vec![ControlEvent::Starred {
                kind: StarKind::Album,
                id: "m-al1".into(),
                on: true,
            }]
        );
        assert_eq!(
            mock.stars.lock().unwrap().as_slice(),
            &[(StarKind::Album, "m-al1".to_owned(), true)]
        );
    }

    #[tokio::test]
    async fn mock_backend_covers_fetch_from_preserves_short_ids_and_hashes_long_urls() {
        let key = format!("velplay-mock-covers-test-{}", std::process::id());
        let mock = MockBackend::new(key.clone());

        let short_id = "al-42";
        let short_path = crate::covers::fetch_from(&mock, short_id).await.unwrap();
        assert_eq!(short_path.file_name().unwrap(), "al-42.png");
        assert_eq!(crate::covers::cached_for(&mock, short_id), Some(short_path.clone()));
        assert_eq!(mock.cover_fetches.load(Ordering::SeqCst), 1);

        // Second fetch must hit disk cache without invoking backend::cover_art again.
        let cached_again = crate::covers::fetch_from(&mock, short_id).await.unwrap();
        assert_eq!(cached_again, short_path);
        assert_eq!(mock.cover_fetches.load(Ordering::SeqCst), 1);

        // >64-char CDN URL is deterministically MD5-hashed as `h-<hex>`.
        let long_url = "https://cdn.example.invalid/art/0123456789abcdef0123456789abcdef/cover_large.jpg?sig=abcdef";
        assert!(long_url.len() > 64);
        let expected_stem = format!("h-{:x}", md5::compute(long_url.as_bytes()));
        let long_path = crate::covers::fetch_from(&mock, long_url).await.unwrap();
        assert_eq!(
            long_path.file_stem().and_then(|s| s.to_str()),
            Some(expected_stem.as_str())
        );
        assert_eq!(long_path.extension().and_then(|s| s.to_str()), Some("png"));
        assert_eq!(crate::covers::cached_for(&mock, long_url), Some(long_path.clone()));
        assert_eq!(mock.cover_fetches.load(Ordering::SeqCst), 2);

        // Second fetch of the long URL also hits disk cache.
        let long_again = crate::covers::fetch_from(&mock, long_url).await.unwrap();
        assert_eq!(long_again, long_path);
        assert_eq!(mock.cover_fetches.load(Ordering::SeqCst), 2);

        if let Some(dir) = short_path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn capabilities_and_provider_descriptor_serde_and_builtins() {
        assert_eq!(BackendCapabilities::default(), BackendCapabilities::all());
        assert_ne!(BackendCapabilities::all(), BackendCapabilities::none());

        // Empty JSON defaults all capability flags to true for backward compat.
        let caps: BackendCapabilities = serde_json::from_str("{}").unwrap();
        assert_eq!(caps, BackendCapabilities::all());

        let partial: BackendCapabilities =
            serde_json::from_str(r#"{"radio":false,"scrobble":false}"#).unwrap();
        assert!(!partial.radio);
        assert!(!partial.scrobble);
        assert!(partial.search);

        let desc = ProviderDescriptor {
            id: "spotify".into(),
            name: "Spotify".into(),
            auth: AuthKind::OAuthPkce,
            capabilities: partial,
        };
        let wire = serde_json::to_string(&desc).unwrap();
        assert!(wire.contains(r#""auth":"oauth-pkce""#), "got: {wire}");
        let back: ProviderDescriptor = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, desc);

        let builtins = builtin_providers();
        let expected_count = usize::from(cfg!(feature = "backend-subsonic"))
            + usize::from(cfg!(feature = "backend-local"))
            + usize::from(cfg!(feature = "backend-jellyfin"))
            + usize::from(cfg!(feature = "backend-plex"))
            + usize::from(cfg!(feature = "backend-radio"))
            + usize::from(cfg!(feature = "backend-ytmusic"));

        #[cfg(feature = "backend-subsonic")]
        assert!(
            builtins
                .iter()
                .any(|p| p.id == "subsonic" && p.auth == AuthKind::Credentials)
        );
        #[cfg(not(feature = "backend-subsonic"))]
        assert!(!builtins.iter().any(|p| p.id == "subsonic"));

        #[cfg(feature = "backend-local")]
        assert!(
            builtins
                .iter()
                .any(|p| p.id == "local" && p.auth == AuthKind::LocalPath)
        );
        #[cfg(not(feature = "backend-local"))]
        assert!(!builtins.iter().any(|p| p.id == "local"));

        #[cfg(feature = "backend-jellyfin")]
        assert!(
            builtins
                .iter()
                .any(|p| p.id == "jellyfin" && p.auth == AuthKind::Credentials)
        );
        #[cfg(not(feature = "backend-jellyfin"))]
        assert!(!builtins.iter().any(|p| p.id == "jellyfin"));

        #[cfg(feature = "backend-plex")]
        assert!(
            builtins
                .iter()
                .any(|p| p.id == "plex" && p.auth == AuthKind::Token)
        );
        #[cfg(not(feature = "backend-plex"))]
        assert!(!builtins.iter().any(|p| p.id == "plex"));

        #[cfg(feature = "backend-radio")]
        assert!(
            builtins
                .iter()
                .any(|p| p.id == "radio" && p.auth == AuthKind::None)
        );
        #[cfg(not(feature = "backend-radio"))]
        assert!(!builtins.iter().any(|p| p.id == "radio"));

        #[cfg(feature = "backend-ytmusic")]
        assert!(
            builtins
                .iter()
                .any(|p| p.id == "ytmusic" && p.auth == AuthKind::Token)
        );
        #[cfg(not(feature = "backend-ytmusic"))]
        assert!(!builtins.iter().any(|p| p.id == "ytmusic"));

        assert_eq!(builtins.len(), expected_count);
    }
}
