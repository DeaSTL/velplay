//! Local filesystem music library backend.
//!
//! Scans a user-specified directory tree for audio files and `.m3u`/`.m3u8`
//! playlists, extracts metadata and technical audio parameters via Symphonia,
//! resolves folder or embedded cover art, and persists starred items in a
//! per-library JSON file under the user's state directory.

use crate::backend::{
    AudioSource, AuthKind, BackendCapabilities, BoxFuture, MusicBackend, ProviderDescriptor,
};
use crate::model::{Album, AlbumList, Artist, ArtistInfo, Found, Playlist, Song, StarKind};
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;
use symphonia::core::codecs::CODEC_TYPE_NULL;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey};
use symphonia::core::probe::Hint;

const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "m4a", "mp4", "ogg", "oga", "wav", "alac", "aiff", "aif",
];

const PLAYLIST_EXTENSIONS: &[&str] = &["m3u", "m3u8"];

const COVER_STEMS: &[&str] = &["cover", "folder", "front", "album"];
const COVER_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];

static STARRED_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Capabilities supported by [`LocalBackend`].
pub const fn capabilities() -> BackendCapabilities {
    BackendCapabilities {
        browse_home: true,
        browse_artists: true,
        browse_albums: true,
        playlists: true,
        starred: true,
        radio: false,
        search: true,
        similar_mix: true,
        scrobble: false,
        warm_prefetch: false,
    }
}

/// Static descriptor for the local filesystem provider.
pub fn descriptor() -> ProviderDescriptor {
    ProviderDescriptor {
        id: "local".to_owned(),
        name: "Local Library".to_owned(),
        auth: AuthKind::LocalPath,
        capabilities: capabilities(),
    }
}

