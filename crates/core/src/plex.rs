//! Native Plex Media Server music backend.

use crate::backend::{
    AudioSource, AuthKind, BackendCapabilities, BoxFuture, MusicBackend, ProviderDescriptor,
};
use crate::model::{Album, AlbumList, Artist, ArtistInfo, Found, Playlist, Song, StarKind};
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::Deserialize;
use std::collections::VecDeque;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CLIENT_ID: &str = "velplay";
const PRODUCT_NAME: &str = "velplay";
const PRODUCT_VERSION: &str = env!("CARGO_PKG_VERSION");
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PLEX_IDENTIFIER: &str = "com.plexapp.plugins.library";
const STAR_RATING_THRESHOLD: f64 = 8.0;
const PART_CACHE_CAP: usize = 64;

type PartCacheEntry = (String, (String, Option<String>));

struct PlexInner {
    http: reqwest::Client,
    server: String,
    token: String,
    section_id: String,
    machine_id: String,
    client_id: String,
    cache_key: String,
    part_cache: Mutex<VecDeque<PartCacheEntry>>,
}

/// Native client for a Plex Media Server music library.
#[derive(Clone)]
pub struct PlexClient(Arc<PlexInner>);

/// Feature flags advertised by the Plex backend (everything except live radio).
pub const fn capabilities() -> BackendCapabilities {
    BackendCapabilities {
        radio: false,
        warm_prefetch: true,
        ..BackendCapabilities::all()
    }
}

/// Provider metadata for the compiled-in Plex backend.
pub fn descriptor() -> ProviderDescriptor {
    ProviderDescriptor {
        id: "plex".to_owned(),
        name: "Plex".to_owned(),
        auth: AuthKind::Token,
        capabilities: capabilities(),
    }
}

/// Accepts `plex.example.com:32400` as well as full URLs; defaults to https
/// while preserving explicit `http://` schemes.
pub fn normalize_server(server: &str) -> String {
    let server = server.trim().trim_end_matches('/');
    if server.contains("://") {
        server.to_owned()
    } else {
        format!("https://{server}")
    }
}

fn album_list_query_param(list: AlbumList) -> (&'static str, &'static str) {
    match list {
        AlbumList::Newest => ("sort", "addedAt:desc"),
        AlbumList::Recent => ("sort", "lastViewedAt:desc"),
        AlbumList::Frequent => ("sort", "viewCount:desc"),
        AlbumList::Random => ("sort", "random"),
        AlbumList::Alphabetical => ("sort", "titleSort:asc"),
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == s.len() {
            Some(s)
        } else {
            Some(trimmed.to_owned())
        }
    })
}

fn non_empty_str(value: Option<&str>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn is_starred(user_rating: Option<f64>) -> bool {
    user_rating.is_some_and(|r| r >= STAR_RATING_THRESHOLD)
}

fn de_string_or_int<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl serde::de::Visitor<'_> for Visitor {
        type Value = String;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string or integer")
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<String, E> {
            Ok(v.to_owned())
        }

        fn visit_string<E>(self, v: String) -> std::result::Result<String, E> {
            Ok(v)
        }

        fn visit_u64<E>(self, v: u64) -> std::result::Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<String, E> {
            Ok(v.to_string())
        }
    }
    deserializer.deserialize_any(Visitor)
}

fn de_opt_string_or_int<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("null, a string, or an integer")
        }

        fn visit_none<E>(self) -> std::result::Result<Option<String>, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> std::result::Result<Option<String>, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, d: D2) -> std::result::Result<Option<String>, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            de_string_or_int(d).map(|s| (!s.is_empty()).then_some(s))
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<Option<String>, E> {
            Ok((!v.is_empty()).then(|| v.to_owned()))
        }

        fn visit_string<E>(self, v: String) -> std::result::Result<Option<String>, E> {
            Ok((!v.is_empty()).then_some(v))
        }

        fn visit_u64<E>(self, v: u64) -> std::result::Result<Option<String>, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<Option<String>, E> {
            Ok(Some(v.to_string()))
        }
    }
    deserializer.deserialize_any(Visitor)
}

fn de_opt_num<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: FromStr + TryFrom<u64> + TryFrom<i64>,
{
    struct Visitor<T>(std::marker::PhantomData<T>);

    impl<'de, T> serde::de::Visitor<'de> for Visitor<T>
    where
        T: FromStr + TryFrom<u64> + TryFrom<i64>,
    {
        type Value = Option<T>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("null, a number, or a numeric string")
        }

        fn visit_none<E>(self) -> std::result::Result<Option<T>, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> std::result::Result<Option<T>, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, d: D2) -> std::result::Result<Option<T>, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            de_opt_num(d)
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Option<T>, E> {
            Ok(T::try_from(v).ok())
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Option<T>, E> {
            Ok(T::try_from(v).ok())
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Option<T>, E> {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            Ok(trimmed.parse::<T>().ok())
        }
    }

    deserializer.deserialize_any(Visitor(std::marker::PhantomData))
}

fn de_opt_f64<'de, D>(deserializer: D) -> std::result::Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Option<f64>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("null, a float, an integer, or a numeric string")
        }

        fn visit_none<E>(self) -> std::result::Result<Option<f64>, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> std::result::Result<Option<f64>, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, d: D2) -> std::result::Result<Option<f64>, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            de_opt_f64(d)
        }

        fn visit_f64<E>(self, v: f64) -> std::result::Result<Option<f64>, E> {
            Ok(Some(v))
        }

        fn visit_u64<E>(self, v: u64) -> std::result::Result<Option<f64>, E> {
            Ok(Some(v as f64))
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<Option<f64>, E> {
            Ok(Some(v as f64))
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<Option<f64>, E> {
            Ok(v.trim().parse::<f64>().ok())
        }
    }
    deserializer.deserialize_any(Visitor)
}

