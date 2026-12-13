//! Multi-provider federation backend (`OmniBackend`).
//!
//! Aggregates multiple [`MusicBackend`] instances behind a single unified
//! [`MusicBackend`] implementation. Every catalog item's IDs (`id`, `album_id`,
//! `artist_id`, `cover_art`) are wrapped with a deterministic per-profile hex
//! prefix (`omni:<key>:<raw_id>`) and tagged with [`ItemSource`] metadata so
//! point lookups, playback, starring, scrobbling, and cover caching route
//! directly to the owning child backend with zero ambiguity.

use crate::backend::{
    AudioSource, BackendCapabilities, BoxFuture, MusicBackend, OmniProfileInfo,
};
use crate::model::{
    Album, AlbumList, Artist, ArtistInfo, Found, ItemSource, Playlist, Song, StarKind, Station,
};
use anyhow::{Result, anyhow};
use bytes::Bytes;
use futures::future::join_all;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Virtual profile ID representing an active [`OmniBackend`] session.
pub const OMNI_PROFILE_ID: &str = "omni";

/// Input descriptor for a single child backend federated by [`OmniBackend`].
pub struct OmniChild {
    pub profile_id: String,
    pub provider: String,
    pub label: String,
    pub backend: Arc<dyn MusicBackend>,
}

struct OmniChildEntry {
    key: String,
    profile_id: String,
    provider: String,
    label: String,
    backend: Arc<dyn MusicBackend>,
    caps: BackendCapabilities,
}

impl OmniChildEntry {
    fn item_source(&self) -> ItemSource {
        ItemSource {
            profile_id: self.profile_id.clone(),
            provider: self.provider.clone(),
            label: self.label.clone(),
        }
    }

    fn wrap_opt(&self, id: Option<String>) -> Option<String> {
        id.map(|raw| encode_id(&self.key, &raw))
    }

    fn wrap_artist(&self, mut artist: Artist) -> Artist {
        artist.id = encode_id(&self.key, &artist.id);
        artist.cover_art = self.wrap_opt(artist.cover_art);
        artist.source = Some(Box::new(self.item_source()));
        artist
    }

    fn wrap_album(&self, mut album: Album) -> Album {
        album.id = encode_id(&self.key, &album.id);
        album.artist_id = self.wrap_opt(album.artist_id);
        album.cover_art = self.wrap_opt(album.cover_art);
        album.source = Some(Box::new(self.item_source()));
        album
    }

    fn wrap_song(&self, mut song: Song) -> Song {
        song.id = encode_id(&self.key, &song.id);
        song.album_id = self.wrap_opt(song.album_id);
        song.artist_id = self.wrap_opt(song.artist_id);
        song.cover_art = self.wrap_opt(song.cover_art);
        song.source = Some(Box::new(self.item_source()));
        song
    }

    fn wrap_playlist(&self, mut playlist: Playlist) -> Playlist {
        playlist.id = encode_id(&self.key, &playlist.id);
        playlist.source = Some(Box::new(self.item_source()));
        playlist
    }

    fn wrap_station(&self, mut station: Station) -> Station {
        station.id = encode_id(&self.key, &station.id);
        station.source = Some(Box::new(self.item_source()));
        station
    }

    fn wrap_artist_info(&self, mut info: ArtistInfo) -> ArtistInfo {
        info.similar_artist = info
            .similar_artist
            .into_iter()
            .map(|a| self.wrap_artist(a))
            .collect();
        info
    }

    fn wrap_found(&self, found: Found) -> Found {
        Found {
            artists: found
                .artists
                .into_iter()
                .map(|a| self.wrap_artist(a))
                .collect(),
            albums: found
                .albums
                .into_iter()
                .map(|a| self.wrap_album(a))
                .collect(),
            songs: found
                .songs
                .into_iter()
                .map(|s| self.wrap_song(s))
                .collect(),
        }
    }
}

/// Encodes a child's raw item ID into a composite Omni ID (`omni:<key>:<raw>`).
pub fn encode_id(key: &str, raw: &str) -> String {
    format!("omni:{key}:{raw}")
}

/// Decodes a composite Omni ID (`omni:<key>:<raw>`) into `(key, raw)`.
///
/// The raw ID may freely contain colons, slashes, or full URLs (e.g.
/// `omni:a1b2c3d4:url:http://stream.fm:8000/live`).
pub fn decode_id(id: &str) -> Option<(&str, &str)> {
    let rest = id.strip_prefix("omni:")?;
    let (key, raw) = rest.split_once(':')?;
    if key.is_empty() || raw.is_empty() {
        return None;
    }
    Some((key, raw))
}

fn assign_child_keys(children: &[OmniChild]) -> Vec<String> {
    let hashes: Vec<String> = children
        .iter()
        .map(|c| format!("{:x}", md5::compute(c.profile_id.as_bytes())))
        .collect();
    let mut used: HashSet<String> = HashSet::with_capacity(children.len());
    let mut keys = Vec::with_capacity(children.len());
    for hash in hashes {
        let mut len = 8.min(hash.len());
        let mut candidate = hash[..len].to_owned();
        while used.contains(&candidate) && len < hash.len() {
            len += 1;
            candidate = hash[..len].to_owned();
        }
        if used.contains(&candidate) {
            let mut suffix = 1usize;
            loop {
                let alt = format!("{candidate}-{suffix}");
                if !used.contains(&alt) {
                    candidate = alt;
                    break;
                }
                suffix += 1;
            }
        }
        used.insert(candidate.clone());
        keys.push(candidate);
    }
    keys
}

fn union_capabilities(entries: &[OmniChildEntry]) -> BackendCapabilities {
    let mut caps = BackendCapabilities::none();
    for entry in entries {
        caps.browse_home |= entry.caps.browse_home;
        caps.browse_artists |= entry.caps.browse_artists;
        caps.browse_albums |= entry.caps.browse_albums;
        caps.playlists |= entry.caps.playlists;
        caps.starred |= entry.caps.starred;
        caps.radio |= entry.caps.radio;
        caps.search |= entry.caps.search;
        caps.similar_mix |= entry.caps.similar_mix;
        caps.scrobble |= entry.caps.scrobble;
        caps.warm_prefetch |= entry.caps.warm_prefetch;
    }
    caps
}

fn cmp_case_insensitive(a: &str, b: &str) -> Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