/// Expands a leading `~` or `~/` using the current user's home directory.
pub fn expand_path(raw: &str) -> PathBuf {
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Parses one or more directory paths separated by newlines or `;`, trimming
/// whitespace, filtering empty segments, and expanding leading `~`.
pub fn parse_paths(raw: &str) -> Vec<PathBuf> {
    raw.split(['\n', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_path)
        .collect()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StarredState {
    #[serde(default)]
    songs: HashSet<String>,
    #[serde(default)]
    albums: HashSet<String>,
    #[serde(default)]
    artists: HashSet<String>,
}

struct AlbumRecord {
    album: Album,
    song_ids: Vec<String>,
    mtime: SystemTime,
    genres: HashSet<String>,
}

struct ArtistRecord {
    artist: Artist,
    album_ids: Vec<String>,
    genres: HashSet<String>,
}

struct SongRecord {
    song: Song,
    path: PathBuf,
    genre: Option<String>,
    album_artist: String,
}

struct PlaylistRecord {
    playlist: Playlist,
    song_ids: Vec<String>,
}

struct LocalInner {
    roots: Vec<PathBuf>,
    cache_key: String,
    starred_path: Option<PathBuf>,
    starred: RwLock<StarredState>,
    starred_write_lock: Mutex<()>,

    artists: Vec<ArtistRecord>,
    artist_index: HashMap<String, usize>,

    albums: Vec<AlbumRecord>,
    album_index: HashMap<String, usize>,

    songs: Vec<SongRecord>,
    song_index: HashMap<String, usize>,

    playlists: Vec<PlaylistRecord>,
    playlist_index: HashMap<String, usize>,

    cover_paths: HashMap<String, PathBuf>,
}

/// Local filesystem music library backend.
///
/// Cheaply cloneable via an internal `Arc`.
#[derive(Clone)]
pub struct LocalBackend(Arc<LocalInner>);

impl std::fmt::Debug for LocalBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalBackend")
            .field("roots", &self.0.roots)
            .field("cache_key", &self.0.cache_key)
            .field("artists", &self.0.artists.len())
            .field("albums", &self.0.albums.len())
            .field("songs", &self.0.songs.len())
            .field("playlists", &self.0.playlists.len())
            .finish()
    }
}

impl LocalBackend {
    /// Scans `root` on a blocking thread pool and returns a ready backend.
    pub async fn open(root: impl Into<PathBuf>) -> Result<Self> {
        Self::open_many(vec![root.into()]).await
    }

    /// Scans all directories in `roots` on a blocking thread pool and returns a ready backend.
    pub async fn open_many(roots: Vec<PathBuf>) -> Result<Self> {
        tokio::task::spawn_blocking(move || Self::open_many_blocking(roots, None))
            .await
            .context("local library scan task panicked")?
    }

    /// Synchronously validates and scans `root`.
    ///
    /// When `state_dir` is `Some`, starred state JSON is persisted inside that
    /// directory instead of the default `$XDG_STATE_HOME/velplay` directory.
    pub fn open_blocking(root: PathBuf, state_dir: Option<PathBuf>) -> Result<Self> {
        Self::open_many_blocking(vec![root], state_dir)
    }

    /// Synchronously validates and scans all directories in `roots`.
    ///
    /// Roots are canonicalized and deduplicated while preserving order. At least
    /// one valid, readable directory is required.
    pub fn open_many_blocking(roots: Vec<PathBuf>, state_dir: Option<PathBuf>) -> Result<Self> {
        if roots.is_empty() {
            bail!("local library requires at least one directory");
        }

        let mut canonical_roots: Vec<PathBuf> = Vec::with_capacity(roots.len());
        let mut seen: HashSet<PathBuf> = HashSet::new();

        for root in roots {
            let expanded = root.to_str().map(expand_path).unwrap_or(root);
            if expanded.as_os_str().is_empty() {
                continue;
            }
            let meta = std::fs::metadata(&expanded).with_context(|| {
                format!(
                    "local library path does not exist or is unreadable: {}",
                    expanded.display()
                )
            })?;
            if !meta.is_dir() {
                bail!(
                    "local library path is not a directory: {}",
                    expanded.display()
                );
            }
            // Verify directory readability up front.
            std::fs::read_dir(&expanded).with_context(|| {
                format!(
                    "local library directory is not readable: {}",
                    expanded.display()
                )
            })?;

            let canonical = std::fs::canonicalize(&expanded)
                .with_context(|| format!("couldn't canonicalize {}", expanded.display()))?;
            if seen.insert(canonical.clone()) {
                canonical_roots.push(canonical);
            }
        }

        if canonical_roots.is_empty() {
            bail!("local library requires at least one directory");
        }

        let cache_key = compute_cache_key(&canonical_roots);

        let starred_path = match state_dir {
            Some(dir) => Some(dir.join(format!("local-starred-{cache_key}.json"))),
            None => dirs::state_dir()
                .or_else(dirs::data_local_dir)
                .map(|d| d.join("velplay").join(format!("local-starred-{cache_key}.json"))),
        };

        let starred = starred_path
            .as_deref()
            .and_then(load_starred)
            .unwrap_or_default();

        let catalog = scan_library(&canonical_roots);

        Ok(Self(Arc::new(LocalInner {
            roots: canonical_roots,
            cache_key,
            starred_path,
            starred: RwLock::new(starred),
            starred_write_lock: Mutex::new(()),
            artists: catalog.artists,
            artist_index: catalog.artist_index,
            albums: catalog.albums,
            album_index: catalog.album_index,
            songs: catalog.songs,
            song_index: catalog.song_index,
            playlists: catalog.playlists,
            playlist_index: catalog.playlist_index,
            cover_paths: catalog.cover_paths,
        })))
    }

    /// Primary canonical root directory of this local music library.
    pub fn root(&self) -> &Path {
        &self.0.roots[0]
    }

    /// All canonical root directories of this local music library.
    pub fn roots(&self) -> &[PathBuf] {
        &self.0.roots
    }

    fn song_with_star(&self, song: &Song, starred: &StarredState) -> Song {
        let mut s = song.clone();
        s.starred = starred.songs.contains(&s.id);
        s
    }

    fn album_with_star(&self, album: &Album, starred: &StarredState) -> Album {
        let mut a = album.clone();
        a.starred = starred.albums.contains(&a.id);
        a
    }

    fn artist_with_star(&self, artist: &Artist, starred: &StarredState) -> Artist {
        let mut a = artist.clone();
        a.starred = starred.artists.contains(&a.id);
        a
    }

    fn resolve_cover_path(&self, id: &str, rel: &str) -> Result<PathBuf> {
        if let Some(known) = self.0.cover_paths.get(id) {
            return Ok(known.clone());
        }
        let (root, inner_rel) = if self.0.roots.len() > 1
            && let Some((prefix, rest)) = rel.split_once('/')
            && let Some(idx_str) = prefix.strip_prefix('r')
            && !idx_str.is_empty()
            && idx_str.bytes().all(|b| b.is_ascii_digit())
            && let Ok(idx) = idx_str.parse::<usize>()
            && let Some(r) = self.0.roots.get(idx)
        {
            (r.as_path(), rest)
        } else {
            (self.0.roots[0].as_path(), rel)
        };
        validate_relative_path(inner_rel)?;
        let candidate = root.join(inner_rel);
        let canon = std::fs::canonicalize(&candidate)
            .with_context(|| format!("cover file not found: {}", candidate.display()))?;
        if !canon.starts_with(root) {
            bail!("cover path escapes library root");
        }
        Ok(canon)
    }
}

impl MusicBackend for LocalBackend {
    fn id(&self) -> &'static str {
        "local"
    }

    fn display_name(&self) -> &'static str {
        "Local Library"
    }

    fn cache_key(&self) -> String {
        self.0.cache_key.clone()
    }

    fn capabilities(&self) -> BackendCapabilities {
        capabilities()
    }

    fn open_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
        Box::pin(async move {
            let Some(&idx) = self.0.song_index.get(&song.id) else {
                bail!("song not found in local library: {}", song.id);
            };
            let record = &self.0.songs[idx];
            let path = record.path.clone();
            let suffix = song.suffix.clone().or_else(|| record.song.suffix.clone());

            let exists = tokio::fs::metadata(&path)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false);
            if !exists {
                bail!("audio file no longer exists: {}", path.display());
            }

            Ok(AudioSource::File {
                path,
                suffix,
                mime: None,
            })
        })
    }

    fn cover_art<'a>(&'a self, id: &'a str, _size: u32) -> BoxFuture<'a, Result<Bytes>> {
        Box::pin(async move {
            if let Some(rel) = id.strip_prefix("file:") {
                let path = self.resolve_cover_path(id, rel)?;
                let data = tokio::fs::read(&path)
                    .await
                    .with_context(|| format!("couldn't read cover art {}", path.display()))?;
                return Ok(Bytes::from(data));
            }
            if let Some(rel) = id.strip_prefix("embed:") {
                let path = self.resolve_cover_path(id, rel)?;
                let rel_owned = rel.to_owned();
                let data = tokio::task::spawn_blocking(move || extract_embedded_cover(&path))
                    .await
                    .context("cover extraction task panicked")??;
                return data
                    .map(Bytes::from)
                    .ok_or_else(|| anyhow!("no embedded cover art in {rel_owned}"));
            }
            bail!("unknown local cover art id: {id}")
        })
    }

    fn artists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Artist>>> {
        let starred = self.0.starred.read().unwrap_or_else(|e| e.into_inner());
        let list = self
            .0
            .artists
            .iter()
            .map(|r| self.artist_with_star(&r.artist, &starred))
            .collect();
        Box::pin(std::future::ready(Ok(list)))
    }

    fn artist<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<(Artist, Vec<Album>)>> {
        let res = match self.0.artist_index.get(artist_id) {
            Some(&idx) => {
                let starred = self.0.starred.read().unwrap_or_else(|e| e.into_inner());
                let rec = &self.0.artists[idx];
                let artist = self.artist_with_star(&rec.artist, &starred);
                let albums = rec
                    .album_ids
                    .iter()
                    .filter_map(|aid| self.0.album_index.get(aid))
                    .map(|&aidx| self.album_with_star(&self.0.albums[aidx].album, &starred))
                    .collect();
                Ok((artist, albums))
            }
            None => Err(anyhow!("unknown artist: {artist_id}")),
        };
        Box::pin(std::future::ready(res))
    }

    fn artist_info<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<ArtistInfo>> {
        let mut info = ArtistInfo::default();
        if let Some(&idx) = self.0.artist_index.get(artist_id) {
            let target_genres = &self.0.artists[idx].genres;
            if !target_genres.is_empty() {
                let starred = self.0.starred.read().unwrap_or_else(|e| e.into_inner());
                info.similar_artist = self
                    .0
                    .artists
                    .iter()
                    .enumerate()
                    .filter(|(i, other)| {
                        *i != idx && other.genres.iter().any(|g| target_genres.contains(g))
                    })
                    .take(8)
                    .map(|(_, other)| self.artist_with_star(&other.artist, &starred))
                    .collect();
            }
        }
        Box::pin(std::future::ready(Ok(info)))
    }

    fn top_songs<'a>(
        &'a self,
        artist_name: &'a str,
        count: usize,
    ) -> BoxFuture<'a, Result<Vec<Song>>> {
        let target = artist_name.trim().to_lowercase();
        let starred = self.0.starred.read().unwrap_or_else(|e| e.into_inner());
        let mut matches: Vec<&SongRecord> = self
            .0
            .songs
            .iter()
            .filter(|r| {
                r.song.artist.to_lowercase() == target || r.album_artist.to_lowercase() == target
            })
            .collect();
        // Surface starred tracks first while preserving deterministic album/track order.
        matches.sort_by_key(|r| !starred.songs.contains(&r.song.id));
        let songs = matches
            .into_iter()
            .take(count)
            .map(|r| self.song_with_star(&r.song, &starred))
            .collect();
        Box::pin(std::future::ready(Ok(songs)))
    }

    fn album<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<(Album, Vec<Song>)>> {
        let res = match self.0.album_index.get(album_id) {
            Some(&idx) => {
                let starred = self.0.starred.read().unwrap_or_else(|e| e.into_inner());
                let rec = &self.0.albums[idx];
                let album = self.album_with_star(&rec.album, &starred);
                let songs = rec
                    .song_ids
                    .iter()
                    .filter_map(|sid| self.0.song_index.get(sid))
                    .map(|&sidx| self.song_with_star(&self.0.songs[sidx].song, &starred))
                    .collect();
                Ok((album, songs))
            }
            None => Err(anyhow!("unknown album: {album_id}")),
        };
        Box::pin(std::future::ready(res))
    }

    fn album_list<'a>(
        &'a self,
        list: AlbumList,
        size: usize,
        offset: usize,
    ) -> BoxFuture<'a, Result<Vec<Album>>> {
        let starred = self.0.starred.read().unwrap_or_else(|e| e.into_inner());
        let mut indices: Vec<usize> = (0..self.0.albums.len()).collect();

        match list {
            AlbumList::Newest | AlbumList::Recent => {
                indices.sort_by(|&a, &b| {
                    let ra = &self.0.albums[a];
                    let rb = &self.0.albums[b];
                    rb.mtime
                        .cmp(&ra.mtime)
                        .then_with(|| cmp_case_insensitive(&ra.album.name, &rb.album.name))
                        .then_with(|| ra.album.id.cmp(&rb.album.id))
                });
            }
            AlbumList::Frequent => {
                indices.sort_by(|&a, &b| {
                    let ra = &self.0.albums[a];
                    let rb = &self.0.albums[b];
                    rb.album
                        .song_count
                        .cmp(&ra.album.song_count)
                        .then_with(|| cmp_case_insensitive(&ra.album.name, &rb.album.name))
                        .then_with(|| ra.album.id.cmp(&rb.album.id))
                });
            }
            AlbumList::Random => {
                indices.shuffle(&mut rand::rng());
            }
            AlbumList::Alphabetical => {
                indices.sort_by(|&a, &b| {
                    let ra = &self.0.albums[a];
                    let rb = &self.0.albums[b];
                    cmp_case_insensitive(&ra.album.name, &rb.album.name)
                        .then_with(|| cmp_case_insensitive(&ra.album.artist, &rb.album.artist))
                        .then_with(|| ra.album.id.cmp(&rb.album.id))
                });
            }
        }

        let page = indices
            .into_iter()
            .skip(offset)
            .take(size)
            .map(|i| self.album_with_star(&self.0.albums[i].album, &starred))
            .collect();
        Box::pin(std::future::ready(Ok(page)))
    }

    fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
        let list = self.0.playlists.iter().map(|p| p.playlist.clone()).collect();
        Box::pin(std::future::ready(Ok(list)))
    }

    fn playlist_songs<'a>(&'a self, playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
        let res = match self.0.playlist_index.get(playlist_id) {
            Some(&idx) => {
                let starred = self.0.starred.read().unwrap_or_else(|e| e.into_inner());
                let songs = self.0.playlists[idx]
                    .song_ids
                    .iter()
                    .filter_map(|sid| self.0.song_index.get(sid))
                    .map(|&sidx| self.song_with_star(&self.0.songs[sidx].song, &starred))
                    .collect();
                Ok(songs)
            }
            None => Err(anyhow!("unknown playlist: {playlist_id}")),
        };
        Box::pin(std::future::ready(res))
    }

    fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
        let starred = self.0.starred.read().unwrap_or_else(|e| e.into_inner());
        let artists = self
            .0
            .artists
            .iter()
            .filter(|r| starred.artists.contains(&r.artist.id))
            .map(|r| self.artist_with_star(&r.artist, &starred))
            .collect();
        let albums = self
            .0
            .albums
            .iter()
            .filter(|r| starred.albums.contains(&r.album.id))
            .map(|r| self.album_with_star(&r.album, &starred))
            .collect();
        let songs = self
            .0
            .songs
            .iter()
            .filter(|r| starred.songs.contains(&r.song.id))
            .map(|r| self.song_with_star(&r.song, &starred))
            .collect();
        Box::pin(std::future::ready(Ok(Found {
            artists,
            albums,
            songs,
        })))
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
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Box::pin(std::future::ready(Ok(Found::default())));
        }
        let starred = self.0.starred.read().unwrap_or_else(|e| e.into_inner());

        let artists = self
            .0
            .artists
            .iter()
            .filter(|r| r.artist.name.to_lowercase().contains(&q))
            .skip(artist_offset)
            .take(artist_count)
            .map(|r| self.artist_with_star(&r.artist, &starred))
            .collect();

        let albums = self
            .0
            .albums
            .iter()
            .filter(|r| {
                r.album.name.to_lowercase().contains(&q)
                    || r.album.artist.to_lowercase().contains(&q)
            })
            .skip(album_offset)
            .take(album_count)
            .map(|r| self.album_with_star(&r.album, &starred))
            .collect();

        let songs = self
            .0
            .songs
            .iter()
            .filter(|r| {
                r.song.title.to_lowercase().contains(&q)
                    || r.song.artist.to_lowercase().contains(&q)
                    || r.song.album.to_lowercase().contains(&q)
            })
            .skip(song_offset)
            .take(song_count)
            .map(|r| self.song_with_star(&r.song, &starred))
            .collect();

        Box::pin(std::future::ready(Ok(Found {
            artists,
            albums,
            songs,
        })))
    }

    fn similar_songs<'a>(&'a self, id: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        if count == 0 || self.0.songs.is_empty() {
            return Box::pin(std::future::ready(Ok(Vec::new())));
        }

        let mut exclude_song_id: Option<&str> = None;
        let mut seed_artist_id: Option<String> = None;
        let mut seed_artist_name: Option<String> = None;
        let mut seed_genres: HashSet<String> = HashSet::new();

        if let Some(&sidx) = self.0.song_index.get(id) {
            let rec = &self.0.songs[sidx];
            exclude_song_id = Some(&rec.song.id);
            seed_artist_id = rec.song.artist_id.clone();
            seed_artist_name = Some(rec.song.artist.to_lowercase());
            if let Some(g) = &rec.genre {
                seed_genres.insert(g.clone());
            }
        } else if let Some(&aidx) = self.0.album_index.get(id) {
            let rec = &self.0.albums[aidx];
            seed_artist_id = rec.album.artist_id.clone();
            seed_artist_name = Some(rec.album.artist.to_lowercase());
            seed_genres = rec.genres.clone();
        } else if let Some(&aridx) = self.0.artist_index.get(id) {
            let rec = &self.0.artists[aridx];
            seed_artist_id = Some(rec.artist.id.clone());
            seed_artist_name = Some(rec.artist.name.to_lowercase());
            seed_genres = rec.genres.clone();
        }

        let mut same_artist: Vec<usize> = Vec::new();
        let mut same_genre: Vec<usize> = Vec::new();
        let mut fallback: Vec<usize> = Vec::new();

        for (idx, rec) in self.0.songs.iter().enumerate() {
            if exclude_song_id == Some(rec.song.id.as_str()) {
                continue;
            }
            let artist_match = seed_artist_id
                .as_deref()
                .is_some_and(|aid| rec.song.artist_id.as_deref() == Some(aid))
                || seed_artist_name.as_deref().is_some_and(|name| {
                    rec.song.artist.to_lowercase() == name
                        || rec.album_artist.to_lowercase() == name
                });
            let genre_match = rec.genre.as_ref().is_some_and(|g| seed_genres.contains(g));

            if artist_match {
                same_artist.push(idx);
            } else if genre_match {
                same_genre.push(idx);
            } else {
                fallback.push(idx);
            }
        }

        let mut rng = rand::rng();
        same_artist.shuffle(&mut rng);
        same_genre.shuffle(&mut rng);
        fallback.shuffle(&mut rng);

        let starred = self.0.starred.read().unwrap_or_else(|e| e.into_inner());
        let songs = same_artist
            .into_iter()
            .chain(same_genre)
            .chain(fallback)
            .take(count)
            .map(|idx| self.song_with_star(&self.0.songs[idx].song, &starred))
            .collect();

        Box::pin(std::future::ready(Ok(songs)))
    }

    fn set_starred<'a>(
        &'a self,
        kind: StarKind,
        id: &'a str,
        on: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let bytes = {
                let mut starred = self.0.starred.write().unwrap_or_else(|e| e.into_inner());
                let set = match kind {
                    StarKind::Song => &mut starred.songs,
                    StarKind::Album => &mut starred.albums,
                    StarKind::Artist => &mut starred.artists,
                };
                if on {
                    set.insert(id.to_owned());
                } else {
                    set.remove(id);
                }
                serde_json::to_vec_pretty(&*starred).context("couldn't serialize starred state")?
            };

            let Some(path) = self.0.starred_path.clone() else {
                return Ok(());
            };
            let inner = Arc::clone(&self.0);
            tokio::task::spawn_blocking(move || -> Result<()> {
                let _guard = inner
                    .starred_write_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                write_atomic(&path, &bytes)
            })
            .await
            .context("starred persistence task panicked")??;
            Ok(())
        })
    }
}