#[derive(Debug, Default, Deserialize)]
struct PlexEnvelope {
    #[serde(default, rename = "MediaContainer")]
    media_container: PlexMediaContainer,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlexMediaContainer {
    #[serde(default)]
    machine_identifier: Option<String>,
    #[serde(default, rename = "Directory")]
    directory: Vec<PlexDirectory>,
    #[serde(default, rename = "Metadata")]
    metadata: Vec<PlexMetadata>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlexDirectory {
    #[serde(default, deserialize_with = "de_string_or_int")]
    key: String,
    #[serde(default, rename = "type")]
    section_type: Option<String>,
    #[serde(default)]
    title: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlexMetadata {
    #[serde(default, deserialize_with = "de_string_or_int")]
    rating_key: String,
    #[serde(default, rename = "type")]
    item_type: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    parent_title: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string_or_int")]
    parent_rating_key: Option<String>,
    #[serde(default)]
    grandparent_title: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string_or_int")]
    grandparent_rating_key: Option<String>,
    #[serde(default)]
    original_title: Option<String>,
    #[serde(default, deserialize_with = "de_opt_num")]
    year: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_num")]
    index: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_num")]
    parent_index: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_num")]
    child_count: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_num")]
    leaf_count: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_num")]
    duration: Option<u64>,
    #[serde(default)]
    thumb: Option<String>,
    #[serde(default)]
    parent_thumb: Option<String>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    user_rating: Option<f64>,
    #[serde(default, rename = "Media")]
    media: Vec<PlexMedia>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlexMedia {
    #[serde(default)]
    container: Option<String>,
    #[serde(default)]
    audio_codec: Option<String>,
    #[serde(default, deserialize_with = "de_opt_num")]
    bitrate: Option<u32>,
    #[serde(default, rename = "Part")]
    part: Vec<PlexPart>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlexPart {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    container: Option<String>,
    #[serde(default, rename = "Stream")]
    stream: Vec<PlexStream>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlexStream {
    #[serde(default, deserialize_with = "de_opt_num")]
    stream_type: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_num")]
    sampling_rate: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_num")]
    bit_depth: Option<u8>,
    #[serde(default)]
    codec: Option<String>,
    #[serde(default, deserialize_with = "de_opt_num")]
    bitrate: Option<u32>,
}

impl PlexMetadata {
    fn first_audio_stream(&self) -> Option<&PlexStream> {
        let part = self.media.first()?.part.first()?;
        part.stream
            .iter()
            .find(|s| s.stream_type == Some(2))
            .or_else(|| part.stream.first())
    }

    fn media_suffix(&self) -> Option<String> {
        let first_media = self.media.first();
        let first_part = first_media.and_then(|m| m.part.first());
        let audio_stream = self.first_audio_stream();

        first_media
            .and_then(|m| {
                non_empty_str(m.container.as_deref())
                    .or_else(|| non_empty_str(m.audio_codec.as_deref()))
            })
            .or_else(|| first_part.and_then(|p| non_empty_str(p.container.as_deref())))
            .or_else(|| audio_stream.and_then(|s| non_empty_str(s.codec.as_deref())))
    }

    fn part_key(&self) -> Option<&str> {
        self.media
            .first()?
            .part
            .first()?
            .key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
    }

    fn into_artist(self) -> Artist {
        Artist {
            id: self.rating_key,
            name: self.title,
            album_count: self.child_count.or(self.leaf_count).unwrap_or(0),
            starred: is_starred(self.user_rating),
            cover_art: non_empty(self.thumb),
            source: None,
        }
    }

    fn into_album(self) -> Album {
        Album {
            id: self.rating_key,
            name: self.title,
            artist: self.parent_title.unwrap_or_default(),
            artist_id: self.parent_rating_key,
            year: self.year,
            song_count: self.leaf_count.or(self.child_count).unwrap_or(0),
            duration: self.duration.unwrap_or(0) / 1000,
            starred: is_starred(self.user_rating),
            cover_art: non_empty(self.thumb),
            source: None,
        }
    }

    fn into_song(self) -> Song {
        let suffix = self.media_suffix();
        let audio_stream = self.first_audio_stream();
        let bit_rate = self
            .media
            .first()
            .and_then(|m| m.bitrate)
            .or_else(|| audio_stream.and_then(|s| s.bitrate));
        let sampling_rate = audio_stream.and_then(|s| s.sampling_rate);
        let bit_depth = audio_stream.and_then(|s| s.bit_depth);

        let artist = non_empty(self.original_title)
            .or_else(|| non_empty(self.grandparent_title))
            .unwrap_or_default();
        let cover_art = non_empty(self.thumb).or_else(|| non_empty(self.parent_thumb));

        Song {
            id: self.rating_key,
            title: self.title,
            artist,
            album: self.parent_title.unwrap_or_default(),
            track: self.index,
            disc_number: self.parent_index,
            duration: self.duration.unwrap_or(0) / 1000,
            suffix,
            content_type: None,
            bit_rate,
            sampling_rate,
            bit_depth,
            album_id: self.parent_rating_key,
            artist_id: self.grandparent_rating_key,
            starred: is_starred(self.user_rating),
            cover_art,
            source: None,
        }
    }

    fn into_playlist(self) -> Playlist {
        Playlist {
            id: self.rating_key,
            name: self.title,
            song_count: self.leaf_count.unwrap_or(0),
            source: None,
        }
    }
}

impl PlexClient {
    /// Connects to a Plex Media Server, authenticates with `token`, and resolves
    /// the music library section (`type == "artist"` or `section_override`).
    pub async fn connect(
        server: &str,
        token: &str,
        section_override: Option<&str>,
    ) -> Result<Self> {
        let server = normalize_server(server);
        if server == "https://" || server.is_empty() {
            bail!("Plex server URL cannot be empty");
        }
        let token = token.trim().to_owned();
        if token.is_empty() {
            bail!("Plex token cannot be empty");
        }

        let http = reqwest::Client::builder()
            .user_agent(concat!("velplay/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(30))
            .build()?;

        let client_id = CLIENT_ID.to_owned();
        let url = format!("{server}/library/sections");
        let resp = http
            .get(&url)
            .header(ACCEPT, "application/json")
            .header("X-Plex-Token", &token)
            .header("X-Plex-Client-Identifier", &client_id)
            .header("X-Plex-Product", PRODUCT_NAME)
            .header("X-Plex-Version", PRODUCT_VERSION)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("failed to reach Plex server at {server}"))?;

        if matches!(resp.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            bail!(
                "Plex authentication failed (HTTP {}): check your X-Plex-Token",
                resp.status().as_u16()
            );
        }
        let resp = resp
            .error_for_status()
            .context("Plex /library/sections returned an error")?;
        let bytes = resp
            .bytes()
            .await
            .context("failed reading Plex /library/sections response")?;
        let envelope: PlexEnvelope = serde_json::from_slice(&bytes)
            .context("failed parsing Plex /library/sections JSON")?;

        let container = envelope.media_container;
        let machine_id = non_empty(container.machine_identifier).unwrap_or_else(|| server.clone());

        let section = if let Some(override_val) = section_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            container
                .directory
                .iter()
                .find(|d| d.key == override_val)
                .or_else(|| {
                    container
                        .directory
                        .iter()
                        .find(|d| d.title.eq_ignore_ascii_case(override_val))
                })
                .ok_or_else(|| anyhow!("Plex library section {override_val:?} not found"))?
        } else {
            container
                .directory
                .iter()
                .find(|d| d.section_type.as_deref() == Some("artist"))
                .ok_or_else(|| {
                    anyhow!("no music library section (type \"artist\") found on Plex server")
                })?
        };

        let section_id = section.key.clone();
        let cache_key = format!(
            "plex-{:x}",
            md5::compute(format!("{server}|{machine_id}").as_bytes())
        );

        Ok(Self(Arc::new(PlexInner {
            http,
            server,
            token,
            section_id,
            machine_id,
            client_id,
            cache_key,
            part_cache: Mutex::new(VecDeque::new()),
        })))
    }

    pub fn server(&self) -> &str {
        &self.0.server
    }

    pub fn section_id(&self) -> &str {
        &self.0.section_id
    }

    pub fn machine_id(&self) -> &str {
        &self.0.machine_id
    }

    pub fn cache_key(&self) -> &str {
        &self.0.cache_key
    }

    fn resolve_path(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_owned()
        } else if path.starts_with('/') {
            format!("{}{}", self.0.server, path)
        } else {
            format!("{}/{}", self.0.server, path)
        }
    }

    fn apply_plex_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("X-Plex-Token", &self.0.token)
            .header("X-Plex-Client-Identifier", &self.0.client_id)
            .header("X-Plex-Product", PRODUCT_NAME)
            .header("X-Plex-Version", PRODUCT_VERSION)
    }

    fn get_api(&self, path: &str, params: &[(&str, &str)]) -> reqwest::RequestBuilder {
        self.apply_plex_headers(self.0.http.get(self.resolve_path(path)))
            .header(ACCEPT, "application/json")
            .query(params)
    }

    fn put_api(&self, path: &str, params: &[(&str, &str)]) -> reqwest::RequestBuilder {
        self.apply_plex_headers(self.0.http.put(self.resolve_path(path)))
            .header(ACCEPT, "application/json")
            .query(params)
    }

    async fn fetch_container(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<PlexMediaContainer> {
        let resp = self
            .get_api(path, params)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("Plex request to {path} failed"))?;
        if matches!(resp.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            bail!("Plex authentication failed (HTTP {})", resp.status().as_u16());
        }
        let bytes = resp
            .error_for_status()
            .with_context(|| format!("Plex error response from {path}"))?
            .bytes()
            .await
            .with_context(|| format!("failed reading Plex response from {path}"))?;
        let envelope: PlexEnvelope = serde_json::from_slice(&bytes)
            .with_context(|| format!("failed parsing Plex JSON from {path}"))?;
        Ok(envelope.media_container)
    }

    fn section_all_path(&self) -> String {
        format!("/library/sections/{}/all", self.0.section_id)
    }

    pub async fn artists(&self) -> Result<Vec<Artist>> {
        let path = self.section_all_path();
        let container = self
            .fetch_container(&path, &[("type", "8"), ("sort", "titleSort:asc")])
            .await?;
        Ok(container
            .metadata
            .into_iter()
            .map(PlexMetadata::into_artist)
            .collect())
    }

    pub async fn artist(&self, artist_id: &str) -> Result<(Artist, Vec<Album>)> {
        let meta_path = format!("/library/metadata/{artist_id}");
        let children_path = format!("/library/metadata/{artist_id}/children");
        let (meta_c, children_c) = futures::future::try_join(
            self.fetch_container(&meta_path, &[]),
            self.fetch_container(&children_path, &[]),
        )
        .await?;
        let artist = meta_c
            .metadata
            .into_iter()
            .next()
            .map(PlexMetadata::into_artist)
            .ok_or_else(|| anyhow!("Plex artist {artist_id} not found"))?;
        let albums = children_c
            .metadata
            .into_iter()
            .map(PlexMetadata::into_album)
            .collect();
        Ok((artist, albums))
    }

    pub async fn artist_info(&self, artist_id: &str) -> Result<ArtistInfo> {
        let path = format!("/library/metadata/{artist_id}");
        let container = self.fetch_container(&path, &[]).await?;
        let biography = container
            .metadata
            .into_iter()
            .next()
            .and_then(|m| non_empty(m.summary));
        Ok(ArtistInfo {
            biography,
            similar_artist: Vec::new(),
        })
    }

    pub async fn top_songs(&self, artist_name: &str, count: usize) -> Result<Vec<Song>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let path = self.section_all_path();
        let count_str = count.to_string();
        let container = self
            .fetch_container(
                &path,
                &[
                    ("type", "10"),
                    ("artist.title", artist_name),
                    ("sort", "ratingCount:desc"),
                    ("X-Plex-Container-Start", "0"),
                    ("X-Plex-Container-Size", count_str.as_str()),
                ],
            )
            .await?;
        Ok(container
            .metadata
            .into_iter()
            .map(PlexMetadata::into_song)
            .collect())
    }

    pub async fn album(&self, album_id: &str) -> Result<(Album, Vec<Song>)> {
        let meta_path = format!("/library/metadata/{album_id}");
        let children_path = format!("/library/metadata/{album_id}/children");
        let (meta_c, children_c) = futures::future::try_join(
            self.fetch_container(&meta_path, &[]),
            self.fetch_container(&children_path, &[]),
        )
        .await?;
        let album = meta_c
            .metadata
            .into_iter()
            .next()
            .map(PlexMetadata::into_album)
            .ok_or_else(|| anyhow!("Plex album {album_id} not found"))?;
        let mut songs: Vec<Song> = children_c
            .metadata
            .into_iter()
            .map(PlexMetadata::into_song)
            .collect();
        songs.sort_by_key(|s| (s.disc_number.unwrap_or(1), s.track.unwrap_or(0)));
        Ok((album, songs))
    }

    pub async fn album_list(
        &self,
        list: AlbumList,
        size: usize,
        offset: usize,
    ) -> Result<Vec<Album>> {
        if size == 0 {
            return Ok(Vec::new());
        }
        let path = self.section_all_path();
        let offset_str = offset.to_string();
        let size_str = size.to_string();
        let (sort_key, sort_val) = album_list_query_param(list);
        let container = self
            .fetch_container(
                &path,
                &[
                    ("type", "9"),
                    (sort_key, sort_val),
                    ("X-Plex-Container-Start", offset_str.as_str()),
                    ("X-Plex-Container-Size", size_str.as_str()),
                ],
            )
            .await?;
        Ok(container
            .metadata
            .into_iter()
            .map(PlexMetadata::into_album)
            .collect())
    }

    pub async fn playlists(&self) -> Result<Vec<Playlist>> {
        let container = self
            .fetch_container("/playlists", &[("playlistType", "audio")])
            .await?;
        Ok(container
            .metadata
            .into_iter()
            .map(PlexMetadata::into_playlist)
            .collect())
    }

    pub async fn playlist_songs(&self, playlist_id: &str) -> Result<Vec<Song>> {
        let path = format!("/playlists/{playlist_id}/items");
        let container = self.fetch_container(&path, &[]).await?;
        Ok(container
            .metadata
            .into_iter()
            .map(PlexMetadata::into_song)
            .collect())
    }

    pub async fn starred(&self) -> Result<Found> {
        let path = self.section_all_path();
        // Plex encodes `userRating>=8` as query key `userRating>` with value `8`.
        let (artists_c, albums_c, songs_c) = futures::future::try_join3(
            self.fetch_container(&path, &[("type", "8"), ("userRating>", "8")]),
            self.fetch_container(&path, &[("type", "9"), ("userRating>", "8")]),
            self.fetch_container(&path, &[("type", "10"), ("userRating>", "8")]),
        )
        .await?;
        Ok(Found {
            artists: artists_c
                .metadata
                .into_iter()
                .map(PlexMetadata::into_artist)
                .collect(),
            albums: albums_c
                .metadata
                .into_iter()
                .map(PlexMetadata::into_album)
                .collect(),
            songs: songs_c
                .metadata
                .into_iter()
                .map(PlexMetadata::into_song)
                .collect(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn search_page(
        &self,
        query: &str,
        artist_offset: usize,
        artist_count: usize,
        album_offset: usize,
        album_count: usize,
        song_offset: usize,
        song_count: usize,
    ) -> Result<Found> {
        if query.trim().is_empty() {
            return Ok(Found::default());
        }
        let path = self.section_all_path();

        let artists_fut = async {
            if artist_count == 0 {
                return Ok(Vec::new());
            }
            let start = artist_offset.to_string();
            let size = artist_count.to_string();
            let c = self
                .fetch_container(
                    &path,
                    &[
                        ("type", "8"),
                        ("title", query),
                        ("X-Plex-Container-Start", start.as_str()),
                        ("X-Plex-Container-Size", size.as_str()),
                    ],
                )
                .await?;
            Ok::<_, anyhow::Error>(
                c.metadata
                    .into_iter()
                    .map(PlexMetadata::into_artist)
                    .collect(),
            )
        };

        let albums_fut = async {
            if album_count == 0 {
                return Ok(Vec::new());
            }
            let start = album_offset.to_string();
            let size = album_count.to_string();
            let c = self
                .fetch_container(
                    &path,
                    &[
                        ("type", "9"),
                        ("title", query),
                        ("X-Plex-Container-Start", start.as_str()),
                        ("X-Plex-Container-Size", size.as_str()),
                    ],
                )
                .await?;
            Ok::<_, anyhow::Error>(
                c.metadata
                    .into_iter()
                    .map(PlexMetadata::into_album)
                    .collect(),
            )
        };

        let songs_fut = async {
            if song_count == 0 {
                return Ok(Vec::new());
            }
            let start = song_offset.to_string();
            let size = song_count.to_string();
            let c = self
                .fetch_container(
                    &path,
                    &[
                        ("type", "10"),
                        ("title", query),
                        ("X-Plex-Container-Start", start.as_str()),
                        ("X-Plex-Container-Size", size.as_str()),
                    ],
                )
                .await?;
            Ok::<_, anyhow::Error>(
                c.metadata
                    .into_iter()
                    .map(PlexMetadata::into_song)
                    .collect(),
            )
        };

        let (artists, albums, songs) =
            futures::future::try_join3(artists_fut, albums_fut, songs_fut).await?;
        Ok(Found {
            artists,
            albums,
            songs,
        })
    }

    pub async fn similar_songs(&self, id: &str, count: usize) -> Result<Vec<Song>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let similar_path = format!("/library/metadata/{id}/similar");
        let size_str = count.to_string();
        if let Ok(container) = self
            .fetch_container(&similar_path, &[("X-Plex-Container-Size", size_str.as_str())])
            .await
        {
            let mut tracks: Vec<Song> = container
                .metadata
                .into_iter()
                .filter(|m| m.item_type.as_deref().is_none_or(|t| t == "track"))
                .map(PlexMetadata::into_song)
                .collect();
            if !tracks.is_empty() {
                tracks.truncate(count);
                return Ok(tracks);
            }
        }

        // Fall back to tracks from the same artist, or random tracks from the music section.
        let path = self.section_all_path();
        let fetch_size = count.saturating_add(1).to_string();
        let meta_path = format!("/library/metadata/{id}");
        if let Ok(meta_c) = self.fetch_container(&meta_path, &[]).await
            && let Some(item) = meta_c.metadata.into_iter().next()
        {
            let artist_title = match item.item_type.as_deref() {
                Some("artist") => non_empty(Some(item.title)),
                Some("album") => non_empty(item.parent_title),
                _ => non_empty(item.grandparent_title).or_else(|| non_empty(item.original_title)),
            };

            if let Some(artist_title) = artist_title
                && let Ok(c) = self
                    .fetch_container(
                        &path,
                        &[
                            ("type", "10"),
                            ("artist.title", artist_title.as_str()),
                            ("sort", "random"),
                            ("X-Plex-Container-Start", "0"),
                            ("X-Plex-Container-Size", fetch_size.as_str()),
                        ],
                    )
                    .await
            {
                let mut tracks: Vec<Song> = c
                    .metadata
                    .into_iter()
                    .map(PlexMetadata::into_song)
                    .filter(|s| s.id != id)
                    .collect();
                if !tracks.is_empty() {
                    tracks.truncate(count);
                    return Ok(tracks);
                }
            }
        }

        let container = self
            .fetch_container(
                &path,
                &[
                    ("type", "10"),
                    ("sort", "random"),
                    ("X-Plex-Container-Start", "0"),
                    ("X-Plex-Container-Size", fetch_size.as_str()),
                ],
            )
            .await?;
        let mut tracks: Vec<Song> = container
            .metadata
            .into_iter()
            .map(PlexMetadata::into_song)
            .filter(|s| s.id != id)
            .collect();
        tracks.truncate(count);
        Ok(tracks)
    }

    pub async fn set_starred(&self, _kind: StarKind, id: &str, on: bool) -> Result<()> {
        let rating = if on { "10" } else { "-1" };
        self.put_api(
            "/:/rate",
            &[
                ("key", id),
                ("identifier", PLEX_IDENTIFIER),
                ("rating", rating),
            ],
        )
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .context("Plex /:/rate request failed")?
        .error_for_status()
        .context("Plex /:/rate returned an error")?;
        Ok(())
    }

    pub async fn scrobble(&self, song_id: &str, submission: bool) -> Result<()> {
        if !submission {
            return Ok(());
        }
        self.get_api(
            "/:/scrobble",
            &[("key", song_id), ("identifier", PLEX_IDENTIFIER)],
        )
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .context("Plex /:/scrobble request failed")?
        .error_for_status()
        .context("Plex /:/scrobble returned an error")?;
        Ok(())
    }

    pub async fn cover_art(&self, id: &str, size: u32) -> Result<Bytes> {
        let size_str = size.to_string();
        let transcode = self
            .apply_plex_headers(self.0.http.get(self.resolve_path("/photo/:/transcode")))
            .query(&[
                ("width", size_str.as_str()),
                ("height", size_str.as_str()),
                ("minSize", "1"),
                ("upscale", "1"),
                ("url", id),
            ])
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await;

        if let Ok(resp) = transcode
            && resp.status().is_success()
        {
            let bytes = resp
                .bytes()
                .await
                .context("failed reading transcoded Plex cover art")?;
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }

        let resp = self
            .apply_plex_headers(self.0.http.get(self.resolve_path(id)))
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("Plex cover art request failed for {id}"))?
            .error_for_status()
            .with_context(|| format!("Plex cover art returned an error for {id}"))?;
        let bytes = resp.bytes().await.context("failed reading Plex cover art")?;
        if bytes.is_empty() {
            bail!("Plex returned empty cover art for {id}");
        }
        Ok(bytes)
    }

    fn get_cached_part(&self, song_id: &str) -> Option<(String, Option<String>)> {
        let mut cache = self.0.part_cache.lock().unwrap_or_else(|e| e.into_inner());
        let pos = cache.iter().position(|(id, _)| id == song_id)?;
        let (key, val) = cache.remove(pos)?;
        let cloned = val.clone();
        cache.push_back((key, val));
        Some(cloned)
    }

    fn put_cached_part(&self, song_id: &str, part_key: String, suffix: Option<String>) {
        let mut cache = self.0.part_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|(id, _)| id == song_id) {
            cache.remove(pos);
        }
        while cache.len() >= PART_CACHE_CAP {
            cache.pop_front();
        }
        cache.push_back((song_id.to_owned(), (part_key, suffix)));
    }

    fn evict_cached_part(&self, song_id: &str) {
        let mut cache = self.0.part_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|(id, _)| id == song_id) {
            cache.remove(pos);
        }
    }

    async fn fetch_part_info(&self, song_id: &str) -> Result<(String, Option<String>)> {
        let meta_path = format!("/library/metadata/{song_id}");
        let container = self.fetch_container(&meta_path, &[]).await?;
        let meta = container
            .metadata
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("Plex track {song_id} not found"))?;
        let part_key = meta
            .part_key()
            .ok_or_else(|| anyhow!("Plex track {song_id} has no playable media part"))?
            .to_owned();
        let media_suffix = meta.media_suffix();
        self.put_cached_part(song_id, part_key.clone(), media_suffix.clone());
        Ok((part_key, media_suffix))
    }

    pub async fn warm_song(&self, song: &Song) -> Result<()> {
        if self.get_cached_part(&song.id).is_some() {
            return Ok(());
        }
        let _ = self.fetch_part_info(&song.id).await?;
        Ok(())
    }

    pub async fn open_song(&self, song: &Song) -> Result<AudioSource> {
        let (part_key, mut media_suffix, from_cache) =
            if let Some((key, suffix)) = self.get_cached_part(&song.id) {
                (key, suffix, true)
            } else {
                let (key, suffix) = self.fetch_part_info(&song.id).await?;
                (key, suffix, false)
            };

        let mut response = self
            .apply_plex_headers(self.0.http.get(self.resolve_path(&part_key)))
            .send()
            .await
            .with_context(|| format!("failed opening Plex stream for track {}", song.id))?;

        if from_cache && matches!(response.status(), StatusCode::NOT_FOUND | StatusCode::GONE) {
            self.evict_cached_part(&song.id);
            let (fresh_key, fresh_suffix) = self.fetch_part_info(&song.id).await?;
            media_suffix = fresh_suffix;
            response = self
                .apply_plex_headers(self.0.http.get(self.resolve_path(&fresh_key)))
                .send()
                .await
                .with_context(|| format!("failed opening Plex stream for track {}", song.id))?;
        }

        let response = response
            .error_for_status()
            .with_context(|| format!("Plex returned an error streaming track {}", song.id))?;

        let suffix = song.suffix.clone().or(media_suffix);
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .or_else(|| song.content_type.clone());

        Ok(AudioSource::Http {
            response,
            suffix,
            mime,
            live: false,
        })
    }
}

impl MusicBackend for PlexClient {
    fn id(&self) -> &'static str {
        "plex"
    }

    fn display_name(&self) -> &'static str {
        "Plex"
    }