fn interleave<T>(lists: Vec<Vec<T>>) -> Vec<T> {
    let total: usize = lists.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    let mut iters: Vec<std::vec::IntoIter<T>> =
        lists.into_iter().map(IntoIterator::into_iter).collect();
    loop {
        let mut progressed = false;
        for iter in &mut iters {
            if let Some(item) = iter.next() {
                out.push(item);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    out
}

fn unwrap_opt_for_child(key: &str, opt: Option<&str>) -> Option<String> {
    opt.map(|s| match decode_id(s) {
        Some((k, raw)) if k == key => raw.to_owned(),
        _ => s.to_owned(),
    })
}

/// Federated [`MusicBackend`] spanning multiple connected child providers.
pub struct OmniBackend {
    children: Vec<OmniChildEntry>,
    caps: BackendCapabilities,
}

impl OmniBackend {
    /// Builds a new [`OmniBackend`] from connected child backends, computing
    /// deterministic collision-free ID prefixes and union capabilities.
    pub fn new(children: Vec<OmniChild>) -> Self {
        let keys = assign_child_keys(&children);
        let entries: Vec<OmniChildEntry> = children
            .into_iter()
            .zip(keys)
            .map(|(child, key)| {
                let caps = child.backend.capabilities();
                OmniChildEntry {
                    key,
                    profile_id: child.profile_id,
                    provider: child.provider,
                    label: child.label,
                    backend: child.backend,
                    caps,
                }
            })
            .collect();
        let caps = union_capabilities(&entries);
        Self {
            children: entries,
            caps,
        }
    }

    /// Returns a map of `profile_id -> Arc<dyn MusicBackend>` for hot-reusing
    /// live child connections when toggling Omni profiles or adding a provider.
    pub fn child_backends(&self) -> HashMap<String, Arc<dyn MusicBackend>> {
        self.children
            .iter()
            .map(|c| (c.profile_id.clone(), Arc::clone(&c.backend)))
            .collect()
    }

    fn child_by_key(&self, key: &str) -> Option<&OmniChildEntry> {
        self.children.iter().find(|c| c.key == key)
    }

    fn resolve_child<'a>(&'a self, id: &'a str) -> Result<(&'a OmniChildEntry, &'a str)> {
        let (key, raw) = decode_id(id)
            .ok_or_else(|| anyhow!("item id {id:?} is not routed to an active provider"))?;
        let child = self
            .child_by_key(key)
            .ok_or_else(|| anyhow!("provider for item id {id:?} is not connected"))?;
        Ok((child, raw))
    }

    fn unwrap_song(&self, song: &Song) -> Option<(&OmniChildEntry, Song)> {
        let (key, raw_id) = decode_id(&song.id)?;
        let child = self.child_by_key(key)?;
        let mut raw = song.clone();
        raw.id = raw_id.to_owned();
        raw.album_id = unwrap_opt_for_child(key, song.album_id.as_deref());
        raw.artist_id = unwrap_opt_for_child(key, song.artist_id.as_deref());
        raw.cover_art = unwrap_opt_for_child(key, song.cover_art.as_deref());
        raw.source = None;
        Some((child, raw))
    }

    fn unwrap_station(&self, station: &Station) -> Option<(&OmniChildEntry, Station)> {
        let (key, raw_id) = decode_id(&station.id)?;
        let child = self.child_by_key(key)?;
        let mut raw = station.clone();
        raw.id = raw_id.to_owned();
        raw.source = None;
        Some((child, raw))
    }
}

impl MusicBackend for OmniBackend {
    fn id(&self) -> &'static str {
        OMNI_PROFILE_ID
    }

    fn display_name(&self) -> &'static str {
        "All Providers"
    }

    fn cache_key(&self) -> String {
        OMNI_PROFILE_ID.to_owned()
    }

    fn capabilities(&self) -> BackendCapabilities {
        self.caps
    }

    fn omni_profiles(&self) -> Vec<OmniProfileInfo> {
        self.children
            .iter()
            .map(|c| OmniProfileInfo {
                id: c.profile_id.clone(),
                provider: c.provider.clone(),
                label: c.label.clone(),
                capabilities: c.caps,
            })
            .collect()
    }

    fn child_backends(&self) -> HashMap<String, Arc<dyn MusicBackend>> {
        OmniBackend::child_backends(self)
    }

    fn resolve_cover_target<'a>(&'a self, id: &'a str) -> Option<(&'a dyn MusicBackend, &'a str)> {
        let (key, raw) = decode_id(id)?;
        let child = self.child_by_key(key)?;
        Some(
            child
                .backend
                .resolve_cover_target(raw)
                .unwrap_or((child.backend.as_ref(), raw)),
        )
    }

    fn open_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
        Box::pin(async move {
            let (child, raw_song) = self
                .unwrap_song(song)
                .ok_or_else(|| anyhow!("provider for song {:?} is not connected", song.id))?;
            child.backend.open_song(&raw_song).await
        })
    }

    fn warm_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (child, raw_song) = self
                .unwrap_song(song)
                .ok_or_else(|| anyhow!("provider for song {:?} is not connected", song.id))?;
            if !child.caps.warm_prefetch {
                return Ok(());
            }
            child.backend.warm_song(&raw_song).await
        })
    }

    fn open_station<'a>(&'a self, station: &'a Station) -> BoxFuture<'a, Result<AudioSource>> {
        Box::pin(async move {
            let (child, raw_station) = self.unwrap_station(station).ok_or_else(|| {
                anyhow!("provider for station {:?} is not connected", station.id)
            })?;
            child.backend.open_station(&raw_station).await
        })
    }

    fn cover_art<'a>(&'a self, id: &'a str, size: u32) -> BoxFuture<'a, Result<Bytes>> {
        Box::pin(async move {
            let (child, raw) = self.resolve_child(id)?;
            child.backend.cover_art(raw, size).await
        })
    }

    fn artists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Artist>>> {
        Box::pin(async move {
            let eligible: Vec<&OmniChildEntry> = self
                .children
                .iter()
                .filter(|c| c.caps.browse_artists)
                .collect();
            if eligible.is_empty() {
                return Ok(Vec::new());
            }
            let results = join_all(eligible.iter().map(|c| async move {
                let artists = c.backend.artists().await?;
                Ok::<Vec<Artist>, anyhow::Error>(
                    artists.into_iter().map(|a| c.wrap_artist(a)).collect(),
                )
            }))
            .await;

            let mut merged = Vec::new();
            let mut ok_count = 0usize;
            let mut first_err = None;
            for res in results {
                match res {
                    Ok(items) => {
                        ok_count += 1;
                        merged.extend(items);
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if ok_count == 0
                && let Some(err) = first_err
            {
                return Err(err);
            }
            merged.sort_by(|a, b| {
                cmp_case_insensitive(&a.name, &b.name).then_with(|| a.id.cmp(&b.id))
            });
            Ok(merged)
        })
    }

    fn artist<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<(Artist, Vec<Album>)>> {
        Box::pin(async move {
            let (child, raw) = self.resolve_child(artist_id)?;
            let (artist, albums) = child.backend.artist(raw).await?;
            Ok((
                child.wrap_artist(artist),
                albums.into_iter().map(|a| child.wrap_album(a)).collect(),
            ))
        })
    }

    fn artist_info<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<ArtistInfo>> {
        Box::pin(async move {
            let (child, raw) = self.resolve_child(artist_id)?;
            let info = child.backend.artist_info(raw).await?;
            Ok(child.wrap_artist_info(info))
        })
    }

    fn top_songs<'a>(&'a self, artist_name: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(async move {
            if count == 0 {
                return Ok(Vec::new());
            }
            let eligible: Vec<&OmniChildEntry> = self
                .children
                .iter()
                .filter(|c| c.caps.browse_artists)
                .collect();
            if eligible.is_empty() {
                return Ok(Vec::new());
            }
            let results = join_all(eligible.iter().map(|c| async move {
                let songs = c.backend.top_songs(artist_name, count).await?;
                Ok::<Vec<Song>, anyhow::Error>(songs.into_iter().map(|s| c.wrap_song(s)).collect())
            }))
            .await;

            let mut lists = Vec::new();
            let mut first_err = None;
            for res in results {
                match res {
                    Ok(items) => lists.push(items),
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if lists.is_empty()
                && let Some(err) = first_err
            {
                return Err(err);
            }
            let mut out = interleave(lists);
            out.truncate(count);
            Ok(out)
        })
    }

    fn artist_top_songs<'a>(
        &'a self,
        artist_id: &'a str,
        artist_name: &'a str,
        count: usize,
    ) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(async move {
            let (child, raw) = self.resolve_child(artist_id)?;
            let songs = child
                .backend
                .artist_top_songs(raw, artist_name, count)
                .await?;
            Ok(songs.into_iter().map(|s| child.wrap_song(s)).collect())
        })
    }

    fn album<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<(Album, Vec<Song>)>> {
        Box::pin(async move {
            let (child, raw) = self.resolve_child(album_id)?;
            let (album, songs) = child.backend.album(raw).await?;
            Ok((
                child.wrap_album(album),
                songs.into_iter().map(|s| child.wrap_song(s)).collect(),
            ))
        })
    }

    fn album_list<'a>(
        &'a self,
        list: AlbumList,
        size: usize,
        offset: usize,
    ) -> BoxFuture<'a, Result<Vec<Album>>> {
        Box::pin(async move {
            let (albums, _more) = self.album_list_filtered(list, size, offset, None).await?;
            Ok(albums)
        })
    }

    fn album_list_filtered<'a>(
        &'a self,
        list: AlbumList,
        size: usize,
        offset: usize,
        source: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(Vec<Album>, bool)>> {
        Box::pin(async move {
            if size == 0 {
                return Ok((Vec::new(), false));
            }
            let eligible: Vec<&OmniChildEntry> = self
                .children
                .iter()
                .filter(|c| {
                    c.caps.browse_albums && source.is_none_or(|pid| c.profile_id == pid)
                })
                .collect();
            let n = eligible.len();
            if n == 0 {
                return Ok((Vec::new(), false));
            }
            if n == 1 {
                let child = eligible[0];
                let raw = child.backend.album_list(list, size, offset).await?;
                let more = raw.len() >= size;
                let wrapped = raw.into_iter().map(|a| child.wrap_album(a)).collect();
                return Ok((wrapped, more));
            }

            let child_size = size.div_ceil(n).max(4);
            let child_offset = offset / n;
            let results = join_all(eligible.iter().map(|c| async move {
                let raw = c.backend.album_list(list, child_size, child_offset).await?;
                let child_more = raw.len() >= child_size;
                let wrapped: Vec<Album> = raw.into_iter().map(|a| c.wrap_album(a)).collect();
                Ok::<(Vec<Album>, bool), anyhow::Error>((wrapped, child_more))
            }))
            .await;

            let mut lists = Vec::new();
            let mut any_more = false;
            let mut first_err = None;
            for res in results {
                match res {
                    Ok((items, child_more)) => {
                        any_more |= child_more;
                        lists.push(items);
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if lists.is_empty()
                && let Some(err) = first_err
            {
                return Err(err);
            }

            let merged = if list == AlbumList::Alphabetical {
                let mut all: Vec<Album> = lists.into_iter().flatten().collect();
                all.sort_by(|a, b| {
                    cmp_case_insensitive(&a.name, &b.name)
                        .then_with(|| cmp_case_insensitive(&a.artist, &b.artist))
                        .then_with(|| a.id.cmp(&b.id))
                });
                all
            } else {
                interleave(lists)
            };

            Ok((merged, any_more))
        })
    }

    fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
        Box::pin(async move {
            let eligible: Vec<&OmniChildEntry> = self
                .children
                .iter()
                .filter(|c| c.caps.playlists)
                .collect();
            if eligible.is_empty() {
                return Ok(Vec::new());
            }
            let results = join_all(eligible.iter().map(|c| async move {
                let playlists = c.backend.playlists().await?;
                Ok::<Vec<Playlist>, anyhow::Error>(
                    playlists.into_iter().map(|p| c.wrap_playlist(p)).collect(),
                )
            }))
            .await;

            let mut merged = Vec::new();
            let mut ok_count = 0usize;
            let mut first_err = None;
            for res in results {
                match res {
                    Ok(items) => {
                        ok_count += 1;
                        merged.extend(items);
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if ok_count == 0
                && let Some(err) = first_err
            {
                return Err(err);
            }
            merged.sort_by(|a, b| {
                cmp_case_insensitive(&a.name, &b.name).then_with(|| a.id.cmp(&b.id))
            });
            Ok(merged)
        })
    }

    fn playlist_songs<'a>(&'a self, playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(async move {
            let (child, raw) = self.resolve_child(playlist_id)?;
            let songs = child.backend.playlist_songs(raw).await?;
            Ok(songs.into_iter().map(|s| child.wrap_song(s)).collect())
        })
    }

    fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
        Box::pin(async move {
            let eligible: Vec<&OmniChildEntry> =
                self.children.iter().filter(|c| c.caps.starred).collect();
            if eligible.is_empty() {
                return Ok(Found::default());
            }
            let results = join_all(eligible.iter().map(|c| async move {
                let found = c.backend.starred().await?;
                Ok::<Found, anyhow::Error>(c.wrap_found(found))
            }))
            .await;

            let mut artist_lists = Vec::new();
            let mut album_lists = Vec::new();
            let mut song_lists = Vec::new();
            let mut ok_count = 0usize;
            let mut first_err = None;
            for res in results {
                match res {
                    Ok(f) => {
                        ok_count += 1;
                        artist_lists.push(f.artists);
                        album_lists.push(f.albums);
                        song_lists.push(f.songs);
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if ok_count == 0
                && let Some(err) = first_err
            {
                return Err(err);
            }
            Ok(Found {
                artists: interleave(artist_lists),
                albums: interleave(album_lists),
                songs: interleave(song_lists),
            })
        })
    }

    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Found>> {
        self.search_page_filtered(query, 0, 20, 0, 20, 0, 50, None)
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
        self.search_page_filtered(
            query,
            artist_offset,
            artist_count,
            album_offset,
            album_count,
            song_offset,
            song_count,
            None,
        )
    }

    fn search_page_filtered<'a>(
        &'a self,
        query: &'a str,
        artist_offset: usize,
        artist_count: usize,
        album_offset: usize,
        album_count: usize,
        song_offset: usize,
        song_count: usize,
        source: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Found>> {
        Box::pin(async move {
            let eligible: Vec<&OmniChildEntry> = self
                .children
                .iter()
                .filter(|c| c.caps.search && source.is_none_or(|pid| c.profile_id == pid))
                .collect();
            let n = eligible.len();
            if n == 0 {
                return Ok(Found::default());
            }
            if n == 1 {
                let child = eligible[0];
                let found = child
                    .backend
                    .search_page(
                        query,
                        artist_offset,
                        artist_count,
                        album_offset,
                        album_count,
                        song_offset,
                        song_count,
                    )
                    .await?;
                return Ok(child.wrap_found(found));
            }

            let ac = if artist_count == 0 {
                0
            } else {
                artist_count.div_ceil(n)
            };
            let alc = if album_count == 0 {
                0
            } else {
                album_count.div_ceil(n)
            };
            let sc = if song_count == 0 {
                0
            } else {
                song_count.div_ceil(n)
            };
            let ao = artist_offset / n;
            let alo = album_offset / n;
            let so = song_offset / n;

            let results = join_all(eligible.iter().map(|c| async move {
                let found = c
                    .backend
                    .search_page(query, ao, ac, alo, alc, so, sc)
                    .await?;
                Ok::<Found, anyhow::Error>(c.wrap_found(found))
            }))
            .await;

            let mut artist_lists = Vec::new();
            let mut album_lists = Vec::new();
            let mut song_lists = Vec::new();
            let mut ok_count = 0usize;
            let mut first_err = None;
            for res in results {
                match res {
                    Ok(f) => {
                        ok_count += 1;
                        artist_lists.push(f.artists);
                        album_lists.push(f.albums);
                        song_lists.push(f.songs);
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if ok_count == 0
                && let Some(err) = first_err
            {
                return Err(err);
            }
            Ok(Found {
                artists: interleave(artist_lists),
                albums: interleave(album_lists),
                songs: interleave(song_lists),
            })
        })
    }

    fn stations<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Station>>> {
        Box::pin(async move {
            let eligible: Vec<&OmniChildEntry> =
                self.children.iter().filter(|c| c.caps.radio).collect();
            if eligible.is_empty() {
                return Ok(Vec::new());
            }
            let results = join_all(eligible.iter().map(|c| async move {
                let stations = c.backend.stations().await?;
                Ok::<Vec<Station>, anyhow::Error>(
                    stations.into_iter().map(|st| c.wrap_station(st)).collect(),
                )
            }))
            .await;

            let mut lists = Vec::new();
            let mut first_err = None;
            for res in results {
                match res {
                    Ok(items) => lists.push(items),
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if lists.is_empty()
                && let Some(err) = first_err
            {
                return Err(err);
            }
            Ok(interleave(lists))
        })
    }

    fn similar_songs<'a>(&'a self, id: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(async move {
            let (child, raw) = self.resolve_child(id)?;
            if !child.caps.similar_mix {
                return Ok(Vec::new());
            }
            let songs = child.backend.similar_songs(raw, count).await?;
            Ok(songs.into_iter().map(|s| child.wrap_song(s)).collect())
        })
    }

    fn set_starred<'a>(&'a self, kind: StarKind, id: &'a str, on: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (child, raw) = self.resolve_child(id)?;
            child.backend.set_starred(kind, raw, on).await
        })
    }

    fn scrobble<'a>(&'a self, song_id: &'a str, submission: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (child, raw) = self.resolve_child(song_id)?;
            if !child.caps.scrobble {
                return Ok(());
            }
            child.backend.scrobble(raw, submission).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::PcmSource;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    struct DummyPcm;
    impl PcmSource for DummyPcm {
        fn channels(&self) -> u16 {
            2
        }
        fn sample_rate(&self) -> u32 {
            44_100
        }
        fn next_sample(&mut self) -> Option<f32> {
            None
        }
    }

    struct StubBackend {
        cache_key: String,
        caps: BackendCapabilities,
        fail: bool,
        artists: Vec<Artist>,
        albums: Vec<Album>,
        songs: Vec<Song>,
        playlists: Vec<Playlist>,
        stations: Vec<Station>,
        opened_songs: Mutex<Vec<Song>>,
        warmed_songs: AtomicUsize,
        scrobbles: Mutex<Vec<(String, bool)>>,
        stars: Mutex<Vec<(StarKind, String, bool)>>,
        top_song_calls: Mutex<Vec<(String, usize)>>,
        artist_calls: Mutex<Vec<String>>,
        album_calls: Mutex<Vec<String>>,
    }

    impl StubBackend {
        fn new(cache_key: &str, caps: BackendCapabilities) -> Self {
            Self {
                cache_key: cache_key.to_owned(),
                caps,
                fail: false,
                artists: Vec::new(),
                albums: Vec::new(),
                songs: Vec::new(),
                playlists: Vec::new(),
                stations: Vec::new(),
                opened_songs: Mutex::new(Vec::new()),
                warmed_songs: AtomicUsize::new(0),
                scrobbles: Mutex::new(Vec::new()),
                stars: Mutex::new(Vec::new()),
                top_song_calls: Mutex::new(Vec::new()),
                artist_calls: Mutex::new(Vec::new()),
                album_calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl MusicBackend for StubBackend {
        fn id(&self) -> &'static str {
            "stub"
        }

        fn display_name(&self) -> &'static str {
            "Stub"
        }

        fn cache_key(&self) -> String {
            self.cache_key.clone()
        }

        fn capabilities(&self) -> BackendCapabilities {
            self.caps
        }

        fn open_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
            self.opened_songs.lock().unwrap().push(song.clone());
            Box::pin(std::future::ready(Ok(AudioSource::Pcm {
                source: Box::new(DummyPcm),
                control: None,
            })))
        }

        fn warm_song<'a>(&'a self, _song: &'a Song) -> BoxFuture<'a, Result<()>> {
            self.warmed_songs.fetch_add(1, AtomicOrdering::SeqCst);
            Box::pin(std::future::ready(Ok(())))
        }

        fn cover_art<'a>(&'a self, id: &'a str, _size: u32) -> BoxFuture<'a, Result<Bytes>> {
            let payload = format!("{}:{id}", self.cache_key);
            Box::pin(std::future::ready(Ok(Bytes::from(payload))))
        }

        fn artists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Artist>>> {
            if self.fail {
                return Box::pin(std::future::ready(Err(anyhow!("artists failed"))));
            }
            Box::pin(std::future::ready(Ok(self.artists.clone())))
        }

        fn artist<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<(Artist, Vec<Album>)>> {
            self.artist_calls.lock().unwrap().push(artist_id.to_owned());
            let res = self
                .artists
                .iter()
                .find(|a| a.id == artist_id)
                .cloned()
                .map(|a| {
                    let albums = self
                        .albums
                        .iter()
                        .filter(|al| al.artist_id.as_deref() == Some(artist_id))
                        .cloned()
                        .collect();
                    (a, albums)
                })
                .ok_or_else(|| anyhow!("artist {artist_id} not found"));
            Box::pin(std::future::ready(res))
        }

        fn artist_info<'a>(&'a self, _artist_id: &'a str) -> BoxFuture<'a, Result<ArtistInfo>> {
            Box::pin(std::future::ready(Ok(ArtistInfo {
                biography: Some(format!("Bio from {}", self.cache_key)),
                similar_artist: self.artists.clone(),
            })))
        }

        fn top_songs<'a>(
            &'a self,
            artist_name: &'a str,
            count: usize,
        ) -> BoxFuture<'a, Result<Vec<Song>>> {
            self.top_song_calls
                .lock()
                .unwrap()
                .push((artist_name.to_owned(), count));
            if self.fail {
                return Box::pin(std::future::ready(Err(anyhow!("top_songs failed"))));
            }
            let mut out: Vec<Song> = self.songs.iter().take(count).cloned().collect();
            out.truncate(count);
            Box::pin(std::future::ready(Ok(out)))
        }

        fn album<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<(Album, Vec<Song>)>> {
            self.album_calls.lock().unwrap().push(album_id.to_owned());
            let res = self
                .albums
                .iter()
                .find(|a| a.id == album_id)
                .cloned()
                .map(|a| {
                    let songs = self
                        .songs
                        .iter()
                        .filter(|s| s.album_id.as_deref() == Some(album_id))
                        .cloned()
                        .collect();
                    (a, songs)
                })
                .ok_or_else(|| anyhow!("album {album_id} not found"));
            Box::pin(std::future::ready(res))
        }

        fn album_list<'a>(
            &'a self,
            _list: AlbumList,
            size: usize,
            offset: usize,
        ) -> BoxFuture<'a, Result<Vec<Album>>> {
            if self.fail {
                return Box::pin(std::future::ready(Err(anyhow!("album_list failed"))));
            }
            let page: Vec<Album> = self
                .albums
                .iter()
                .skip(offset)
                .take(size)
                .cloned()
                .collect();
            Box::pin(std::future::ready(Ok(page)))
        }

        fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
            if self.fail {
                return Box::pin(std::future::ready(Err(anyhow!("playlists failed"))));
            }
            Box::pin(std::future::ready(Ok(self.playlists.clone())))
        }

        fn playlist_songs<'a>(&'a self, _playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
            Box::pin(std::future::ready(Ok(self.songs.clone())))
        }

        fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
            if self.fail {
                return Box::pin(std::future::ready(Err(anyhow!("starred failed"))));
            }
            Box::pin(std::future::ready(Ok(Found {
                artists: self.artists.clone(),
                albums: self.albums.clone(),
                songs: self.songs.clone(),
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
            if self.fail {
                return Box::pin(std::future::ready(Err(anyhow!("search failed"))));
            }
            let q = query.to_lowercase();
            let found = Found {
                artists: self
                    .artists
                    .iter()
                    .filter(|a| a.name.to_lowercase().contains(&q))
                    .skip(artist_offset)
                    .take(artist_count)
                    .cloned()
                    .collect(),
                albums: self
                    .albums
                    .iter()
                    .filter(|a| a.name.to_lowercase().contains(&q))
                    .skip(album_offset)
                    .take(album_count)
                    .cloned()
                    .collect(),
                songs: self
                    .songs
                    .iter()
                    .filter(|s| s.title.to_lowercase().contains(&q))
                    .skip(song_offset)
                    .take(song_count)
                    .cloned()
                    .collect(),
            };
            Box::pin(std::future::ready(Ok(found)))
        }

        fn stations<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Station>>> {
            if self.fail {
                return Box::pin(std::future::ready(Err(anyhow!("stations failed"))));
            }
            Box::pin(std::future::ready(Ok(self.stations.clone())))
        }

        fn set_starred<'a>(
            &'a self,
            kind: StarKind,
            id: &'a str,
            on: bool,
        ) -> BoxFuture<'a, Result<()>> {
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

    fn make_artist(id: &str, name: &str) -> Artist {
        Artist {
            id: id.into(),
            name: name.into(),
            cover_art: Some(format!("cov-{id}")),
            ..Artist::default()
        }
    }

    fn make_album(id: &str, name: &str, artist_id: &str) -> Album {
        Album {
            id: id.into(),
            name: name.into(),
            artist: "Artist".into(),
            artist_id: Some(artist_id.into()),
            cover_art: Some(format!("cov-{id}")),
            ..Album::default()
        }
    }

    fn make_song(id: &str, title: &str, album_id: &str, artist_id: &str) -> Song {
        Song {
            id: id.into(),
            title: title.into(),
            artist: "Artist".into(),
            album: "Album".into(),
            album_id: Some(album_id.into()),
            artist_id: Some(artist_id.into()),
            cover_art: Some(format!("cov-{id}")),
            ..Song::default()
        }
    }

    #[test]
    fn encode_decode_preserves_colons_urls_and_slashes() {
        let cases = [
            "simple-id",
            "https://cdn.example.com:8443/art/cover.jpg?size=300",
            "url:http://stream.fm:8000/live/mp3",
            "r0/Artist Name/Album (2025)/01 Track.flac",
            "a:b:c:d",
        ];
        for raw in cases {
            let encoded = encode_id("a1b2c3d4", raw);
            assert_eq!(decode_id(&encoded), Some(("a1b2c3d4", raw)));
        }
        assert_eq!(decode_id("plain-id"), None);
        assert_eq!(decode_id("omni::raw"), None);
        assert_eq!(decode_id("omni:a1b2c3d4:"), None);
        assert_eq!(decode_id("omni:no-colon"), None);
    }

    #[tokio::test]
    async fn fan_out_merges_interleaves_and_sorts_alphabetically() {
        let mut a = StubBackend::new("ck-a", BackendCapabilities::all());
        a.artists = vec![make_artist("ar-z", "Zebra"), make_artist("ar-b", "Beta")];
        a.albums = vec![
            make_album("al-a1", "Zeta", "ar-z"),
            make_album("al-a2", "Beta Album", "ar-b"),
        ];
        a.songs = vec![
            make_song("s-a1", "Alpha Track", "al-a1", "ar-z"),
            make_song("s-a2", "Alpha Two", "al-a2", "ar-b"),
        ];
        a.playlists = vec![Playlist {
            id: "pl-z".into(),
            name: "Zzz Mix".into(),
            song_count: 2,
            source: None,
        }];
        a.stations = vec![Station {
            id: "st-a1".into(),
            name: "Station A1".into(),
            stream_url: "https://a/1".into(),
            source: None,
        }];

        let mut b = StubBackend::new("ck-b", BackendCapabilities::all());
        b.artists = vec![make_artist("ar-a", "alpha")];
        b.albums = vec![
            make_album("al-b1", "alpha album", "ar-a"),
            make_album("al-b2", "Gamma", "ar-a"),
        ];
        b.songs = vec![make_song("s-b1", "Alpha B", "al-b1", "ar-a")];
        b.playlists = vec![Playlist {
            id: "pl-a".into(),
            name: "ambient".into(),
            song_count: 1,
            source: None,
        }];
        b.stations = vec![Station {
            id: "st-b1".into(),
            name: "Station B1".into(),
            stream_url: "https://b/1".into(),
            source: None,
        }];

        let omni = OmniBackend::new(vec![
            OmniChild {
                profile_id: "subsonic:a".into(),
                provider: "subsonic".into(),
                label: "Server A".into(),
                backend: Arc::new(a),
            },
            OmniChild {
                profile_id: "local:b".into(),
                provider: "local".into(),
                label: "Local B".into(),
                backend: Arc::new(b),
            },
        ]);

        assert_eq!(omni.id(), "omni");
        assert_eq!(omni.display_name(), "All Providers");
        assert_eq!(omni.omni_profiles().len(), 2);
        assert_eq!(omni.child_backends().len(), 2);

        // Artists sorted case-insensitively with source tags.
        let artists = omni.artists().await.unwrap();
        let names: Vec<&str> = artists.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "Beta", "Zebra"]);
        assert_eq!(
            artists[0].source.as_deref().map(|s| s.profile_id.as_str()),
            Some("local:b")
        );
        assert_eq!(
            artists[1].source.as_deref().map(|s| s.label.as_str()),
            Some("Server A")
        );

        // Playlists sorted case-insensitively.
        let playlists = omni.playlists().await.unwrap();
        assert_eq!(
            playlists.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            vec!["ambient", "Zzz Mix"]
        );

        // Newest albums round-robin interleaved: A1, B1, A2, B2.
        let newest = omni.album_list(AlbumList::Newest, 10, 0).await.unwrap();
        assert_eq!(
            newest.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            vec!["Zeta", "alpha album", "Beta Album", "Gamma"]
        );

        // Alphabetical albums merged & sorted case-insensitively.
        let alpha = omni
            .album_list(AlbumList::Alphabetical, 10, 0)
            .await
            .unwrap();
        assert_eq!(
            alpha.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            vec!["alpha album", "Beta Album", "Gamma", "Zeta"]
        );

        // Starred songs round-robin interleaved: A1, B1, A2.
        let starred = omni.starred().await.unwrap();
        assert_eq!(
            starred
                .songs
                .iter()
                .map(|s| s.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Alpha Track", "Alpha B", "Alpha Two"]
        );

        // Stations round-robin interleaved.
        let stations = omni.stations().await.unwrap();
        assert_eq!(
            stations.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["Station A1", "Station B1"]
        );
    }

    #[tokio::test]
    async fn partial_child_failure_tolerated_and_all_failure_errors() {
        let mut failing = StubBackend::new("ck-fail", BackendCapabilities::all());
        failing.fail = true;

        let mut healthy = StubBackend::new("ck-ok", BackendCapabilities::all());
        healthy.artists = vec![make_artist("ar-1", "Healthy Artist")];
        healthy.albums = vec![make_album("al-1", "Healthy Album", "ar-1")];
        healthy.songs = vec![make_song("s-1", "Healthy Song", "al-1", "ar-1")];

        let omni = OmniBackend::new(vec![
            OmniChild {
                profile_id: "subsonic:fail".into(),
                provider: "subsonic".into(),
                label: "Broken".into(),
                backend: Arc::new(failing),
            },
            OmniChild {
                profile_id: "local:ok".into(),
                provider: "local".into(),
                label: "Local".into(),
                backend: Arc::new(healthy),
            },
        ]);

        assert_eq!(omni.artists().await.unwrap().len(), 1);
        assert_eq!(
            omni.album_list(AlbumList::Newest, 10, 0).await.unwrap().len(),
            1
        );
        assert_eq!(omni.search("healthy").await.unwrap().songs.len(), 1);

        // If ALL eligible children fail, error is returned.
        let mut failing_only = StubBackend::new("ck-f2", BackendCapabilities::all());
        failing_only.fail = true;
        let all_bad = OmniBackend::new(vec![OmniChild {
            profile_id: "subsonic:bad".into(),
            provider: "subsonic".into(),
            label: "Bad".into(),
            backend: Arc::new(failing_only),
        }]);
        assert!(all_bad.artists().await.is_err());
        assert!(all_bad.album_list(AlbumList::Newest, 10, 0).await.is_err());
    }

    #[tokio::test]
    async fn capability_gating_skips_incapable_children_and_noops_scrobble_and_warm() {
        let radio_caps = BackendCapabilities {
            radio: true,
            search: true,
            ..BackendCapabilities::none()
        };
        let mut radio = StubBackend::new("ck-radio", radio_caps);
        radio.fail = true; // Would fail if queried for artists/albums/playlists!
        radio.stations = vec![Station {
            id: "st-1".into(),
            name: "Jazz FM".into(),
            stream_url: "https://jazz/live".into(),
            source: None,
        }];
        radio.songs = vec![make_song("url:https://jazz/live", "Jazz Live", "", "")];
        let radio = Arc::new(radio);

        let local_caps = BackendCapabilities {
            browse_home: true,
            browse_artists: true,
            browse_albums: true,
            playlists: true,
            starred: true,
            search: true,
            scrobble: false,
            warm_prefetch: false,
            ..BackendCapabilities::none()
        };
        let mut local = StubBackend::new("ck-local", local_caps);
        local.artists = vec![make_artist("r0/air", "Air")];
        local.albums = vec![make_album("al-1", "Moon Safari", "r0/air")];
        local.songs = vec![make_song("r0/air/01.flac", "La Femme", "al-1", "r0/air")];
        let local = Arc::new(local);

        let mut plex_caps = BackendCapabilities::all();
        plex_caps.warm_prefetch = true;
        let mut plex = StubBackend::new("ck-plex", plex_caps);
        plex.songs = vec![make_song("300", "One More Time", "200", "100")];
        let plex = Arc::new(plex);

        let omni = OmniBackend::new(vec![
            OmniChild {
                profile_id: "radio:default".into(),
                provider: "radio".into(),
                label: "Radio".into(),
                backend: Arc::clone(&radio) as Arc<dyn MusicBackend>,
            },
            OmniChild {
                profile_id: "local:music".into(),
                provider: "local".into(),
                label: "Local".into(),
                backend: Arc::clone(&local) as Arc<dyn MusicBackend>,
            },
            OmniChild {
                profile_id: "plex:home".into(),
                provider: "plex".into(),
                label: "Plex".into(),
                backend: Arc::clone(&plex) as Arc<dyn MusicBackend>,
            },
        ]);

        // Union capabilities include both radio and warm_prefetch.
        assert!(omni.capabilities().radio);
        assert!(omni.capabilities().warm_prefetch);
        assert!(omni.capabilities().scrobble);

        // `artists()` skips radio (which has `fail = true` and `browse_artists = false`).
        let artists = omni.artists().await.unwrap();
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "Air");

        // `scrobble` and `warm_song` are silent no-ops for local (`scrobble = false`, `warm_prefetch = false`).
        let local_songs = omni.starred().await.unwrap().songs;
        let local_song = local_songs
            .iter()
            .find(|s| s.source.as_deref().map(|src| src.profile_id.as_str()) == Some("local:music"))
            .unwrap();
        omni.scrobble(&local_song.id, true).await.unwrap();
        omni.warm_song(local_song).await.unwrap();
        assert!(local.scrobbles.lock().unwrap().is_empty());
        assert_eq!(local.warmed_songs.load(AtomicOrdering::SeqCst), 0);

        // `scrobble` and `warm_song` DO route to plex (where both capabilities are true).
        let plex_song = local_songs
            .iter()
            .find(|s| s.source.as_deref().map(|src| src.profile_id.as_str()) == Some("plex:home"))
            .unwrap();
        omni.scrobble(&plex_song.id, true).await.unwrap();
        omni.warm_song(plex_song).await.unwrap();
        assert_eq!(
            plex.scrobbles.lock().unwrap().as_slice(),
            &[("300".to_owned(), true)]
        );
        assert_eq!(plex.warmed_songs.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn direct_routing_unwraps_ids_and_routes_to_owning_child() {
        let mut a = StubBackend::new("ck-a", BackendCapabilities::all());
        a.artists = vec![make_artist("ar-1", "Daft Punk")];
        a.albums = vec![make_album("al-1", "Discovery", "ar-1")];
        a.songs = vec![make_song("s-1", "Aerodynamic", "al-1", "ar-1")];
        let a = Arc::new(a);

        let mut b = StubBackend::new("ck-b", BackendCapabilities::all());
        b.artists = vec![make_artist("ar-1", "Other Band")]; // Same raw ID as child A!
        b.albums = vec![make_album("al-1", "Other Album", "ar-1")];
        b.songs = vec![make_song("s-1", "Other Track", "al-1", "ar-1")];
        let b = Arc::new(b);

        let omni = OmniBackend::new(vec![
            OmniChild {
                profile_id: "subsonic:a".into(),
                provider: "subsonic".into(),
                label: "Sub A".into(),
                backend: Arc::clone(&a) as Arc<dyn MusicBackend>,
            },
            OmniChild {
                profile_id: "jellyfin:b".into(),
                provider: "jellyfin".into(),
                label: "JF B".into(),
                backend: Arc::clone(&b) as Arc<dyn MusicBackend>,
            },
        ]);

        let artists = omni.artists().await.unwrap();
        let daft = artists.iter().find(|ar| ar.name == "Daft Punk").unwrap();
        let other = artists.iter().find(|ar| ar.name == "Other Band").unwrap();
        assert_ne!(daft.id, other.id);

        // `artist` routes directly to owning child.
        let (ar, albums) = omni.artist(&daft.id).await.unwrap();
        assert_eq!(ar.name, "Daft Punk");
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].name, "Discovery");
        assert_eq!(a.artist_calls.lock().unwrap().as_slice(), &["ar-1"]);
        assert!(b.artist_calls.lock().unwrap().is_empty());

        // `artist_top_songs` routes ONLY to child A, not child B.
        let top = omni.artist_top_songs(&daft.id, &daft.name, 5).await.unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].title, "Aerodynamic");
        assert_eq!(a.top_song_calls.lock().unwrap().len(), 1);
        assert!(b.top_song_calls.lock().unwrap().is_empty());

        // `album` routes to owning child and wraps tracks.
        let (album, songs) = omni.album(&albums[0].id).await.unwrap();
        assert_eq!(album.name, "Discovery");
        assert_eq!(songs.len(), 1);
        assert_eq!(songs[0].title, "Aerodynamic");
        assert_eq!(
            songs[0].source.as_deref().map(|s| s.profile_id.as_str()),
            Some("subsonic:a")
        );

        // `open_song` unwraps all IDs and strips `source` before calling child.
        let _ = omni.open_song(&songs[0]).await.unwrap();
        {
            let opened = a.opened_songs.lock().unwrap();
            assert_eq!(opened.len(), 1);
            assert_eq!(opened[0].id, "s-1");
            assert_eq!(opened[0].album_id.as_deref(), Some("al-1"));
            assert_eq!(opened[0].artist_id.as_deref(), Some("ar-1"));
            assert_eq!(opened[0].cover_art.as_deref(), Some("cov-s-1"));
            assert!(opened[0].source.is_none());
        }

        // `set_starred` unwraps ID and routes to owning child.
        omni.set_starred(StarKind::Album, &album.id, true)
            .await
            .unwrap();
        assert_eq!(
            a.stars.lock().unwrap().as_slice(),
            &[(StarKind::Album, "al-1".to_owned(), true)]
        );
        assert!(b.stars.lock().unwrap().is_empty());

        // `resolve_cover_target` returns the child's cache_key and raw cover ID.
        let cov_id = album.cover_art.as_deref().unwrap();
        let (target, raw_cov) = omni.resolve_cover_target(cov_id).unwrap();
        assert_eq!(target.cache_key(), "ck-a");
        assert_eq!(raw_cov, "cov-al-1");
    }

    #[tokio::test]
    async fn covers_fetch_from_omni_reuses_child_cache_directory() {
        let child_key = format!("velplay-omni-cover-test-{}", std::process::id());
        let mut child = StubBackend::new(&child_key, BackendCapabilities::all());
        child.albums = vec![make_album("al-99", "Cover Album", "ar-1")];
        let child = Arc::new(child);

        let omni = OmniBackend::new(vec![OmniChild {
            profile_id: "subsonic:cover-test".into(),
            provider: "subsonic".into(),
            label: "Cover Sub".into(),
            backend: Arc::clone(&child) as Arc<dyn MusicBackend>,
        }]);

        let albums = omni.album_list(AlbumList::Newest, 5, 0).await.unwrap();
        let cov_id = albums[0].cover_art.as_deref().unwrap();
        let omni_path = crate::covers::fetch_from(&omni, cov_id).await.unwrap();
        let child_cached = crate::covers::cached_for(child.as_ref(), "cov-al-99");
        let omni_cached = crate::covers::cached_for(&omni, cov_id);
        assert_eq!(child_cached.as_deref(), Some(omni_path.as_path()));
        assert_eq!(omni_cached.as_deref(), Some(omni_path.as_path()));
        assert_eq!(
            omni_path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()),
            Some(child_key.as_str())
        );

        let _ = std::fs::remove_dir_all(omni_path.parent().unwrap());
    }

    #[tokio::test]
    async fn source_filtering_and_multi_child_pagination_more_flag() {
        let mut a = StubBackend::new("ck-a", BackendCapabilities::all());
        // Child A has only 2 albums (exhausts early on page 0).
        a.albums = (0..2)
            .map(|i| make_album(&format!("a-{i}"), &format!("A Album {i}"), "ar-a"))
            .collect();
        a.songs = vec![make_song("sa-1", "Shared Query Song A", "a-0", "ar-a")];

        let mut b = StubBackend::new("ck-b", BackendCapabilities::all());
        // Child B has 10 albums (still has more after page 0).
        b.albums = (0..10)
            .map(|i| make_album(&format!("b-{i}"), &format!("B Album {i}"), "ar-b"))
            .collect();
        b.songs = vec![make_song("sb-1", "Shared Query Song B", "b-0", "ar-b")];

        let omni = OmniBackend::new(vec![
            OmniChild {
                profile_id: "subsonic:a".into(),
                provider: "subsonic".into(),
                label: "Sub A".into(),
                backend: Arc::new(a),
            },
            OmniChild {
                profile_id: "plex:b".into(),
                provider: "plex".into(),
                label: "Plex B".into(),
                backend: Arc::new(b),
            },
        ]);

        // Unfiltered pagination: size=8 -> child_size=4; A returns 2 (<4), B returns 4 (>=4) -> more=true!
        let (page0, more0) = omni
            .album_list_filtered(AlbumList::Newest, 8, 0, None)
            .await
            .unwrap();
        assert_eq!(page0.len(), 6);
        assert!(more0, "more must be true while child B still has items");

        // Source-filtered album_list_filtered restricts strictly to child A.
        let (only_a, more_a) = omni
            .album_list_filtered(AlbumList::Newest, 8, 0, Some("subsonic:a"))
            .await
            .unwrap();
        assert_eq!(only_a.len(), 2);
        assert!(!more_a);
        assert!(
            only_a
                .iter()
                .all(|al| al.source.as_deref().map(|s| s.profile_id.as_str()) == Some("subsonic:a"))
        );

        // Source-filtered search_page_filtered restricts strictly to child B.
        let found_b = omni
            .search_page_filtered("shared", 0, 5, 0, 5, 0, 5, Some("plex:b"))
            .await
            .unwrap();
        assert_eq!(found_b.songs.len(), 1);
        assert_eq!(found_b.songs[0].title, "Shared Query Song B");
    }
}