struct ScannedCatalog {
    artists: Vec<ArtistRecord>,
    artist_index: HashMap<String, usize>,
    albums: Vec<AlbumRecord>,
    album_index: HashMap<String, usize>,
    songs: Vec<SongRecord>,
    song_index: HashMap<String, usize>,
    playlists: Vec<PlaylistRecord>,
    playlist_index: HashMap<String, usize>,
    cover_paths: HashMap<String, PathBuf>,
}

struct ProbedTrack {
    title: Option<String>,
    artist: Option<String>,
    album_artist: Option<String>,
    album: Option<String>,
    track: Option<u32>,
    disc_number: Option<u32>,
    year: Option<u32>,
    genre: Option<String>,
    duration: u64,
    sampling_rate: Option<u32>,
    bit_depth: Option<u8>,
    bit_rate: Option<u32>,
    has_embedded_cover: bool,
}

fn compute_cache_key(canonical_roots: &[PathBuf]) -> String {
    if canonical_roots.len() == 1 {
        format!(
            "local-{:x}",
            md5::compute(canonical_roots[0].to_string_lossy().as_bytes())
        )
    } else {
        let mut keys: Vec<String> = canonical_roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        keys.sort();
        let joined = keys.join("\n");
        format!("local-{:x}", md5::compute(joined.as_bytes()))
    }
}

fn scoped_rel_key(root_idx: usize, rel: &Path, multi_root: bool) -> String {
    let base = rel_path_key(rel);
    if multi_root {
        format!("r{root_idx}/{base}")
    } else {
        base
    }
}