    fn cache_key(&self) -> String {
        self.0.cache_key.clone()
    }

    fn capabilities(&self) -> BackendCapabilities {
        capabilities()
    }

    fn open_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
        Box::pin(PlexClient::open_song(self, song))
    }

    fn warm_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<()>> {
        Box::pin(PlexClient::warm_song(self, song))
    }

    fn cover_art<'a>(&'a self, id: &'a str, size: u32) -> BoxFuture<'a, Result<Bytes>> {
        Box::pin(PlexClient::cover_art(self, id, size))
    }

    fn artists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Artist>>> {
        Box::pin(PlexClient::artists(self))
    }

    fn artist<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<(Artist, Vec<Album>)>> {
        Box::pin(PlexClient::artist(self, artist_id))
    }

    fn artist_info<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<ArtistInfo>> {
        Box::pin(PlexClient::artist_info(self, artist_id))
    }

    fn top_songs<'a>(
        &'a self,
        artist_name: &'a str,
        count: usize,
    ) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(PlexClient::top_songs(self, artist_name, count))
    }

    fn album<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<(Album, Vec<Song>)>> {
        Box::pin(PlexClient::album(self, album_id))
    }

    fn album_list<'a>(
        &'a self,
        list: AlbumList,
        size: usize,
        offset: usize,
    ) -> BoxFuture<'a, Result<Vec<Album>>> {
        Box::pin(PlexClient::album_list(self, list, size, offset))
    }

    fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
        Box::pin(PlexClient::playlists(self))
    }

    fn playlist_songs<'a>(&'a self, playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(PlexClient::playlist_songs(self, playlist_id))
    }

    fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
        Box::pin(PlexClient::starred(self))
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
        Box::pin(PlexClient::search_page(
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

    fn similar_songs<'a>(&'a self, id: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(PlexClient::similar_songs(self, id, count))
    }

    fn set_starred<'a>(
        &'a self,
        kind: StarKind,
        id: &'a str,
        on: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(PlexClient::set_starred(self, kind, id, on))
    }

    fn scrobble<'a>(&'a self, song_id: &'a str, submission: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(PlexClient::scrobble(self, song_id, submission))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn descriptor_and_capabilities_match_spec() {
        let caps = capabilities();
        assert!(caps.browse_home);
        assert!(caps.browse_artists);
        assert!(caps.browse_albums);
        assert!(caps.playlists);
        assert!(caps.starred);
        assert!(!caps.radio);
        assert!(caps.search);
        assert!(caps.similar_mix);
        assert!(caps.scrobble);
        assert!(caps.warm_prefetch);

        let desc = descriptor();
        assert_eq!(desc.id, "plex");
        assert_eq!(desc.name, "Plex");
        assert_eq!(desc.auth, AuthKind::Token);
        assert_eq!(desc.capabilities, caps);
    }

    #[test]
    fn normalize_server_handles_schemes_and_slashes() {
        assert_eq!(
            normalize_server("  plex.example.com:32400/  "),
            "https://plex.example.com:32400"
        );
        assert_eq!(
            normalize_server("http://127.0.0.1:32400///"),
            "http://127.0.0.1:32400"
        );
        assert_eq!(
            normalize_server("https://music.internal/plex/"),
            "https://music.internal/plex"
        );
    }

    #[test]
    fn deserializes_plex_models_duration_stars_and_codecs() {
        let artist_json = r#"{
            "MediaContainer": {
                "Metadata": [
                    {
                        "ratingKey": "10",
                        "type": "artist",
                        "title": "Daft Punk",
                        "childCount": 4,
                        "leafCount": 48,
                        "thumb": "/library/metadata/10/thumb/1001",
                        "userRating": 10.0
                    },
                    {
                        "ratingKey": 11,
                        "type": "artist",
                        "title": "Air",
                        "leafCount": 3,
                        "userRating": 6.0
                    }
                ]
            }
        }"#;
        let artists: Vec<Artist> = serde_json::from_str::<PlexEnvelope>(artist_json)
            .unwrap()
            .media_container
            .metadata
            .into_iter()
            .map(PlexMetadata::into_artist)
            .collect();
        assert_eq!(artists.len(), 2);
        assert_eq!(artists[0].id, "10");
        assert_eq!(artists[0].name, "Daft Punk");
        assert_eq!(artists[0].album_count, 4);
        assert!(artists[0].starred);
        assert_eq!(
            artists[0].cover_art.as_deref(),
            Some("/library/metadata/10/thumb/1001")
        );
        assert_eq!(artists[1].id, "11");
        assert_eq!(artists[1].album_count, 3);
        assert!(!artists[1].starred);
        assert_eq!(artists[1].cover_art, None);

        let album_json = r#"{
            "MediaContainer": {
                "Metadata": [
                    {
                        "ratingKey": "20",
                        "type": "album",
                        "title": "Discovery",
                        "parentTitle": "Daft Punk",
                        "parentRatingKey": "10",
                        "year": 2001,
                        "leafCount": 14,
                        "duration": 3654000,
                        "thumb": "/library/metadata/20/thumb/2001",
                        "userRating": 8.0
                    }
                ]
            }
        }"#;
        let album = serde_json::from_str::<PlexEnvelope>(album_json)
            .unwrap()
            .media_container
            .metadata
            .into_iter()
            .next()
            .unwrap()
            .into_album();
        assert_eq!(album.id, "20");
        assert_eq!(album.name, "Discovery");
        assert_eq!(album.artist, "Daft Punk");
        assert_eq!(album.artist_id.as_deref(), Some("10"));
        assert_eq!(album.year, Some(2001));
        assert_eq!(album.song_count, 14);
        assert_eq!(album.duration, 3654);
        assert!(album.starred);
        assert_eq!(
            album.cover_art.as_deref(),
            Some("/library/metadata/20/thumb/2001")
        );

        let song_json = r#"{
            "MediaContainer": {
                "Metadata": [
                    {
                        "ratingKey": "30",
                        "type": "track",
                        "title": "One More Time",
                        "grandparentTitle": "Daft Punk",
                        "grandparentRatingKey": "10",
                        "parentTitle": "Discovery",
                        "parentRatingKey": "20",
                        "index": 1,
                        "parentIndex": 1,
                        "duration": 320500,
                        "parentThumb": "/library/metadata/20/thumb/2001",
                        "userRating": 9.0,
                        "Media": [
                            {
                                "container": "flac",
                                "audioCodec": "flac",
                                "bitrate": 1411,
                                "Part": [
                                    {
                                        "key": "/library/parts/300/1700000000/file.flac",
                                        "Stream": [
                                            { "streamType": 1 },
                                            {
                                                "streamType": 2,
                                                "samplingRate": 96000,
                                                "bitDepth": 24,
                                                "codec": "flac"
                                            }
                                        ]
                                    }
                                ]
                            }
                        ]
                    },
                    {
                        "ratingKey": "31",
                        "type": "track",
                        "title": "Compilation Cut",
                        "grandparentTitle": "Various Artists",
                        "originalTitle": "Justice",
                        "parentTitle": "Sampler",
                        "duration": 180000,
                        "thumb": "/library/metadata/31/thumb/3101",
                        "Media": [
                            {
                                "audioCodec": "mp3",
                                "bitrate": 320,
                                "Part": [
                                    {
                                        "key": "/library/parts/301/file.mp3",
                                        "Stream": [
                                            {
                                                "streamType": 2,
                                                "samplingRate": "44100",
                                                "bitDepth": "16"
                                            }
                                        ]
                                    }
                                ]
                            }
                        ]
                    }
                ]
            }
        }"#;
        let songs: Vec<Song> = serde_json::from_str::<PlexEnvelope>(song_json)
            .unwrap()
            .media_container
            .metadata
            .into_iter()
            .map(PlexMetadata::into_song)
            .collect();
        assert_eq!(songs.len(), 2);
        let s0 = &songs[0];
        assert_eq!(s0.id, "30");
        assert_eq!(s0.title, "One More Time");
        assert_eq!(s0.artist, "Daft Punk");
        assert_eq!(s0.album, "Discovery");
        assert_eq!(s0.track, Some(1));
        assert_eq!(s0.disc_number, Some(1));
        assert_eq!(s0.duration, 320);
        assert_eq!(s0.album_id.as_deref(), Some("20"));
        assert_eq!(s0.artist_id.as_deref(), Some("10"));
        assert_eq!(
            s0.cover_art.as_deref(),
            Some("/library/metadata/20/thumb/2001")
        );
        assert!(s0.starred);
        assert_eq!(s0.suffix.as_deref(), Some("flac"));
        assert_eq!(s0.bit_rate, Some(1411));
        assert_eq!(s0.sampling_rate, Some(96_000));
        assert_eq!(s0.bit_depth, Some(24));

        let s1 = &songs[1];
        assert_eq!(s1.artist, "Justice");
        assert_eq!(s1.suffix.as_deref(), Some("mp3"));
        assert_eq!(s1.bit_rate, Some(320));
        assert_eq!(s1.sampling_rate, Some(44_100));
        assert_eq!(s1.bit_depth, Some(16));
        assert!(!s1.starred);

        let playlist_json = r#"{
            "MediaContainer": {
                "Metadata": [
                    {
                        "ratingKey": "500",
                        "title": "Late Night",
                        "playlistType": "audio",
                        "leafCount": 27
                    }
                ]
            }
        }"#;
        let playlist = serde_json::from_str::<PlexEnvelope>(playlist_json)
            .unwrap()
            .media_container
            .metadata
            .into_iter()
            .next()
            .unwrap()
            .into_playlist();
        assert_eq!(playlist.id, "500");
        assert_eq!(playlist.name, "Late Night");
        assert_eq!(playlist.song_count, 27);
    }

    #[test]
    fn maps_every_album_list_variant_to_plex_sort() {
        let mapped: Vec<_> = AlbumList::ALL
            .into_iter()
            .map(|l| (l, album_list_query_param(l)))
            .collect();
        assert_eq!(
            mapped,
            vec![
                (AlbumList::Newest, ("sort", "addedAt:desc")),
                (AlbumList::Recent, ("sort", "lastViewedAt:desc")),
                (AlbumList::Frequent, ("sort", "viewCount:desc")),
                (AlbumList::Random, ("sort", "random")),
                (AlbumList::Alphabetical, ("sort", "titleSort:asc")),
            ]
        );
    }

    #[derive(Debug, Clone)]
    struct RecordedReq {
        method: String,
        target: String,
        headers: HashMap<String, String>,
    }

    struct MockResponse {
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
    }

    impl MockResponse {
        fn json(body: &str) -> Self {
            Self {
                status: 200,
                content_type: "application/json",
                body: body.as_bytes().to_vec(),
            }
        }

        fn status(status: u16) -> Self {
            Self {
                status,
                content_type: "text/plain",
                body: Vec::new(),
            }
        }
    }

    async fn spawn_mock_plex<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedReq>>>)
    where
        F: Fn(&RecordedReq) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_bg = Arc::clone(&recorded);
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded_bg);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(2048);
                    let mut chunk = [0u8; 1024];
                    loop {
                        let Ok(n) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&buf);
                    let mut lines = text.split("\r\n");
                    let Some(request_line) = lines.next() else {
                        return;
                    };
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_owned();
                    let target = parts.next().unwrap_or_default().to_owned();
                    let mut headers = HashMap::new();
                    for line in lines {
                        if line.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                        }
                    }
                    let req = RecordedReq {
                        method,
                        target,
                        headers,
                    };
                    recorded.lock().unwrap().push(req.clone());
                    let resp = handler(&req);
                    let reason = match resp.status {
                        200 => "OK",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let head = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp.status,
                        reason,
                        resp.content_type,
                        resp.body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&resp.body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        (format!("http://{addr}"), recorded)
    }

    #[tokio::test]
    async fn end_to_end_connect_and_music_backend_against_mock_plex() {
        let (server, recorded) = spawn_mock_plex(|req| {
            if req.headers.get("x-plex-token").map(String::as_str) != Some("secret-token") {
                return MockResponse::status(401);
            }

            let (path, query) = req
                .target
                .split_once('?')
                .unwrap_or((req.target.as_str(), ""));

            match (req.method.as_str(), path) {
                ("GET", "/library/sections") => MockResponse::json(
                    r#"{
                        "MediaContainer": {
                            "machineIdentifier": "machine-abc-123",
                            "Directory": [
                                { "key": "1", "type": "movie", "title": "Movies" },
                                { "key": "7", "type": "artist", "title": "Music" }
                            ]
                        }
                    }"#,
                ),
                ("GET", "/library/sections/7/all") => {
                    if query.contains("type=8") {
                        MockResponse::json(
                            r#"{
                                "MediaContainer": {
                                    "Metadata": [
                                        {
                                            "ratingKey": "100",
                                            "type": "artist",
                                            "title": "Daft Punk",
                                            "childCount": 2,
                                            "thumb": "/library/metadata/100/thumb/1",
                                            "userRating": 10.0
                                        }
                                    ]
                                }
                            }"#,
                        )
                    } else if query.contains("type=9") {
                        MockResponse::json(
                            r#"{
                                "MediaContainer": {
                                    "Metadata": [
                                        {
                                            "ratingKey": "200",
                                            "type": "album",
                                            "title": "Discovery",
                                            "parentTitle": "Daft Punk",
                                            "parentRatingKey": "100",
                                            "year": 2001,
                                            "leafCount": 2,
                                            "duration": 420000,
                                            "thumb": "/library/metadata/200/thumb/2",
                                            "userRating": 10.0
                                        }
                                    ]
                                }
                            }"#,
                        )
                    } else {
                        MockResponse::json(
                            r#"{
                                "MediaContainer": {
                                    "Metadata": [
                                        {
                                            "ratingKey": "301",
                                            "type": "track",
                                            "title": "Aerodynamic",
                                            "grandparentTitle": "Daft Punk",
                                            "grandparentRatingKey": "100",
                                            "parentTitle": "Discovery",
                                            "parentRatingKey": "200",
                                            "index": 2,
                                            "parentIndex": 1,
                                            "duration": 212000,
                                            "userRating": 10.0,
                                            "Media": [{
                                                "container": "flac",
                                                "audioCodec": "flac",
                                                "bitrate": 1100,
                                                "Part": [{ "key": "/library/parts/301/file.flac" }]
                                            }]
                                        }
                                    ]
                                }
                            }"#,
                        )
                    }
                }
                ("GET", "/library/metadata/100") => MockResponse::json(
                    r#"{
                        "MediaContainer": {
                            "Metadata": [{
                                "ratingKey": "100",
                                "type": "artist",
                                "title": "Daft Punk",
                                "summary": "French electronic duo formed in Paris.",
                                "childCount": 2
                            }]
                        }
                    }"#,
                ),
                ("GET", "/library/metadata/100/children") | ("GET", "/library/metadata/200") => {
                    MockResponse::json(
                        r#"{
                        "MediaContainer": {
                            "Metadata": [{
                                "ratingKey": "200",
                                "type": "album",
                                "title": "Discovery",
                                "parentTitle": "Daft Punk",
                                "parentRatingKey": "100",
                                "year": 2001,
                                "leafCount": 2,
                                "duration": 420000
                            }]
                        }
                    }"#,
                    )
                }
                ("GET", "/library/metadata/200/children") => MockResponse::json(
                    r#"{
                        "MediaContainer": {
                            "Metadata": [
                                {
                                    "ratingKey": "301",
                                    "type": "track",
                                    "title": "Aerodynamic",
                                    "grandparentTitle": "Daft Punk",
                                    "parentTitle": "Discovery",
                                    "index": 2,
                                    "parentIndex": 1,
                                    "duration": 212000
                                },
                                {
                                    "ratingKey": "300",
                                    "type": "track",
                                    "title": "One More Time",
                                    "grandparentTitle": "Daft Punk",
                                    "parentTitle": "Discovery",
                                    "index": 1,
                                    "parentIndex": 1,
                                    "duration": 320000
                                }
                            ]
                        }
                    }"#,
                ),
                ("GET", "/library/metadata/300") => MockResponse::json(
                    r#"{
                        "MediaContainer": {
                            "Metadata": [{
                                "ratingKey": "300",
                                "type": "track",
                                "title": "One More Time",
                                "grandparentTitle": "Daft Punk",
                                "parentTitle": "Discovery",
                                "duration": 320000,
                                "Media": [{
                                    "container": "flac",
                                    "audioCodec": "flac",
                                    "bitrate": 1411,
                                    "Part": [{
                                        "key": "/library/parts/300/file.flac"
                                    }]
                                }]
                            }]
                        }
                    }"#,
                ),
                ("GET", "/library/metadata/300/similar") => {
                    // Empty similar triggers fallback to tracks from same artist/section.
                    MockResponse::json(r#"{"MediaContainer":{"Metadata":[]}}"#)
                }
                ("GET", "/library/parts/300/file.flac") => MockResponse {
                    status: 200,
                    content_type: "audio/flac",
                    body: b"fLaC-mock-audio-stream".to_vec(),
                },
                ("GET", "/playlists") => MockResponse::json(
                    r#"{
                        "MediaContainer": {
                            "Metadata": [{
                                "ratingKey": "500",
                                "title": "Favorites",
                                "leafCount": 1
                            }]
                        }
                    }"#,
                ),
                ("GET", "/playlists/500/items") => MockResponse::json(
                    r#"{
                        "MediaContainer": {
                            "Metadata": [{
                                "ratingKey": "300",
                                "type": "track",
                                "title": "One More Time",
                                "grandparentTitle": "Daft Punk",
                                "parentTitle": "Discovery",
                                "duration": 320000
                            }]
                        }
                    }"#,
                ),
                ("PUT", "/:/rate") | ("GET", "/:/scrobble") => MockResponse::status(200),
                ("GET", "/photo/:/transcode") => {
                    if query.contains("fallback") {
                        MockResponse::status(404)
                    } else {
                        MockResponse {
                            status: 200,
                            content_type: "image/jpeg",
                            body: b"\xff\xd8\xfftranscoded".to_vec(),
                        }
                    }
                }
                ("GET", "/library/metadata/200/thumb/fallback") => MockResponse {
                    status: 200,
                    content_type: "image/png",
                    body: b"\x89PNG\r\n\x1a\nraw-thumb".to_vec(),
                },
                _ => MockResponse::status(404),
            }
        })
        .await;

        // Invalid token produces a clear authentication error.
        let bad = PlexClient::connect(&server, "wrong-token", None).await;
        assert!(bad.is_err());
        assert!(
            bad.err()
                .unwrap()
                .to_string()
                .contains("authentication failed")
        );

        // Missing section override produces a clear error.
        let bad_sec = PlexClient::connect(&server, "secret-token", Some("999")).await;
        assert!(bad_sec.is_err());

        // Valid connection extracts machineIdentifier and music section "7".
        let client = PlexClient::connect(&server, "secret-token", None)
            .await
            .unwrap();
        assert_eq!(client.section_id(), "7");
        assert_eq!(client.machine_id(), "machine-abc-123");
        let expected_key = format!(
            "plex-{:x}",
            md5::compute(format!("{server}|machine-abc-123").as_bytes())
        );
        assert_eq!(MusicBackend::cache_key(&client), expected_key);
        assert_eq!(client.id(), "plex");
        assert_eq!(client.display_name(), "Plex");

        // Drive methods through the `MusicBackend` trait object.
        let backend: Arc<dyn MusicBackend> = Arc::new(client);

        let artists = backend.artists().await.unwrap();
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "Daft Punk");

        let (artist, albums) = backend.artist("100").await.unwrap();
        assert_eq!(artist.name, "Daft Punk");
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].name, "Discovery");

        let info = backend.artist_info("100").await.unwrap();
        assert_eq!(info.about(), Some("French electronic duo formed in Paris."));

        let (album, songs) = backend.album("200").await.unwrap();
        assert_eq!(album.name, "Discovery");
        // Sorted by disc/track despite mock returning track 2 before track 1.
        assert_eq!(songs.len(), 2);
        assert_eq!(songs[0].id, "300");
        assert_eq!(songs[1].id, "301");

        let top = backend.top_songs("Daft Punk", 5).await.unwrap();
        assert_eq!(top.len(), 1);

        let newest = backend.album_list(AlbumList::Newest, 10, 0).await.unwrap();
        assert_eq!(newest.len(), 1);

        let playlists = backend.playlists().await.unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].name, "Favorites");
        let pl_songs = backend.playlist_songs("500").await.unwrap();
        assert_eq!(pl_songs.len(), 1);

        let starred = backend.starred().await.unwrap();
        assert_eq!(starred.artists.len(), 1);
        assert_eq!(starred.albums.len(), 1);
        assert_eq!(starred.songs.len(), 1);

        // Search skips categories with count == 0.
        let before_search = recorded.lock().unwrap().len();
        let found = backend.search_page("Daft", 0, 5, 0, 0, 0, 5).await.unwrap();
        let after_search = recorded.lock().unwrap().len();
        assert_eq!(after_search - before_search, 2);
        assert_eq!(found.artists.len(), 1);
        assert!(found.albums.is_empty());
        assert_eq!(found.songs.len(), 1);

        // Similar songs falls back to same-artist tracks when `/similar` is empty.
        let similar = backend.similar_songs("300", 5).await.unwrap();
        assert_eq!(similar.len(), 1);
        assert_eq!(similar[0].id, "301");

        // Star / unstar + scrobble.
        backend.set_starred(StarKind::Song, "300", true).await.unwrap();
        backend.set_starred(StarKind::Song, "300", false).await.unwrap();
        let before_scrobble = recorded.lock().unwrap().len();
        backend.scrobble("300", false).await.unwrap();
        assert_eq!(recorded.lock().unwrap().len(), before_scrobble);
        backend.scrobble("300", true).await.unwrap();
        assert_eq!(recorded.lock().unwrap().len(), before_scrobble + 1);

        // Cover art: transcode path and direct fallback.
        let art = backend
            .cover_art("/library/metadata/200/thumb/2", 300)
            .await
            .unwrap();
        assert_eq!(art.as_ref(), b"\xff\xd8\xfftranscoded");
        let fallback_art = backend
            .cover_art("/library/metadata/200/thumb/fallback", 300)
            .await
            .unwrap();
        assert_eq!(fallback_art.as_ref(), b"\x89PNG\r\n\x1a\nraw-thumb");

        // Open song fetches metadata part key and streams audio bytes.
        let restored_song = Song {
            id: "300".into(),
            title: "One More Time".into(),
            artist: "Daft Punk".into(),
            album: "Discovery".into(),
            track: Some(1),
            disc_number: Some(1),
            duration: 320,
            suffix: Some("flac".into()),
            content_type: None,
            bit_rate: None,
            sampling_rate: None,
            bit_depth: None,
            album_id: Some("200".into()),
            artist_id: Some("100".into()),
            starred: false,
            cover_art: None,
            source: None,
        };
        let AudioSource::Http {
            response,
            suffix,
            mime,
            live,
        } = backend.open_song(&restored_song).await.unwrap()
        else {
            panic!("expected AudioSource::Http from Plex open_song");
        };
        assert!(!live);
        assert_eq!(suffix.as_deref(), Some("flac"));
        assert_eq!(mime.as_deref(), Some("audio/flac"));
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            b"fLaC-mock-audio-stream"
        );

        // Verify Plex headers and rate/scrobble/starred wire queries.
        let reqs = recorded.lock().unwrap();
        let sections_req = reqs
            .iter()
            .find(|r| r.target == "/library/sections" && r.headers.get("x-plex-token").map(String::as_str) == Some("secret-token"))
            .unwrap();
        assert_eq!(
            sections_req.headers.get("accept").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            sections_req
                .headers
                .get("x-plex-client-identifier")
                .map(String::as_str),
            Some("velplay")
        );
        assert_eq!(
            sections_req
                .headers
                .get("x-plex-product")
                .map(String::as_str),
            Some("velplay")
        );
        assert_eq!(
            sections_req
                .headers
                .get("x-plex-version")
                .map(String::as_str),
            Some(PRODUCT_VERSION)
        );

        assert!(reqs.iter().any(|r| {
            r.method == "PUT"
                && r.target.starts_with("/:/rate?")
                && r.target.contains("key=300")
                && r.target.contains("identifier=com.plexapp.plugins.library")
                && r.target.contains("rating=10")
        }));
        assert!(reqs.iter().any(|r| {
            r.method == "PUT"
                && r.target.starts_with("/:/rate?")
                && r.target.contains("rating=-1")
        }));
        assert!(reqs.iter().any(|r| {
            r.method == "GET"
                && r.target.starts_with("/:/scrobble?")
                && r.target.contains("key=300")
                && r.target.contains("identifier=com.plexapp.plugins.library")
        }));
        assert!(reqs.iter().any(|r| {
            r.target.starts_with("/library/sections/7/all?")
                && r.target.contains("userRating%3E=8")
        }));
    }

    #[tokio::test]
    async fn connect_errors_when_no_music_section_exists() {
        let (server, _) = spawn_mock_plex(|_| {
            MockResponse::json(
                r#"{
                    "MediaContainer": {
                        "machineIdentifier": "m-only-movies",
                        "Directory": [
                            { "key": "1", "type": "movie", "title": "Movies" }
                        ]
                    }
                }"#,
            )
        })
        .await;

        let err = PlexClient::connect(&server, "tok", None).await.err().unwrap();
        assert!(err.to_string().contains("no music library section"));
    }

    #[tokio::test]
    async fn warm_song_caches_part_key_and_evicts_on_stale_404() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let meta_300_hits = Arc::new(AtomicUsize::new(0));
        let meta_301_hits = Arc::new(AtomicUsize::new(0));
        let m300 = Arc::clone(&meta_300_hits);
        let m301 = Arc::clone(&meta_301_hits);

        let (server, recorded) = spawn_mock_plex(move |req| {
            let path = req
                .target
                .split_once('?')
                .map_or(req.target.as_str(), |(p, _)| p);
            match path {
                "/library/sections" => MockResponse::json(
                    r#"{
                        "MediaContainer": {
                            "machineIdentifier": "m-warm",
                            "Directory": [{ "key": "7", "type": "artist", "title": "Music" }]
                        }
                    }"#,
                ),
                "/library/metadata/300" => {
                    m300.fetch_add(1, Ordering::SeqCst);
                    MockResponse::json(
                        r#"{
                            "MediaContainer": {
                                "Metadata": [{
                                    "ratingKey": "300",
                                    "type": "track",
                                    "title": "Warm Song",
                                    "Media": [{
                                        "container": "flac",
                                        "Part": [{ "key": "/library/parts/300/file.flac" }]
                                    }]
                                }]
                            }
                        }"#,
                    )
                }
                "/library/parts/300/file.flac" => MockResponse {
                    status: 200,
                    content_type: "audio/flac",
                    body: b"CACHED-FLAC-BYTES".to_vec(),
                },
                "/library/metadata/301" => {
                    let n = m301.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        MockResponse::json(
                            r#"{
                                "MediaContainer": {
                                    "Metadata": [{
                                        "ratingKey": "301",
                                        "type": "track",
                                        "title": "Moved Song",
                                        "Media": [{
                                            "container": "flac",
                                            "Part": [{ "key": "/library/parts/301/old.flac" }]
                                        }]
                                    }]
                                }
                            }"#,
                        )
                    } else {
                        MockResponse::json(
                            r#"{
                                "MediaContainer": {
                                    "Metadata": [{
                                        "ratingKey": "301",
                                        "type": "track",
                                        "title": "Moved Song",
                                        "Media": [{
                                            "container": "flac",
                                            "Part": [{ "key": "/library/parts/301/new.flac" }]
                                        }]
                                    }]
                                }
                            }"#,
                        )
                    }
                }
                "/library/parts/301/new.flac" => MockResponse {
                    status: 200,
                    content_type: "audio/flac",
                    body: b"FRESH-FLAC-BYTES".to_vec(),
                },
                _ => MockResponse::status(404),
            }
        })
        .await;

        let client = PlexClient::connect(&server, "tok", None).await.unwrap();
        let make_song = |id: &str| -> Song {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "title": format!("Track {id}"),
                "artist": "Artist",
                "duration": 180
            }))
            .unwrap()
        };

        // 1. warm_song fetches /library/metadata/300 once and caches the part_key.
        let s300 = make_song("300");
        client.warm_song(&s300).await.unwrap();
        assert_eq!(meta_300_hits.load(Ordering::SeqCst), 1);

        // Second warm_song is a pure cache hit (0 metadata requests).
        client.warm_song(&s300).await.unwrap();
        assert_eq!(meta_300_hits.load(Ordering::SeqCst), 1);

        // open_song skips /library/metadata/300 and streams directly from cached part_key!
        let before_open = recorded.lock().unwrap().len();
        let AudioSource::Http {
            response, suffix, ..
        } = client.open_song(&s300).await.unwrap()
        else {
            panic!("expected AudioSource::Http");
        };
        assert_eq!(suffix.as_deref(), Some("flac"));
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"CACHED-FLAC-BYTES");
        assert_eq!(meta_300_hits.load(Ordering::SeqCst), 1);
        let open_reqs: Vec<String> = recorded.lock().unwrap()[before_open..]
            .iter()
            .map(|r| r.target.clone())
            .collect();
        assert_eq!(open_reqs, vec!["/library/parts/300/file.flac"]);

        // 2. Stale cached part_key returning 404 evicts cache, refetches metadata once, and succeeds.
        let s301 = make_song("301");
        client.warm_song(&s301).await.unwrap();
        assert_eq!(meta_301_hits.load(Ordering::SeqCst), 1);

        let AudioSource::Http { response, .. } = client.open_song(&s301).await.unwrap() else {
            panic!("expected AudioSource::Http");
        };
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"FRESH-FLAC-BYTES");
        assert_eq!(meta_301_hits.load(Ordering::SeqCst), 2);
    }
}