fn scan_library(roots: &[PathBuf]) -> ScannedCatalog {
    let multi_root = roots.len() > 1;
    let mut audio_files: Vec<(usize, PathBuf)> = Vec::new();
    let mut playlist_files: Vec<(usize, PathBuf)> = Vec::new();
    let mut dir_covers: HashMap<PathBuf, (PathBuf, String)> = HashMap::new();

    let mut visited: HashSet<PathBuf> = HashSet::new();

    for (root_idx, root) in roots.iter().enumerate() {
        if !visited.insert(root.clone()) {
            continue;
        }
        let mut stack: Vec<PathBuf> = vec![root.clone()];

        while let Some(dir) = stack.pop() {
            let Ok(read_dir) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<_> = read_dir.flatten().collect();
            entries.sort_by_key(|e| e.file_name());

            let mut best_cover: Option<((usize, usize), PathBuf)> = None;
            let mut subdirs: Vec<PathBuf> = Vec::new();

            for entry in entries {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with('.') {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = std::fs::metadata(&path) else {
                    continue;
                };
                if meta.is_dir() {
                    if let Ok(canon) = std::fs::canonicalize(&path)
                        && visited.insert(canon)
                    {
                        subdirs.push(path);
                    }
                    continue;
                }
                if !meta.is_file() {
                    continue;
                }

                let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                    continue;
                };
                let ext_lower = ext.to_ascii_lowercase();

                if SUPPORTED_AUDIO_EXTENSIONS.contains(&ext_lower.as_str()) {
                    audio_files.push((root_idx, path));
                } else if PLAYLIST_EXTENSIONS.contains(&ext_lower.as_str()) {
                    playlist_files.push((root_idx, path));
                } else if let Some(prio) = cover_priority(&path, &ext_lower)
                    && best_cover.as_ref().is_none_or(|(best, _)| prio < *best)
                {
                    best_cover = Some((prio, path));
                }
            }

            if let Some((_, cover_path)) = best_cover
                && let Ok(rel) = cover_path.strip_prefix(root)
            {
                let cover_id = format!("file:{}", scoped_rel_key(root_idx, rel, multi_root));
                dir_covers.insert(dir, (cover_path, cover_id));
            }

            // Push in reverse so pop() visits subdirectories in sorted order.
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
    }

    let mut cover_paths: HashMap<String, PathBuf> = HashMap::new();
    for (cover_path, cover_id) in dir_covers.values() {
        cover_paths.insert(cover_id.clone(), cover_path.clone());
    }

    struct RawTrack {
        song_id: String,
        rel_key: String,
        path: PathBuf,
        canon_path: Option<PathBuf>,
        title: String,
        artist: String,
        album_artist: String,
        album: String,
        track: Option<u32>,
        disc_number: Option<u32>,
        year: Option<u32>,
        genre: Option<String>,
        duration: u64,
        suffix: String,
        bit_rate: Option<u32>,
        sampling_rate: Option<u32>,
        bit_depth: Option<u8>,
        cover_art: Option<String>,
        mtime: SystemTime,
    }

    let mut raw_tracks: Vec<RawTrack> = Vec::with_capacity(audio_files.len());

    for (root_idx, path) in audio_files {
        let root = &roots[root_idx];
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_key = scoped_rel_key(root_idx, rel, multi_root);
        let suffix = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let meta = std::fs::metadata(&path).ok();
        let file_len = meta.as_ref().map_or(0, std::fs::Metadata::len);
        let mtime = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .unwrap_or(SystemTime::UNIX_EPOCH);

        let probed = probe_audio(&path, &suffix, file_len);

        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown Track");

        let rel_components: Vec<String> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        let parent_dir_name = (rel_components.len() >= 2)
            .then(|| rel_components[rel_components.len() - 2].clone());
        let grandparent_dir_name = (rel_components.len() >= 3)
            .then(|| rel_components[rel_components.len() - 3].clone());

        let title = probed.title.unwrap_or_else(|| stem.to_owned());
        let album = probed
            .album
            .or(parent_dir_name)
            .unwrap_or_else(|| "Unknown Album".to_owned());
        let artist = probed
            .artist
            .or_else(|| probed.album_artist.clone())
            .or(grandparent_dir_name)
            .unwrap_or_else(|| "Unknown Artist".to_owned());
        let album_artist = probed.album_artist.unwrap_or_else(|| artist.clone());
        let track = probed.track.or_else(|| parse_leading_track(stem));

        let folder_cover = path
            .parent()
            .and_then(|dir| dir_covers.get(dir))
            .map(|(_, id)| id.clone());
        let cover_art = if let Some(cid) = folder_cover {
            Some(cid)
        } else if probed.has_embedded_cover {
            let cid = format!("embed:{rel_key}");
            cover_paths.insert(cid.clone(), path.clone());
            Some(cid)
        } else {
            None
        };

        let song_id = stable_id("ls", &rel_key);
        let canon_path = std::fs::canonicalize(&path).ok();

        raw_tracks.push(RawTrack {
            song_id,
            rel_key,
            path,
            canon_path,
            title,
            artist,
            album_artist,
            album,
            track,
            disc_number: probed.disc_number,
            year: probed.year,
            genre: probed.genre.map(|g| g.to_lowercase()),
            duration: probed.duration,
            suffix,
            bit_rate: probed.bit_rate,
            sampling_rate: probed.sampling_rate,
            bit_depth: probed.bit_depth,
            cover_art,
            mtime,
        });
    }

    // Group tracks into artists and albums.
    struct ArtistBuilder {
        id: String,
        name: String,
        album_keys: Vec<(String, String)>,
        genres: HashSet<String>,
    }

    struct AlbumBuilder {
        id: String,
        name: String,
        artist: String,
        artist_id: String,
        year: Option<u32>,
        cover_art: Option<String>,
        mtime: SystemTime,
        genres: HashSet<String>,
        tracks: Vec<RawTrack>,
    }

    let mut artist_builders: HashMap<String, ArtistBuilder> = HashMap::new();
    let mut album_builders: HashMap<(String, String), AlbumBuilder> = HashMap::new();

    for track in raw_tracks {
        let artist_key = track.album_artist.to_lowercase();
        let album_key = (artist_key.clone(), track.album.to_lowercase());

        let artist_id = artist_builders
            .entry(artist_key.clone())
            .or_insert_with(|| ArtistBuilder {
                id: stable_id("lar", &artist_key),
                name: track.album_artist.clone(),
                album_keys: Vec::new(),
                genres: HashSet::new(),
            })
            .id
            .clone();

        if let Some(g) = &track.genre
            && let Some(ab) = artist_builders.get_mut(&artist_key)
        {
            ab.genres.insert(g.clone());
        }

        let is_new_album = !album_builders.contains_key(&album_key);
        let album_entry = album_builders
            .entry(album_key.clone())
            .or_insert_with(|| AlbumBuilder {
                id: stable_id("lal", &format!("{}\0{}", album_key.0, album_key.1)),
                name: track.album.clone(),
                artist: track.album_artist.clone(),
                artist_id: artist_id.clone(),
                year: track.year,
                cover_art: None,
                mtime: track.mtime,
                genres: HashSet::new(),
                tracks: Vec::new(),
            });

        if is_new_album && let Some(ab) = artist_builders.get_mut(&artist_key) {
            ab.album_keys.push(album_key);
        }

        if album_entry.year.is_none() && track.year.is_some() {
            album_entry.year = track.year;
        }
        if track.mtime > album_entry.mtime {
            album_entry.mtime = track.mtime;
        }
        if let Some(g) = &track.genre {
            album_entry.genres.insert(g.clone());
        }
        // Prefer folder covers (`file:`) over embedded covers (`embed:`).
        if let Some(ref cov) = track.cover_art {
            let replace = match &album_entry.cover_art {
                None => true,
                Some(existing) => existing.starts_with("embed:") && cov.starts_with("file:"),
            };
            if replace {
                album_entry.cover_art = Some(cov.clone());
            }
        }
        album_entry.tracks.push(track);
    }

    // Finalize albums and songs.
    let mut songs: Vec<SongRecord> = Vec::new();
    let mut song_index: HashMap<String, usize> = HashMap::new();
    let mut path_to_song_id: HashMap<PathBuf, String> = HashMap::new();
    let mut rel_to_song_id: HashMap<String, String> = HashMap::new();

    let mut albums_by_key: HashMap<(String, String), AlbumRecord> =
        HashMap::with_capacity(album_builders.len());

    for (key, mut builder) in album_builders {
        builder.tracks.sort_by(|a, b| {
            a.disc_number
                .unwrap_or(1)
                .cmp(&b.disc_number.unwrap_or(1))
                .then_with(|| a.track.unwrap_or(u32::MAX).cmp(&b.track.unwrap_or(u32::MAX)))
                .then_with(|| cmp_case_insensitive(&a.title, &b.title))
                .then_with(|| a.rel_key.cmp(&b.rel_key))
        });

        let mut song_ids = Vec::with_capacity(builder.tracks.len());
        let mut total_duration = 0u64;

        for track in builder.tracks {
            total_duration = total_duration.saturating_add(track.duration);
            let track_artist_id = artist_builders
                .get(&track.artist.to_lowercase())
                .map(|a| a.id.clone())
                .unwrap_or_else(|| builder.artist_id.clone());

            let song = Song {
                id: track.song_id.clone(),
                title: track.title,
                artist: track.artist,
                album: builder.name.clone(),
                track: track.track,
                disc_number: track.disc_number,
                duration: track.duration,
                suffix: (!track.suffix.is_empty()).then_some(track.suffix),
                content_type: None,
                bit_rate: track.bit_rate,
                sampling_rate: track.sampling_rate,
                bit_depth: track.bit_depth,
                album_id: Some(builder.id.clone()),
                artist_id: Some(track_artist_id),
                starred: false,
                cover_art: track.cover_art.or_else(|| builder.cover_art.clone()),
                source: None,
            };

            if let Some(canon) = track.canon_path {
                path_to_song_id.insert(canon, track.song_id.clone());
            }
            path_to_song_id.insert(track.path.clone(), track.song_id.clone());
            rel_to_song_id.insert(track.rel_key, track.song_id.clone());

            let sidx = songs.len();
            song_index.insert(track.song_id.clone(), sidx);
            song_ids.push(track.song_id);
            songs.push(SongRecord {
                song,
                path: track.path,
                genre: track.genre,
                album_artist: track.album_artist,
            });
        }

        let album = Album {
            id: builder.id,
            name: builder.name,
            artist: builder.artist,
            artist_id: Some(builder.artist_id),
            year: builder.year,
            song_count: song_ids.len() as u32,
            duration: total_duration,
            starred: false,
            cover_art: builder.cover_art,
            source: None,
        };

        albums_by_key.insert(
            key,
            AlbumRecord {
                album,
                song_ids,
                mtime: builder.mtime,
                genres: builder.genres,
            },
        );
    }

    // Finalize artists sorted case-insensitively.
    let mut artist_list: Vec<ArtistBuilder> = artist_builders.into_values().collect();
    artist_list.sort_by(|a, b| cmp_case_insensitive(&a.name, &b.name).then_with(|| a.id.cmp(&b.id)));

    let mut artists: Vec<ArtistRecord> = Vec::with_capacity(artist_list.len());
    let mut artist_index: HashMap<String, usize> = HashMap::with_capacity(artist_list.len());

    for mut ab in artist_list {
        ab.album_keys.sort_by(|ka, kb| {
            let aa = &albums_by_key[ka].album;
            let ab_al = &albums_by_key[kb].album;
            aa.year
                .cmp(&ab_al.year)
                .then_with(|| cmp_case_insensitive(&aa.name, &ab_al.name))
                .then_with(|| aa.id.cmp(&ab_al.id))
        });

        let cover_art = ab
            .album_keys
            .iter()
            .find_map(|k| albums_by_key[k].album.cover_art.clone());
        let album_ids: Vec<String> = ab
            .album_keys
            .iter()
            .map(|k| albums_by_key[k].album.id.clone())
            .collect();

        let artist = Artist {
            id: ab.id.clone(),
            name: ab.name,
            album_count: album_ids.len() as u32,
            starred: false,
            cover_art,
            source: None,
        };

        let idx = artists.len();
        artist_index.insert(ab.id, idx);
        artists.push(ArtistRecord {
            artist,
            album_ids,
            genres: ab.genres,
        });
    }

    // Finalize albums vector sorted deterministically by name.
    let mut albums: Vec<AlbumRecord> = albums_by_key.into_values().collect();
    albums.sort_by(|a, b| {
        cmp_case_insensitive(&a.album.name, &b.album.name)
            .then_with(|| cmp_case_insensitive(&a.album.artist, &b.album.artist))
            .then_with(|| a.album.id.cmp(&b.album.id))
    });
    let album_index: HashMap<String, usize> = albums
        .iter()
        .enumerate()
        .map(|(i, r)| (r.album.id.clone(), i))
        .collect();

    // Parse `.m3u` / `.m3u8` playlists.
    let mut playlists: Vec<PlaylistRecord> = Vec::new();
    for (root_idx, pl_path) in playlist_files {
        let root = &roots[root_idx];
        let Ok(rel) = pl_path.strip_prefix(root) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&pl_path) else {
            continue;
        };
        let content = String::from_utf8_lossy(&bytes);
        let pl_dir = pl_path.parent().unwrap_or(root);
        let mut song_ids: Vec<String> = Vec::new();

        for (line_idx, raw_line) in content.lines().enumerate() {
            let line = if line_idx == 0 {
                raw_line.trim_start_matches('\u{feff}')
            } else {
                raw_line
            };
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let entry_str = trimmed.strip_prefix("file://").unwrap_or(trimmed);
            let candidate = resolve_playlist_entry(pl_dir, entry_str);

            let resolved = std::fs::canonicalize(&candidate)
                .ok()
                .and_then(|c| path_to_song_id.get(&c))
                .or_else(|| path_to_song_id.get(&candidate))
                .or_else(|| {
                    candidate
                        .strip_prefix(root)
                        .ok()
                        .and_then(|r| rel_to_song_id.get(&scoped_rel_key(root_idx, r, multi_root)))
                })
                .or_else(|| {
                    let norm = entry_str.replace('\\', "/");
                    let key = if multi_root {
                        format!("r{root_idx}/{norm}")
                    } else {
                        norm
                    };
                    rel_to_song_id.get(&key)
                });

            if let Some(sid) = resolved {
                song_ids.push(sid.clone());
            }
        }

        let name = pl_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Playlist")
            .to_owned();
        let id = format!("pl:{}", scoped_rel_key(root_idx, rel, multi_root));

        playlists.push(PlaylistRecord {
            playlist: Playlist {
                id,
                name,
                song_count: song_ids.len() as u32,
                source: None,
            },
            song_ids,
        });
    }

    playlists.sort_by(|a, b| {
        cmp_case_insensitive(&a.playlist.name, &b.playlist.name)
            .then_with(|| a.playlist.id.cmp(&b.playlist.id))
    });
    let playlist_index: HashMap<String, usize> = playlists
        .iter()
        .enumerate()
        .map(|(i, p)| (p.playlist.id.clone(), i))
        .collect();

    ScannedCatalog {
        artists,
        artist_index,
        albums,
        album_index,
        songs,
        song_index,
        playlists,
        playlist_index,
        cover_paths,
    }
}

fn resolve_playlist_entry(playlist_dir: &Path, entry: &str) -> PathBuf {
    let direct = Path::new(entry);
    let candidate = if direct.is_absolute() {
        direct.to_path_buf()
    } else {
        playlist_dir.join(direct)
    };
    if candidate.exists() || !entry.contains('\\') {
        return candidate;
    }
    let slash_entry = entry.replace('\\', "/");
    let slash_path = Path::new(&slash_entry);
    if slash_path.is_absolute() {
        slash_path.to_path_buf()
    } else {
        playlist_dir.join(slash_path)
    }
}

fn probe_audio(path: &Path, ext: &str, file_len: u64) -> ProbedTrack {
    let mut out = ProbedTrack {
        title: None,
        artist: None,
        album_artist: None,
        album: None,
        track: None,
        disc_number: None,
        year: None,
        genre: None,
        duration: 0,
        sampling_rate: None,
        bit_depth: None,
        bit_rate: None,
        has_embedded_cover: false,
    };

    let Ok(file) = File::open(path) else {
        return out;
    };
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if !ext.is_empty() {
        hint.with_extension(ext);
    }

    let Ok(mut probed) = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) else {
        return out;
    };

    // Container metadata (e.g. ID3v2 on MP3).
    if let Some(container_meta) = probed.metadata.get()
        && let Some(rev) = container_meta.current()
    {
        apply_metadata_revision(rev, &mut out);
    }
    // Stream / format metadata (e.g. VorbisComment, FLAC, MP4, RIFF INFO).
    if let Some(rev) = probed.format.metadata().current() {
        apply_metadata_revision(rev, &mut out);
    }

    let track = probed
        .format
        .default_track()
        .or_else(|| {
            probed
                .format
                .tracks()
                .iter()
                .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        });

    if let Some(track) = track {
        let params = &track.codec_params;
        out.sampling_rate = params.sample_rate;
        out.bit_depth = params.bits_per_sample.and_then(|b| u8::try_from(b).ok());

        let duration_secs = match (params.n_frames, params.time_base) {
            (Some(frames), Some(tb)) => {
                let t = tb.calc_time(frames);
                (t.seconds as f64 + t.frac).round() as u64
            }
            (Some(frames), None) => match params.sample_rate {
                Some(sr) if sr > 0 => ((frames as f64) / (sr as f64)).round() as u64,
                _ => 0,
            },
            _ => 0,
        };
        out.duration = duration_secs;

        if duration_secs > 0 && file_len > 0 {
            let kbps = file_len.saturating_mul(8) / duration_secs / 1000;
            out.bit_rate = u32::try_from(kbps).ok().filter(|&b| b > 0);
        }
    }

    out
}

fn apply_metadata_revision(rev: &MetadataRevision, out: &mut ProbedTrack) {
    if !rev.visuals().is_empty() {
        out.has_embedded_cover = true;
    }

    let mut original_year: Option<u32> = None;

    for tag in rev.tags() {
        let Some(std_key) = tag.std_key else {
            continue;
        };
        let raw = tag.value.to_string();
        let val = raw.trim();
        if val.is_empty() {
            continue;
        }
        match std_key {
            StandardTagKey::TrackTitle if out.title.is_none() => out.title = Some(val.to_owned()),
            StandardTagKey::Artist if out.artist.is_none() => out.artist = Some(val.to_owned()),
            StandardTagKey::AlbumArtist if out.album_artist.is_none() => {
                out.album_artist = Some(val.to_owned())
            }
            StandardTagKey::Album if out.album.is_none() => out.album = Some(val.to_owned()),
            StandardTagKey::TrackNumber if out.track.is_none() => {
                out.track = parse_tag_uint(val);
            }
            StandardTagKey::DiscNumber if out.disc_number.is_none() => {
                out.disc_number = parse_tag_uint(val);
            }
            StandardTagKey::Date if out.year.is_none() => {
                out.year = parse_year(val);
            }
            StandardTagKey::OriginalDate if original_year.is_none() => {
                original_year = parse_year(val);
            }
            StandardTagKey::Genre if out.genre.is_none() => out.genre = Some(val.to_owned()),
            _ => {}
        }
    }

    if out.year.is_none() {
        out.year = original_year;
    }
}

fn extract_embedded_cover(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = File::open(path).with_context(|| format!("couldn't open {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(&ext.to_ascii_lowercase());
    }

    let mut probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .with_context(|| format!("couldn't probe audio file {}", path.display()))?;

    if let Some(container_meta) = probed.metadata.get()
        && let Some(rev) = container_meta.current()
        && let Some(visual) = rev.visuals().first()
    {
        return Ok(Some(visual.data.to_vec()));
    }
    if let Some(rev) = probed.format.metadata().current()
        && let Some(visual) = rev.visuals().first()
    {
        return Ok(Some(visual.data.to_vec()));
    }

    Ok(None)
}

fn cover_priority(path: &Path, ext_lower: &str) -> Option<(usize, usize)> {
    let ext_prio = COVER_EXTENSIONS.iter().position(|&e| e == ext_lower)?;
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    let stem_prio = COVER_STEMS.iter().position(|&s| s == stem)?;
    Some((stem_prio, ext_prio))
}

fn parse_tag_uint(s: &str) -> Option<u32> {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok().filter(|&n| n > 0)
}

fn parse_leading_track(stem: &str) -> Option<u32> {
    let trimmed = stem.trim_start();
    let digit_count = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 || digit_count > 3 {
        return None;
    }
    let rest = &trimmed[digit_count..];
    let has_separator = rest
        .chars()
        .next()
        .is_some_and(|c| matches!(c, ' ' | '-' | '.' | '_'));
    if !has_separator && !(rest.is_empty() && digit_count <= 2) {
        return None;
    }
    trimmed[..digit_count]
        .parse::<u32>()
        .ok()
        .filter(|&n| n > 0)
}

fn parse_year(s: &str) -> Option<u32> {
    let bytes = s.as_bytes();
    for window in bytes.windows(4) {
        if window.iter().all(u8::is_ascii_digit)
            && let Ok(text) = std::str::from_utf8(window)
            && let Ok(year) = text.parse::<u32>()
            && (1000..=9999).contains(&year)
        {
            return Some(year);
        }
    }
    None
}

fn rel_path_key(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn validate_relative_path(rel: &str) -> Result<()> {
    let p = Path::new(rel);
    if rel.is_empty() || p.is_absolute() {
        bail!("invalid relative path: {rel}");
    }
    for comp in p.components() {
        if !matches!(comp, Component::Normal(_)) {
            bail!("unsafe relative path: {rel}");
        }
    }
    Ok(())
}

fn stable_id(prefix: &str, key: &str) -> String {
    format!("{prefix}-{:x}", md5::compute(key.as_bytes()))
}

fn cmp_case_insensitive(a: &str, b: &str) -> Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

fn load_starred(path: &Path) -> Option<StarredState> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = STARRED_TMP_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let tmp = path.with_extension(format!("json.{}-{seq}.tmp", std::process::id()));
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
    use std::time::Duration;

    /// Writes a minimal valid PCM WAV file of `duration_secs` seconds.
    fn write_wav(path: &Path, sample_rate: u32, channels: u16, bits_per_sample: u16, secs: u32) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let bytes_per_sample = (bits_per_sample / 8) as u32;
        let num_frames = sample_rate * secs;
        let data_size = num_frames * (channels as u32) * bytes_per_sample;
        let byte_rate = sample_rate * (channels as u32) * bytes_per_sample;
        let block_align = channels * (bits_per_sample / 8);

        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36u32 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM format
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits_per_sample.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        buf.resize(44 + data_size as usize, 0);

        std::fs::write(path, &buf).unwrap();
    }

    #[test]
    fn expand_path_expands_tilde_prefix() {
        let expanded = expand_path("~/Music");
        if let Some(home) = dirs::home_dir() {
            assert_eq!(expanded, home.join("Music"));
            assert_eq!(expand_path("~"), home);
        }
        assert_eq!(expand_path("/tmp/music"), PathBuf::from("/tmp/music"));
        assert_eq!(expand_path("relative/music"), PathBuf::from("relative/music"));
    }

    #[test]
    fn open_blocking_fails_for_missing_directory() {
        let missing = std::env::temp_dir().join(format!(
            "velplay-local-missing-dir-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&missing);
        let err = LocalBackend::open_blocking(missing, None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("does not exist") || msg.contains("unreadable"),
            "unexpected error message: {msg}"
        );
    }

    #[test]
    fn descriptor_and_capabilities_match_spec() {
        let desc = descriptor();
        assert_eq!(desc.id, "local");
        assert_eq!(desc.name, "Local Library");
        assert_eq!(desc.auth, AuthKind::LocalPath);
        assert!(desc.capabilities.browse_home);
        assert!(desc.capabilities.browse_artists);
        assert!(desc.capabilities.browse_albums);
        assert!(desc.capabilities.playlists);
        assert!(desc.capabilities.starred);
        assert!(!desc.capabilities.radio);
        assert!(desc.capabilities.search);
        assert!(desc.capabilities.similar_mix);
        assert!(!desc.capabilities.scrobble);
    }

    #[tokio::test]
    async fn full_local_backend_scan_browse_search_star_cover_and_open() {
        let tmp = tempfile::tempdir().unwrap();
        let music_root = tmp.path().join("music");
        let state_dir = tmp.path().join("state");

        // Artist 1 / Album 1 (older mtime, with cover.png)
        let wav1 = music_root.join("Beta Band/First Light/01 - Dawn.wav");
        write_wav(&wav1, 44_100, 2, 16, 2);
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-cover-png-bytes";
        std::fs::write(music_root.join("Beta Band/First Light/cover.png"), png_bytes).unwrap();

        // Artist 2 / Album 2 (newer mtime)
        let wav2 = music_root.join("Alpha Duo/Zero Hour/02 - Midnight.wav");
        write_wav(&wav2, 48_000, 1, 16, 1);

        // Set explicit mtimes so AlbumList::Newest ordering is completely deterministic.
        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let newer = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_003_600);
        File::options()
            .write(true)
            .open(&wav1)
            .unwrap()
            .set_modified(older)
            .unwrap();
        File::options()
            .write(true)
            .open(&wav2)
            .unwrap()
            .set_modified(newer)
            .unwrap();

        // Hidden directory should be ignored.
        let hidden_wav = music_root.join(".hidden/Ghost/01 - Skip.wav");
        write_wav(&hidden_wav, 44_100, 1, 16, 1);

        // M3U playlist referencing both tracks via relative paths.
        std::fs::write(
            music_root.join("favorites.m3u"),
            "#EXTM3U\n#EXTINF:2,Dawn\nBeta Band/First Light/01 - Dawn.wav\n\nAlpha Duo/Zero Hour/02 - Midnight.wav\n",
        )
        .unwrap();

        let backend =
            LocalBackend::open_blocking(music_root.clone(), Some(state_dir.clone())).unwrap();
        assert_eq!(backend.id(), "local");
        assert_eq!(backend.display_name(), "Local Library");
        assert!(backend.cache_key().starts_with("local-"));
        assert_eq!(backend.root(), std::fs::canonicalize(&music_root).unwrap());

        // Artists sorted case-insensitively.
        let artists = backend.artists().await.unwrap();
        assert_eq!(artists.len(), 2);
        assert_eq!(artists[0].name, "Alpha Duo");
        assert_eq!(artists[1].name, "Beta Band");
        assert_eq!(artists[0].album_count, 1);
        assert_eq!(artists[1].album_count, 1);

        // Artist lookup returns artist + albums.
        let (beta, beta_albums) = backend.artist(&artists[1].id).await.unwrap();
        assert_eq!(beta.name, "Beta Band");
        assert_eq!(beta_albums.len(), 1);
        assert_eq!(beta_albums[0].name, "First Light");
        assert_eq!(
            beta_albums[0].cover_art.as_deref(),
            Some("file:Beta Band/First Light/cover.png")
        );

        // Album lookup returns songs with audio params from Symphonia.
        let (first_light, fl_songs) = backend.album(&beta_albums[0].id).await.unwrap();
        assert_eq!(first_light.song_count, 1);
        assert_eq!(first_light.duration, 2);
        assert_eq!(fl_songs.len(), 1);
        let dawn = &fl_songs[0];
        assert_eq!(dawn.title, "01 - Dawn");
        assert_eq!(dawn.artist, "Beta Band");
        assert_eq!(dawn.album, "First Light");
        assert_eq!(dawn.track, Some(1));
        assert_eq!(dawn.duration, 2);
        assert_eq!(dawn.sampling_rate, Some(44_100));
        assert_eq!(dawn.bit_depth, Some(16));
        assert!(dawn.bit_rate.is_some());
        assert_eq!(dawn.suffix.as_deref(), Some("wav"));

        let (_, alpha_albums) = backend.artist(&artists[0].id).await.unwrap();
        let (_, zh_songs) = backend.album(&alpha_albums[0].id).await.unwrap();
        let midnight = &zh_songs[0];
        assert_eq!(midnight.duration, 1);
        assert_eq!(midnight.sampling_rate, Some(48_000));
        assert_eq!(midnight.bit_depth, Some(16));
        assert_eq!(midnight.track, Some(2));
        assert_eq!(midnight.suffix.as_deref(), Some("wav"));

        // AlbumList::Newest (Zero Hour newer than First Light) and Alphabetical.
        let newest = backend.album_list(AlbumList::Newest, 10, 0).await.unwrap();
        assert_eq!(newest.len(), 2);
        assert_eq!(newest[0].name, "Zero Hour");
        assert_eq!(newest[1].name, "First Light");

        let alpha = backend
            .album_list(AlbumList::Alphabetical, 10, 0)
            .await
            .unwrap();
        assert_eq!(alpha[0].name, "First Light");
        assert_eq!(alpha[1].name, "Zero Hour");

        // Pagination on album_list.
        let page2 = backend
            .album_list(AlbumList::Alphabetical, 1, 1)
            .await
            .unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].name, "Zero Hour");

        // Playlists and playlist_songs.
        let playlists = backend.playlists().await.unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].id, "pl:favorites.m3u");
        assert_eq!(playlists[0].name, "favorites");
        assert_eq!(playlists[0].song_count, 2);

        let pl_songs = backend.playlist_songs(&playlists[0].id).await.unwrap();
        assert_eq!(pl_songs.len(), 2);
        assert_eq!(pl_songs[0].id, dawn.id);
        assert_eq!(pl_songs[1].id, midnight.id);

        // Search pagination (both songs contain 'a' via artist/album/title).
        let page_a = backend
            .search_page("a", 0, 1, 0, 1, 0, 1)
            .await
            .unwrap();
        assert_eq!(page_a.artists.len(), 1);
        assert_eq!(page_a.albums.len(), 1);
        assert_eq!(page_a.songs.len(), 1);

        let page_b = backend
            .search_page("a", 1, 1, 1, 1, 1, 1)
            .await
            .unwrap();
        assert_eq!(page_b.artists.len(), 1);
        assert_ne!(page_a.artists[0].id, page_b.artists[0].id);
        assert_eq!(page_b.songs.len(), 1);
        assert_ne!(page_a.songs[0].id, page_b.songs[0].id);

        // Cover art reads cover.png bytes.
        let cover_id = dawn.cover_art.as_deref().unwrap();
        let fetched = backend.cover_art(cover_id, 300).await.unwrap();
        assert_eq!(fetched.as_ref(), png_bytes);

        // Similar songs returns other tracks in library (excluding seed song).
        let similar = backend.similar_songs(&dawn.id, 5).await.unwrap();
        assert_eq!(similar.len(), 1);
        assert_eq!(similar[0].id, midnight.id);

        // open_song returns AudioSource::File pointing to the WAV file.
        let source = backend.open_song(dawn).await.unwrap();
        match source {
            AudioSource::File { path, suffix, mime } => {
                assert_eq!(path, std::fs::canonicalize(&wav1).unwrap());
                assert_eq!(suffix.as_deref(), Some("wav"));
                assert!(mime.is_none());
            }
            _ => panic!("expected AudioSource::File"),
        }

        // Star song + album + artist, verify live state and persistence across reopen.
        backend
            .set_starred(StarKind::Song, &dawn.id, true)
            .await
            .unwrap();
        backend
            .set_starred(StarKind::Album, &first_light.id, true)
            .await
            .unwrap();
        backend
            .set_starred(StarKind::Artist, &beta.id, true)
            .await
            .unwrap();

        let starred = backend.starred().await.unwrap();
        assert_eq!(starred.songs.len(), 1);
        assert_eq!(starred.songs[0].id, dawn.id);
        assert!(starred.songs[0].starred);
        assert_eq!(starred.albums.len(), 1);
        assert_eq!(starred.albums[0].id, first_light.id);
        assert!(starred.albums[0].starred);
        assert_eq!(starred.artists.len(), 1);
        assert_eq!(starred.artists[0].id, beta.id);
        assert!(starred.artists[0].starred);

        // Reopen with same state_dir and confirm starred state persisted & IDs stayed identical.
        let reopened =
            LocalBackend::open_blocking(music_root.clone(), Some(state_dir.clone())).unwrap();
        let reopened_starred = reopened.starred().await.unwrap();
        assert_eq!(reopened_starred.songs.len(), 1);
        assert_eq!(reopened_starred.songs[0].id, dawn.id);
        assert_eq!(reopened_starred.albums.len(), 1);
        assert_eq!(reopened_starred.albums[0].id, first_light.id);
        assert_eq!(reopened_starred.artists.len(), 1);
        assert_eq!(reopened_starred.artists[0].id, beta.id);

        // Unstarring persists too.
        reopened
            .set_starred(StarKind::Song, &dawn.id, false)
            .await
            .unwrap();
        let reopened_again = LocalBackend::open_blocking(music_root, Some(state_dir)).unwrap();
        assert!(reopened_again.starred().await.unwrap().songs.is_empty());

        // top_songs returns tracks for the artist.
        let top = reopened_again.top_songs("Beta Band", 10).await.unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].id, dawn.id);

        // Path traversal in cover_art is rejected.
        assert!(reopened_again.cover_art("file:../secret.png", 300).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_async_handles_symlink_loop_without_hanging() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("music");
        let dir = root.join("Artist/Album");
        std::fs::create_dir_all(&dir).unwrap();
        write_wav(&dir.join("01 - Loop.wav"), 44_100, 1, 16, 1);
        std::os::unix::fs::symlink(&root, dir.join("self_loop")).unwrap();

        let backend = LocalBackend::open(&root).await.unwrap();
        let artists = backend.artists().await.unwrap();
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "Artist");
    }

    #[test]
    fn parse_paths_splits_semicolon_newline_and_expands_tilde() {
        assert_eq!(
            parse_paths("/mnt/music"),
            vec![PathBuf::from("/mnt/music")]
        );
        assert_eq!(
            parse_paths("  /mnt/a ; /mnt/b ;  ; /mnt/c  "),
            vec![
                PathBuf::from("/mnt/a"),
                PathBuf::from("/mnt/b"),
                PathBuf::from("/mnt/c"),
            ]
        );
        assert_eq!(
            parse_paths("/mnt/one\n\n  /mnt/two  \r\n/mnt/three; /mnt/four"),
            vec![
                PathBuf::from("/mnt/one"),
                PathBuf::from("/mnt/two"),
                PathBuf::from("/mnt/three"),
                PathBuf::from("/mnt/four"),
            ]
        );
        assert!(parse_paths("  ; \n  ").is_empty());

        let tilde = parse_paths("~/Music; ~");
        if let Some(home) = dirs::home_dir() {
            assert_eq!(tilde, vec![home.join("Music"), home]);
        } else {
            assert_eq!(tilde.len(), 2);
        }
    }

    #[test]
    fn single_root_cache_key_remains_backwards_compatible() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("single");
        std::fs::create_dir_all(&root).unwrap();
        let canon = std::fs::canonicalize(&root).unwrap();
        let expected = format!(
            "local-{:x}",
            md5::compute(canon.to_string_lossy().as_bytes())
        );

        let backend = LocalBackend::open_blocking(root, None).unwrap();
        assert_eq!(backend.cache_key(), expected);
        assert_eq!(backend.root(), canon.as_path());
        assert_eq!(backend.roots(), std::slice::from_ref(&canon));
    }

    #[tokio::test]
    async fn open_many_merges_artists_and_avoids_collisions_across_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("dir_a");
        let root_b = tmp.path().join("dir_b");
        let state_dir = tmp.path().join("state");

        // Shared Artist has distinct albums in each root, plus an identical filename `01-tone.wav`
        // under the same relative layout in both roots.
        let wav_a_shared = root_a.join("Shared Artist/Album Alpha/01-tone.wav");
        write_wav(&wav_a_shared, 44_100, 2, 16, 1);
        let cover_a_bytes = b"\x89PNG\r\n\x1a\ncover-from-root-a";
        std::fs::write(
            root_a.join("Shared Artist/Album Alpha/cover.png"),
            cover_a_bytes,
        )
        .unwrap();

        let wav_b_shared = root_b.join("Shared Artist/Album Beta/01-tone.wav");
        write_wav(&wav_b_shared, 48_000, 1, 16, 2);
        let cover_b_bytes = b"\x89PNG\r\n\x1a\ncover-from-root-b";
        std::fs::write(
            root_b.join("Shared Artist/Album Beta/cover.png"),
            cover_b_bytes,
        )
        .unwrap();

        // Identical relative path in both roots (`Dup Artist/Dup Album/01-tone.wav`)
        // to ensure song IDs and cover IDs never collide across roots.
        let wav_a_dup = root_a.join("Dup Artist/Dup Album/01-tone.wav");
        write_wav(&wav_a_dup, 44_100, 1, 16, 1);
        let dup_cover_a = b"\x89PNG\r\n\x1a\ndup-cover-a";
        std::fs::write(root_a.join("Dup Artist/Dup Album/cover.png"), dup_cover_a).unwrap();

        let wav_b_dup = root_b.join("Dup Artist/Dup Album/01-tone.wav");
        write_wav(&wav_b_dup, 48_000, 2, 16, 3);
        let dup_cover_b = b"\x89PNG\r\n\x1a\ndup-cover-b";
        std::fs::write(root_b.join("Dup Artist/Dup Album/cover.png"), dup_cover_b).unwrap();

        // Identical playlist filename `mix.m3u` in both roots.
        std::fs::write(
            root_a.join("mix.m3u"),
            "Shared Artist/Album Alpha/01-tone.wav\nDup Artist/Dup Album/01-tone.wav\n",
        )
        .unwrap();
        std::fs::write(
            root_b.join("mix.m3u"),
            "Shared Artist/Album Beta/01-tone.wav\nDup Artist/Dup Album/01-tone.wav\n",
        )
        .unwrap();

        // Duplicate root entry should be deduplicated while preserving order.
        let backend = LocalBackend::open_many_blocking(
            vec![root_a.clone(), root_b.clone(), root_a.clone()],
            Some(state_dir.clone()),
        )
        .unwrap();

        let canon_a = std::fs::canonicalize(&root_a).unwrap();
        let canon_b = std::fs::canonicalize(&root_b).unwrap();
        assert_eq!(backend.root(), canon_a.as_path());
        assert_eq!(backend.roots(), &[canon_a.clone(), canon_b.clone()]);

        // Multi-root cache_key is deterministic regardless of root order.
        let reversed = LocalBackend::open_many_blocking(
            vec![root_b.clone(), root_a.clone()],
            Some(state_dir),
        )
        .unwrap();
        assert_eq!(backend.cache_key(), reversed.cache_key());

        // Artists are merged cleanly across roots.
        let artists = backend.artists().await.unwrap();
        assert_eq!(artists.len(), 2);
        assert_eq!(artists[0].name, "Dup Artist");
        assert_eq!(artists[0].album_count, 1);
        assert_eq!(artists[1].name, "Shared Artist");
        assert_eq!(artists[1].album_count, 2);

        // Shared Artist has both Album Alpha (r0) and Album Beta (r1) with distinct covers.
        let (_, shared_albums) = backend.artist(&artists[1].id).await.unwrap();
        assert_eq!(shared_albums.len(), 2);
        let alpha_al = shared_albums.iter().find(|a| a.name == "Album Alpha").unwrap();
        let beta_al = shared_albums.iter().find(|a| a.name == "Album Beta").unwrap();
        assert_eq!(
            alpha_al.cover_art.as_deref(),
            Some("file:r0/Shared Artist/Album Alpha/cover.png")
        );
        assert_eq!(
            beta_al.cover_art.as_deref(),
            Some("file:r1/Shared Artist/Album Beta/cover.png")
        );
        assert_eq!(
            backend
                .cover_art(alpha_al.cover_art.as_deref().unwrap(), 300)
                .await
                .unwrap()
                .as_ref(),
            cover_a_bytes
        );
        assert_eq!(
            backend
                .cover_art(beta_al.cover_art.as_deref().unwrap(), 300)
                .await
                .unwrap()
                .as_ref(),
            cover_b_bytes
        );

        // Dup Album contains both non-colliding `01-tone.wav` tracks with distinct IDs and paths.
        let (_, dup_albums) = backend.artist(&artists[0].id).await.unwrap();
        let (dup_album, dup_songs) = backend.album(&dup_albums[0].id).await.unwrap();
        assert_eq!(dup_album.song_count, 2);
        assert_eq!(dup_songs.len(), 2);
        assert_ne!(dup_songs[0].id, dup_songs[1].id);
        assert_eq!(
            dup_songs[0].cover_art.as_deref(),
            Some("file:r0/Dup Artist/Dup Album/cover.png")
        );
        assert_eq!(
            dup_songs[1].cover_art.as_deref(),
            Some("file:r1/Dup Artist/Dup Album/cover.png")
        );
        assert_eq!(
            backend
                .cover_art("file:r0/Dup Artist/Dup Album/cover.png", 300)
                .await
                .unwrap()
                .as_ref(),
            dup_cover_a
        );
        assert_eq!(
            backend
                .cover_art("file:r1/Dup Artist/Dup Album/cover.png", 300)
                .await
                .unwrap()
                .as_ref(),
            dup_cover_b
        );

        // open_song works for tracks from both roots.
        let (_, alpha_songs) = backend.album(&alpha_al.id).await.unwrap();
        let (_, beta_songs) = backend.album(&beta_al.id).await.unwrap();
        match backend.open_song(&alpha_songs[0]).await.unwrap() {
            AudioSource::File { path, .. } => {
                assert_eq!(path, std::fs::canonicalize(&wav_a_shared).unwrap());
            }
            _ => panic!("expected AudioSource::File"),
        }
        match backend.open_song(&beta_songs[0]).await.unwrap() {
            AudioSource::File { path, .. } => {
                assert_eq!(path, std::fs::canonicalize(&wav_b_shared).unwrap());
            }
            _ => panic!("expected AudioSource::File"),
        }

        // Playlists with identical filename in both roots don't collide and resolve their own tracks.
        let playlists = backend.playlists().await.unwrap();
        assert_eq!(playlists.len(), 2);
        assert_eq!(playlists[0].id, "pl:r0/mix.m3u");
        assert_eq!(playlists[1].id, "pl:r1/mix.m3u");

        let pl0_songs = backend.playlist_songs("pl:r0/mix.m3u").await.unwrap();
        assert_eq!(pl0_songs.len(), 2);
        assert_eq!(pl0_songs[0].id, alpha_songs[0].id);
        assert_eq!(pl0_songs[1].id, dup_songs[0].id);

        let pl1_songs = backend.playlist_songs("pl:r1/mix.m3u").await.unwrap();
        assert_eq!(pl1_songs.len(), 2);
        assert_eq!(pl1_songs[0].id, beta_songs[0].id);
        assert_eq!(pl1_songs[1].id, dup_songs[1].id);

        // Fallback cover path resolution honors r{idx}/ prefix and rejects traversal.
        let extra_cover_b = b"\x89PNG\r\n\x1a\nextra-b";
        std::fs::write(root_b.join("extra.png"), extra_cover_b).unwrap();
        assert_eq!(
            backend
                .cover_art("file:r1/extra.png", 300)
                .await
                .unwrap()
                .as_ref(),
            extra_cover_b
        );
        assert!(backend.cover_art("file:r1/../secret.png", 300).await.is_err());

        // Overlapping/nested roots do not scan the nested directory twice.
        let nested_sub = root_a.join("Shared Artist");
        let nested_backend =
            LocalBackend::open_many_blocking(vec![root_a.clone(), nested_sub], None).unwrap();
        let nested_artists = nested_backend.artists().await.unwrap();
        assert_eq!(nested_artists.len(), 2);
        let (_, nested_shared_albums) = nested_backend.artist(&nested_artists[1].id).await.unwrap();
        assert_eq!(nested_shared_albums.len(), 1);
        assert_eq!(nested_shared_albums[0].song_count, 1);
    }

    #[test]
    fn open_many_blocking_rejects_empty_roots() {
        assert!(LocalBackend::open_many_blocking(Vec::new(), None).is_err());
        assert!(LocalBackend::open_many_blocking(vec![PathBuf::new()], None).is_err());
    }
}
