//! Native Jellyfin / Emby music backend.

use crate::backend::{
    AudioSource, AuthKind, BackendCapabilities, BoxFuture, MusicBackend, ProviderDescriptor,
};
use crate::model::{Album, AlbumList, Artist, ArtistInfo, Found, Playlist, Song, StarKind};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Deserializer, Serialize};
use std::sync::Arc;
use std::time::Duration;

const CLIENT_NAME: &str = "velplay";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TICKS_PER_SECOND: u64 = 10_000_000;

/// Feature flags advertised by the Jellyfin / Emby backend.
pub const fn capabilities() -> BackendCapabilities {
    BackendCapabilities {
        radio: false,
        ..BackendCapabilities::all()
    }
}

/// Static provider descriptor for Jellyfin / Emby.
pub fn descriptor() -> ProviderDescriptor {
    ProviderDescriptor {
        id: "jellyfin".to_owned(),
        name: "Jellyfin".to_owned(),
        auth: AuthKind::Credentials,
        capabilities: capabilities(),
    }
}

/// Accepts `jellyfin.example.com` as well as full URLs; trims whitespace and
/// trailing slashes and defaults to `https://`.
pub fn normalize_server(server: &str) -> String {
    let server = server.trim().trim_end_matches('/');
    if server.contains("://") {
        server.to_owned()
    } else {
        format!("https://{server}")
    }
}

fn stable_device_id(server: &str, identity: &str) -> String {
    format!(
        "{:x}",
        md5::compute(format!("{CLIENT_NAME}-jellyfin|{server}|{identity}").as_bytes())
    )
}

fn format_auth_header(device_id: &str, token: Option<&str>) -> String {
    match token {
        Some(token) => format!(
            "MediaBrowser Client=\"{CLIENT_NAME}\", Device=\"{CLIENT_NAME}\", DeviceId=\"{device_id}\", Version=\"{CLIENT_VERSION}\", Token=\"{token}\""
        ),
        None => format!(
            "MediaBrowser Client=\"{CLIENT_NAME}\", Device=\"{CLIENT_NAME}\", DeviceId=\"{device_id}\", Version=\"{CLIENT_VERSION}\""
        ),
    }
}

fn build_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("velplay/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(4)
        .pool_idle_timeout(Duration::from_secs(30))
        .build()?)
}

fn make_cache_key(server: &str, server_id: &str) -> String {
    format!(
        "jellyfin-{:x}",
        md5::compute(format!("{server}|{server_id}").as_bytes())
    )
}

struct JellyfinInner {
    http: reqwest::Client,
    server: String,
    user_id: String,
    access_token: String,
    server_id: String,
    device_id: String,
    cache_key: String,
}

/// Authenticated client for a Jellyfin or Emby server.
#[derive(Clone)]
pub struct JellyfinClient(Arc<JellyfinInner>);

impl JellyfinClient {
    /// Authenticates with username and password against `POST /Users/AuthenticateByName`.
    pub async fn connect(server: &str, username: &str, password: &str) -> Result<Self> {
        let server = normalize_server(server);
        if server == "https://" {
            bail!("Jellyfin server URL is empty");
        }
        let username = username.trim();
        let device_id = stable_device_id(&server, username);
        let http = build_http_client()?;

        let body = AuthByNameRequest {
            username,
            pw: password,
        };
        let resp = http
            .post(format!("{server}/Users/AuthenticateByName"))
            .header(AUTHORIZATION, format_auth_header(&device_id, None))
            .json(&body)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .context("failed to connect to Jellyfin server")?;

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            bail!(
                "invalid Jellyfin username or password (HTTP {})",
                status.as_u16()
            );
        }
        if !status.is_success() {
            bail!("Jellyfin authentication failed (HTTP {})", status.as_u16());
        }

        let auth: AuthResponse = resp
            .json()
            .await
            .context("invalid Jellyfin authentication response")?;
        if auth.access_token.is_empty() || auth.user.id.is_empty() {
            bail!("Jellyfin authentication response is missing token or user id");
        }

        let server_id = auth
            .server_id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| server.clone());
        let cache_key = make_cache_key(&server, &server_id);

        Ok(Self(Arc::new(JellyfinInner {
            http,
            server,
            user_id: auth.user.id,
            access_token: auth.access_token,
            server_id,
            device_id,
            cache_key,
        })))
    }

    /// Reconstructs and validates a client from a previously issued user id and access token.
    pub async fn from_token(server: &str, user_id: &str, access_token: &str) -> Result<Self> {
        let server = normalize_server(server);
        if server == "https://" {
            bail!("Jellyfin server URL is empty");
        }
        let user_id = user_id.trim();
        if user_id.is_empty() || access_token.is_empty() {
            bail!("Jellyfin user id and access token must not be empty");
        }

        let device_id = stable_device_id(&server, user_id);
        let http = build_http_client()?;
        let resp = http
            .get(format!("{server}/Users/{user_id}"))
            .header(
                AUTHORIZATION,
                format_auth_header(&device_id, Some(access_token)),
            )
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .context("failed to validate Jellyfin session")?;

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            bail!("Jellyfin access token was rejected (HTTP {})", status.as_u16());
        }
        if !status.is_success() {
            bail!(
                "Jellyfin session validation failed (HTTP {})",
                status.as_u16()
            );
        }

        let user: UserDto = resp
            .json()
            .await
            .context("invalid Jellyfin user response")?;
        let server_id = user
            .server_id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| server.clone());
        let cache_key = make_cache_key(&server, &server_id);

        Ok(Self(Arc::new(JellyfinInner {
            http,
            server,
            user_id: user_id.to_owned(),
            access_token: access_token.to_owned(),
            server_id,
            device_id,
            cache_key,
        })))
    }

    /// Returns the `MediaBrowser ...` Authorization header used for authenticated requests.
    pub fn auth_header(&self) -> String {
        format_auth_header(&self.0.device_id, Some(&self.0.access_token))
    }

    /// Normalized base URL of the connected Jellyfin server.
    pub fn server(&self) -> &str {
        &self.0.server
    }

    /// Authenticated Jellyfin user ID.
    pub fn user_id(&self) -> &str {
        &self.0.user_id
    }

    /// Active Jellyfin access token.
    pub fn access_token(&self) -> &str {
        &self.0.access_token
    }

    /// Server identifier reported by Jellyfin (or normalized server URL as fallback).
    pub fn server_id(&self) -> &str {
        &self.0.server_id
    }

    fn get_request(&self, path: &str, params: &[(&str, &str)]) -> reqwest::RequestBuilder {
        self.0
            .http
            .get(format!("{}{path}", self.0.server))
            .header(AUTHORIZATION, self.auth_header())
            .query(params)
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<T> {
        let resp = self
            .get_request(path, params)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("Jellyfin request failed: {path}"))?
            .error_for_status()
            .with_context(|| format!("Jellyfin returned an error for {path}"))?;
        resp.json()
            .await
            .with_context(|| format!("unexpected JSON response from {path}"))
    }

    async fn get_items(&self, path: &str, params: &[(&str, &str)]) -> Result<Vec<BaseItemDto>> {
        let result: ItemsResult = self.get_json(path, params).await?;
        Ok(result.items)
    }

    async fn get_item(&self, item_id: &str) -> Result<BaseItemDto> {
        let path = format!("/Users/{}/Items/{item_id}", self.0.user_id);
        self.get_json(&path, &[]).await
    }

    pub async fn artists(&self) -> Result<Vec<Artist>> {
        let params = [
            ("UserId", self.0.user_id.as_str()),
            ("SortBy", "SortName"),
            ("SortOrder", "Ascending"),
            ("Fields", "PrimaryImageAspectRatio"),
        ];
        match self.get_items("/Artists/AlbumArtists", &params).await {
            Ok(items) if !items.is_empty() => {
                Ok(items.into_iter().map(BaseItemDto::into_artist).collect())
            }
            Ok(_) | Err(_) => {
                let items = self.get_items("/Artists", &params).await?;
                Ok(items.into_iter().map(BaseItemDto::into_artist).collect())
            }
        }
    }

    pub async fn artist(&self, artist_id: &str) -> Result<(Artist, Vec<Album>)> {
        let albums_path = format!("/Users/{}/Items", self.0.user_id);
        let album_params = [
            ("IncludeItemTypes", "MusicAlbum"),
            ("Recursive", "true"),
            ("AlbumArtistIds", artist_id),
            ("SortBy", "ProductionYear,SortName"),
        ];
        let (artist_dto, album_dtos) = futures::future::try_join(
            self.get_item(artist_id),
            self.get_items(&albums_path, &album_params),
        )
        .await?;
        let mut artist = artist_dto.into_artist();
        let albums: Vec<Album> = album_dtos.into_iter().map(BaseItemDto::into_album).collect();
        if artist.album_count == 0 && !albums.is_empty() {
            artist.album_count = albums.len() as u32;
        }
        Ok((artist, albums))
    }

    pub async fn artist_info(&self, artist_id: &str) -> Result<ArtistInfo> {
        let dto = self.get_item(artist_id).await?;
        Ok(dto.into_artist_info())
    }

    pub async fn top_songs(&self, artist_name: &str, count: usize) -> Result<Vec<Song>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let path = format!("/Users/{}/Items", self.0.user_id);
        let limit = count.to_string();
        let params = [
            ("IncludeItemTypes", "Audio"),
            ("Recursive", "true"),
            ("Artists", artist_name),
            ("SortBy", "PlayCount,CommunityRating"),
            ("SortOrder", "Descending"),
            ("Limit", limit.as_str()),
            ("Fields", "MediaSources"),
        ];
        let items = self.get_items(&path, &params).await?;
        Ok(items.into_iter().map(BaseItemDto::into_song).collect())
    }

    pub async fn album(&self, album_id: &str) -> Result<(Album, Vec<Song>)> {
        let songs_path = format!("/Users/{}/Items", self.0.user_id);
        let song_params = [
            ("ParentId", album_id),
            ("IncludeItemTypes", "Audio"),
            ("SortBy", "ParentIndexNumber,IndexNumber,SortName"),
            ("Fields", "MediaSources"),
        ];
        let (album_dto, song_dtos) = futures::future::try_join(
            self.get_item(album_id),
            self.get_items(&songs_path, &song_params),
        )
        .await?;
        let mut album = album_dto.into_album();
        let mut songs: Vec<Song> = song_dtos.into_iter().map(BaseItemDto::into_song).collect();
        songs.sort_by_key(|s| (s.disc_number.unwrap_or(1), s.track.unwrap_or(0)));
        if album.song_count == 0 && !songs.is_empty() {
            album.song_count = songs.len() as u32;
        }
        if album.duration == 0 && !songs.is_empty() {
            album.duration = songs.iter().map(|s| s.duration).sum();
        }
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
        let path = format!("/Users/{}/Items", self.0.user_id);
        let start_index = offset.to_string();
        let limit = size.to_string();
        let mut params = vec![
            ("IncludeItemTypes", "MusicAlbum"),
            ("Recursive", "true"),
            ("StartIndex", start_index.as_str()),
            ("Limit", limit.as_str()),
        ];
        params.extend_from_slice(album_list_sort_params(list));
        let items = self.get_items(&path, &params).await?;
        Ok(items.into_iter().map(BaseItemDto::into_album).collect())
    }

    pub async fn playlists(&self) -> Result<Vec<Playlist>> {
        let path = format!("/Users/{}/Items", self.0.user_id);
        let params = [
            ("IncludeItemTypes", "Playlist"),
            ("Recursive", "true"),
            ("SortBy", "SortName"),
        ];
        let items = self.get_items(&path, &params).await?;
        Ok(items.into_iter().map(BaseItemDto::into_playlist).collect())
    }

    pub async fn playlist_songs(&self, playlist_id: &str) -> Result<Vec<Song>> {
        let path = format!("/Playlists/{playlist_id}/Items");
        let params = [
            ("UserId", self.0.user_id.as_str()),
            ("Fields", "MediaSources"),
        ];
        let items = self.get_items(&path, &params).await?;
        Ok(items.into_iter().map(BaseItemDto::into_song).collect())
    }

    pub async fn starred(&self) -> Result<Found> {
        let path = format!("/Users/{}/Items", self.0.user_id);
        let artist_params = [
            ("Filters", "IsFavorite"),
            ("Recursive", "true"),
            ("IncludeItemTypes", "MusicArtist"),
            ("SortBy", "SortName"),
            ("SortOrder", "Ascending"),
        ];
        let album_params = [
            ("Filters", "IsFavorite"),
            ("Recursive", "true"),
            ("IncludeItemTypes", "MusicAlbum"),
            ("SortBy", "SortName"),
            ("SortOrder", "Ascending"),
        ];
        let song_params = [
            ("Filters", "IsFavorite"),
            ("Recursive", "true"),
            ("IncludeItemTypes", "Audio"),
            ("Fields", "MediaSources"),
            ("SortBy", "SortName"),
            ("SortOrder", "Ascending"),
        ];
        let (artists, albums, songs) = futures::future::try_join3(
            self.get_items(&path, &artist_params),
            self.get_items(&path, &album_params),
            self.get_items(&path, &song_params),
        )
        .await?;
        Ok(Found {
            artists: artists.into_iter().map(BaseItemDto::into_artist).collect(),
            albums: albums.into_iter().map(BaseItemDto::into_album).collect(),
            songs: songs.into_iter().map(BaseItemDto::into_song).collect(),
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
        let path = format!("/Users/{}/Items", self.0.user_id);

        let artists_fut = async {
            if artist_count == 0 {
                return Ok(Vec::new());
            }
            let start = artist_offset.to_string();
            let limit = artist_count.to_string();
            let params = [
                ("SearchTerm", query),
                ("Recursive", "true"),
                ("StartIndex", start.as_str()),
                ("Limit", limit.as_str()),
                ("IncludeItemTypes", "MusicArtist"),
            ];
            let items = self.get_items(&path, &params).await?;
            Ok::<_, anyhow::Error>(items.into_iter().map(BaseItemDto::into_artist).collect())
        };

        let albums_fut = async {
            if album_count == 0 {
                return Ok(Vec::new());
            }
            let start = album_offset.to_string();
            let limit = album_count.to_string();
            let params = [
                ("SearchTerm", query),
                ("Recursive", "true"),
                ("StartIndex", start.as_str()),
                ("Limit", limit.as_str()),
                ("IncludeItemTypes", "MusicAlbum"),
            ];
            let items = self.get_items(&path, &params).await?;
            Ok::<_, anyhow::Error>(items.into_iter().map(BaseItemDto::into_album).collect())
        };

        let songs_fut = async {
            if song_count == 0 {
                return Ok(Vec::new());
            }
            let start = song_offset.to_string();
            let limit = song_count.to_string();
            let params = [
                ("SearchTerm", query),
                ("Recursive", "true"),
                ("StartIndex", start.as_str()),
                ("Limit", limit.as_str()),
                ("IncludeItemTypes", "Audio"),
                ("Fields", "MediaSources"),
            ];
            let items = self.get_items(&path, &params).await?;
            Ok::<_, anyhow::Error>(items.into_iter().map(BaseItemDto::into_song).collect())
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
        let path = format!("/Items/{id}/InstantMix");
        let limit = count.to_string();
        let params = [
            ("UserId", self.0.user_id.as_str()),
            ("Limit", limit.as_str()),
            ("Fields", "MediaSources"),
        ];
        let items = self.get_items(&path, &params).await?;
        Ok(items.into_iter().map(BaseItemDto::into_song).collect())
    }

    pub async fn set_starred(&self, _kind: StarKind, id: &str, on: bool) -> Result<()> {
        let url = format!("{}/Users/{}/FavoriteItems/{id}", self.0.server, self.0.user_id);
        let req = if on {
            self.0.http.post(&url)
        } else {
            self.0.http.delete(&url)
        };
        req.header(AUTHORIZATION, self.auth_header())
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .context("failed to update Jellyfin favorite state")?
            .error_for_status()
            .context("Jellyfin rejected favorite update")?;
        Ok(())
    }

    pub async fn scrobble(&self, song_id: &str, submission: bool) -> Result<()> {
        let path = if submission {
            "/Sessions/Playing/Stopped"
        } else {
            "/Sessions/Playing"
        };
        let body = PlaybackReport { item_id: song_id };
        self.0
            .http
            .post(format!("{}{path}", self.0.server))
            .header(AUTHORIZATION, self.auth_header())
            .json(&body)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("failed to report playback to {path}"))?
            .error_for_status()
            .with_context(|| format!("Jellyfin rejected playback report to {path}"))?;
        Ok(())
    }

    pub async fn cover_art(&self, id: &str, size: u32) -> Result<Bytes> {
        let path = format!("/Items/{id}/Images/Primary");
        let size_str = size.to_string();
        let resp = self
            .get_request(
                &path,
                &[
                    ("maxWidth", size_str.as_str()),
                    ("maxHeight", size_str.as_str()),
                    ("quality", "90"),
                ],
            )
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("failed to fetch cover art for {id}"))?
            .error_for_status()
            .with_context(|| format!("Jellyfin has no cover art for {id}"))?;
        let is_image = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("image/"));
        if !is_image {
            bail!("the server has no cover art for {id}");
        }
        Ok(resp.bytes().await?)
    }

    pub async fn open_song(&self, song: &Song) -> Result<AudioSource> {
        let path = format!("/Audio/{}/stream", song.id);
        let resp = self
            .get_request(&path, &[("static", "true")])
            .send()
            .await
            .with_context(|| format!("failed to open Jellyfin stream for {}", song.id))?
            .error_for_status()
            .with_context(|| format!("Jellyfin stream error for {}", song.id))?;
        let mime = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .or_else(|| song.content_type.clone());
        Ok(AudioSource::Http {
            response: resp,
            suffix: song.suffix.clone(),
            mime,
            live: false,
        })
    }
}

impl MusicBackend for JellyfinClient {
    fn id(&self) -> &'static str {
        "jellyfin"
    }

    fn display_name(&self) -> &'static str {
        "Jellyfin"
    }

    fn cache_key(&self) -> String {
        self.0.cache_key.clone()
    }

    fn capabilities(&self) -> BackendCapabilities {
        capabilities()
    }

    fn open_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<AudioSource>> {
        Box::pin(JellyfinClient::open_song(self, song))
    }

    fn cover_art<'a>(&'a self, id: &'a str, size: u32) -> BoxFuture<'a, Result<Bytes>> {
        Box::pin(JellyfinClient::cover_art(self, id, size))
    }

    fn artists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Artist>>> {
        Box::pin(JellyfinClient::artists(self))
    }

    fn artist<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<(Artist, Vec<Album>)>> {
        Box::pin(JellyfinClient::artist(self, artist_id))
    }

    fn artist_info<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<ArtistInfo>> {
        Box::pin(JellyfinClient::artist_info(self, artist_id))
    }

    fn top_songs<'a>(&'a self, artist_name: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(JellyfinClient::top_songs(self, artist_name, count))
    }

    fn album<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<(Album, Vec<Song>)>> {
        Box::pin(JellyfinClient::album(self, album_id))
    }

    fn album_list<'a>(
        &'a self,
        list: AlbumList,
        size: usize,
        offset: usize,
    ) -> BoxFuture<'a, Result<Vec<Album>>> {
        Box::pin(JellyfinClient::album_list(self, list, size, offset))
    }

    fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
        Box::pin(JellyfinClient::playlists(self))
    }

    fn playlist_songs<'a>(&'a self, playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(JellyfinClient::playlist_songs(self, playlist_id))
    }

    fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
        Box::pin(JellyfinClient::starred(self))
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
        Box::pin(JellyfinClient::search_page(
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
        Box::pin(JellyfinClient::similar_songs(self, id, count))
    }

    fn set_starred<'a>(&'a self, kind: StarKind, id: &'a str, on: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(JellyfinClient::set_starred(self, kind, id, on))
    }

    fn scrobble<'a>(&'a self, song_id: &'a str, submission: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(JellyfinClient::scrobble(self, song_id, submission))
    }
}

fn album_list_sort_params(list: AlbumList) -> &'static [(&'static str, &'static str)] {
    match list {
        AlbumList::Newest => &[("SortBy", "DateCreated"), ("SortOrder", "Descending")],
        AlbumList::Recent => &[("SortBy", "DatePlayed"), ("SortOrder", "Descending")],
        AlbumList::Frequent => &[("SortBy", "PlayCount"), ("SortOrder", "Descending")],
        AlbumList::Random => &[("SortBy", "Random")],
        AlbumList::Alphabetical => &[("SortBy", "SortName"), ("SortOrder", "Ascending")],
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn ticks_to_secs(ticks: Option<i64>) -> u64 {
    ticks
        .filter(|&t| t > 0)
        .map(|t| (t as u64) / TICKS_PER_SECOND)
        .unwrap_or(0)
}

fn clean_overview(raw: &str) -> Option<String> {
    let mut text = String::with_capacity(raw.len());
    let mut in_tag = false;
    for c in raw.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => text.push(c),
            _ => {}
        }
    }
    let text = [
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&nbsp;", " "),
        ("&amp;", "&"),
    ]
    .iter()
    .fold(text, |text, (entity, c)| text.replace(entity, c));
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct AuthByNameRequest<'a> {
    username: &'a str,
    pw: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct PlaybackReport<'a> {
    item_id: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AuthResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    user: UserDto,
    #[serde(default)]
    server_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    server_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ItemsResult {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    items: Vec<BaseItemDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct NameIdPair {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserItemDataDto {
    #[serde(default)]
    is_favorite: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ImageTags {
    #[serde(default)]
    primary: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MediaStream {
    #[serde(default, rename = "Type")]
    stream_type: Option<String>,
    #[serde(default)]
    codec: Option<String>,
    #[serde(default)]
    bit_rate: Option<u64>,
    #[serde(default)]
    sample_rate: Option<u32>,
    #[serde(default)]
    bit_depth: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MediaSourceInfo {
    #[serde(default)]
    container: Option<String>,
    #[serde(default)]
    bitrate: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    media_streams: Vec<MediaStream>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct BaseItemDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    album_id: Option<String>,
    #[serde(default)]
    album_artist: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    album_artists: Vec<NameIdPair>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    artists: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    artist_items: Vec<NameIdPair>,
    #[serde(default)]
    index_number: Option<u32>,
    #[serde(default)]
    parent_index_number: Option<u32>,
    #[serde(default)]
    production_year: Option<u32>,
    #[serde(default)]
    run_time_ticks: Option<i64>,
    #[serde(default)]
    child_count: Option<u32>,
    #[serde(default)]
    song_count: Option<u32>,
    #[serde(default)]
    album_count: Option<u32>,
    #[serde(default)]
    user_data: Option<UserItemDataDto>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    image_tags: Option<ImageTags>,
    #[serde(default)]
    album_primary_image_tag: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    media_sources: Vec<MediaSourceInfo>,
}

impl BaseItemDto {
    fn is_starred(&self) -> bool {
        self.user_data.as_ref().is_some_and(|u| u.is_favorite)
    }

    fn has_primary_image(&self) -> bool {
        self.image_tags
            .as_ref()
            .and_then(|t| t.primary.as_deref())
            .is_some_and(|tag| !tag.is_empty())
    }

    fn cover_art(&self) -> Option<String> {
        if self.has_primary_image() {
            Some(self.id.clone())
        } else if self
            .album_primary_image_tag
            .as_deref()
            .is_some_and(|tag| !tag.is_empty())
        {
            self.album_id.clone()
        } else {
            None
        }
    }

    fn into_artist(self) -> Artist {
        let starred = self.is_starred();
        let cover_art = self.cover_art();
        Artist {
            id: self.id,
            name: self.name,
            album_count: self.album_count.or(self.child_count).unwrap_or(0),
            starred,
            cover_art,
            source: None,
        }
    }

    fn into_artist_info(self) -> ArtistInfo {
        ArtistInfo {
            biography: self.overview.as_deref().and_then(clean_overview),
            similar_artist: Vec::new(),
        }
    }

    fn into_album(self) -> Album {
        let starred = self.is_starred();
        let cover_art = self.cover_art();
        let duration = ticks_to_secs(self.run_time_ticks);
        let artist = self
            .album_artist
            .filter(|s| !s.is_empty())
            .or_else(|| join_pair_names(&self.album_artists))
            .or_else(|| (!self.artists.is_empty()).then(|| self.artists.join(", ")))
            .or_else(|| join_pair_names(&self.artist_items))
            .unwrap_or_default();
        let artist_id = self
            .album_artists
            .first()
            .or_else(|| self.artist_items.first())
            .map(|a| a.id.clone())
            .filter(|id| !id.is_empty());

        Album {
            id: self.id,
            name: self.name,
            artist,
            artist_id,
            year: self.production_year,
            song_count: self.song_count.or(self.child_count).unwrap_or(0),
            duration,
            starred,
            cover_art,
            source: None,
        }
    }

    fn into_song(self) -> Song {
        let starred = self.is_starred();
        let cover_art = self.cover_art();
        let duration = ticks_to_secs(self.run_time_ticks);

        let artist = (!self.artists.is_empty())
            .then(|| self.artists.join(", "))
            .or_else(|| join_pair_names(&self.artist_items))
            .or_else(|| self.album_artist.clone().filter(|s| !s.is_empty()))
            .or_else(|| join_pair_names(&self.album_artists))
            .unwrap_or_default();

        let artist_id = self
            .artist_items
            .first()
            .or_else(|| self.album_artists.first())
            .map(|a| a.id.clone())
            .filter(|id| !id.is_empty());

        let source = self.media_sources.first();
        let audio_stream = source.and_then(|s| {
            s.media_streams.iter().find(|ms| {
                ms.stream_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("Audio"))
            })
        });

        let suffix = source
            .and_then(|s| s.container.as_deref())
            .filter(|c| !c.is_empty())
            .or_else(|| audio_stream.and_then(|a| a.codec.as_deref()).filter(|c| !c.is_empty()))
            .map(|c| c.to_ascii_lowercase());

        let bit_rate = source
            .and_then(|s| s.bitrate)
            .or_else(|| audio_stream.and_then(|a| a.bit_rate))
            .and_then(|bps| u32::try_from(bps / 1000).ok())
            .filter(|&kbps| kbps > 0);

        let sampling_rate = audio_stream
            .and_then(|a| a.sample_rate)
            .filter(|&sr| sr > 0);

        let bit_depth = audio_stream
            .and_then(|a| a.bit_depth)
            .and_then(|bd| u8::try_from(bd).ok())
            .filter(|&bd| bd > 0);

        Song {
            id: self.id,
            title: self.name,
            artist,
            album: self.album.unwrap_or_default(),
            track: self.index_number,
            disc_number: self.parent_index_number,
            duration,
            suffix,
            content_type: None,
            bit_rate,
            sampling_rate,
            bit_depth,
            album_id: self.album_id,
            artist_id,
            starred,
            cover_art,
            source: None,
        }
    }

    fn into_playlist(self) -> Playlist {
        Playlist {
            id: self.id,
            name: self.name,
            song_count: self.song_count.or(self.child_count).unwrap_or(0),
            source: None,
        }
    }
}

fn join_pair_names(pairs: &[NameIdPair]) -> Option<String> {
    let names: Vec<&str> = pairs
        .iter()
        .map(|p| p.name.as_str())
        .filter(|n| !n.is_empty())
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn normalizes_server_urls_and_formats_auth_headers() {
        assert_eq!(
            normalize_server("  media.example.com/  "),
            "https://media.example.com"
        );
        assert_eq!(
            normalize_server("http://127.0.0.1:8096///"),
            "http://127.0.0.1:8096"
        );
        assert_eq!(
            normalize_server("https://jf.local:8920/jellyfin/"),
            "https://jf.local:8920/jellyfin"
        );

        let unauth = format_auth_header("deadbeef", None);
        assert_eq!(
            unauth,
            format!(
                "MediaBrowser Client=\"velplay\", Device=\"velplay\", DeviceId=\"deadbeef\", Version=\"{CLIENT_VERSION}\""
            )
        );

        let authed = format_auth_header("deadbeef", Some("tok-123"));
        assert_eq!(
            authed,
            format!(
                "MediaBrowser Client=\"velplay\", Device=\"velplay\", DeviceId=\"deadbeef\", Version=\"{CLIENT_VERSION}\", Token=\"tok-123\""
            )
        );
    }

    #[test]
    fn descriptor_and_capabilities_disable_only_radio() {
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

        let desc = descriptor();
        assert_eq!(desc.id, "jellyfin");
        assert_eq!(desc.name, "Jellyfin");
        assert_eq!(desc.auth, AuthKind::Credentials);
        assert_eq!(desc.capabilities, caps);
    }

    #[test]
    fn converts_base_item_dtos_to_domain_models() {
        // Song with Primary image absent -> falls back to AlbumId via AlbumPrimaryImageTag
        let song_json = r#"{
            "Id": "song-1",
            "Name": "La femme d'argent",
            "Album": "Moon Safari",
            "AlbumId": "album-1",
            "AlbumArtist": "Air",
            "AlbumArtists": [{"Id": "artist-1", "Name": "Air"}],
            "Artists": ["Air"],
            "ArtistItems": [{"Id": "artist-1", "Name": "Air"}],
            "IndexNumber": 1,
            "ParentIndexNumber": 1,
            "RunTimeTicks": 4315000000,
            "UserData": {"IsFavorite": true},
            "ImageTags": {},
            "AlbumPrimaryImageTag": "abc123",
            "MediaSources": [{
                "Container": "FLAC",
                "Bitrate": 1411200,
                "MediaStreams": [
                    {"Type": "EmbeddedImage"},
                    {"Type": "Audio", "Codec": "flac", "SampleRate": 96000, "BitDepth": 24}
                ]
            }]
        }"#;
        let song = serde_json::from_str::<BaseItemDto>(song_json)
            .unwrap()
            .into_song();
        assert_eq!(song.id, "song-1");
        assert_eq!(song.title, "La femme d'argent");
        assert_eq!(song.artist, "Air");
        assert_eq!(song.artist_id.as_deref(), Some("artist-1"));
        assert_eq!(song.album, "Moon Safari");
        assert_eq!(song.album_id.as_deref(), Some("album-1"));
        assert_eq!(song.track, Some(1));
        assert_eq!(song.disc_number, Some(1));
        assert_eq!(song.duration, 431);
        assert_eq!(song.suffix.as_deref(), Some("flac"));
        assert_eq!(song.bit_rate, Some(1411));
        assert_eq!(song.sampling_rate, Some(96_000));
        assert_eq!(song.bit_depth, Some(24));
        assert!(song.starred);
        assert_eq!(song.cover_art.as_deref(), Some("album-1"));

        // Album with Primary image tag -> cover_art is album's own Id
        let album_json = r#"{
            "Id": "album-1",
            "Name": "Moon Safari",
            "AlbumArtist": "Air",
            "AlbumArtists": [{"Id": "artist-1", "Name": "Air"}],
            "ProductionYear": 1998,
            "ChildCount": 10,
            "RunTimeTicks": 26100000000,
            "UserData": {"IsFavorite": true},
            "ImageTags": {"Primary": "tag-99"}
        }"#;
        let album = serde_json::from_str::<BaseItemDto>(album_json)
            .unwrap()
            .into_album();
        assert_eq!(album.id, "album-1");
        assert_eq!(album.name, "Moon Safari");
        assert_eq!(album.artist, "Air");
        assert_eq!(album.artist_id.as_deref(), Some("artist-1"));
        assert_eq!(album.year, Some(1998));
        assert_eq!(album.song_count, 10);
        assert_eq!(album.duration, 2610);
        assert!(album.starred);
        assert_eq!(album.cover_art.as_deref(), Some("album-1"));

        // Artist with biography and null arrays handled gracefully
        let artist_json = r#"{
            "Id": "artist-1",
            "Name": "Air",
            "AlbumCount": 6,
            "Overview": "  French <b>electronic</b> duo from Versailles.  ",
            "Artists": null,
            "MediaSources": null,
            "UserData": {"IsFavorite": false},
            "ImageTags": {"Primary": "ar-img"}
        }"#;
        let artist_dto: BaseItemDto = serde_json::from_str(artist_json).unwrap();
        let info = BaseItemDto {
            overview: artist_dto.overview.clone(),
            ..BaseItemDto::default()
        }
        .into_artist_info();
        assert_eq!(
            info.about(),
            Some("French electronic duo from Versailles.")
        );
        let artist = artist_dto.into_artist();
        assert_eq!(artist.id, "artist-1");
        assert_eq!(artist.name, "Air");
        assert_eq!(artist.album_count, 6);
        assert!(!artist.starred);
        assert_eq!(artist.cover_art.as_deref(), Some("artist-1"));

        // Playlist
        let playlist_json = r#"{
            "Id": "pl-1",
            "Name": "Late Night",
            "ChildCount": 24
        }"#;
        let playlist = serde_json::from_str::<BaseItemDto>(playlist_json)
            .unwrap()
            .into_playlist();
        assert_eq!(playlist.id, "pl-1");
        assert_eq!(playlist.name, "Late Night");
        assert_eq!(playlist.song_count, 24);
    }

    #[test]
    fn maps_all_album_list_variants_to_jellyfin_sort_params() {
        assert_eq!(
            album_list_sort_params(AlbumList::Newest),
            &[("SortBy", "DateCreated"), ("SortOrder", "Descending")]
        );
        assert_eq!(
            album_list_sort_params(AlbumList::Recent),
            &[("SortBy", "DatePlayed"), ("SortOrder", "Descending")]
        );
        assert_eq!(
            album_list_sort_params(AlbumList::Frequent),
            &[("SortBy", "PlayCount"), ("SortOrder", "Descending")]
        );
        assert_eq!(
            album_list_sort_params(AlbumList::Random),
            &[("SortBy", "Random")]
        );
        assert_eq!(
            album_list_sort_params(AlbumList::Alphabetical),
            &[("SortBy", "SortName"), ("SortOrder", "Ascending")]
        );
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Option<String> {
        let mut buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 2048];
        let header_end = loop {
            let n = socket.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_str = String::from_utf8_lossy(&buf[..header_end]);
        let content_length: usize = header_str
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = socket.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    async fn spawn_mock_jellyfin_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let Some(req) = read_http_request(&mut socket).await else {
                        return;
                    };
                    let first_line = req.lines().next().unwrap_or_default();
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let target = parts.next().unwrap_or("");
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));
                    let has_token = req.contains("Token=\"secret-token\"");

                    let (status, content_type, body): (&str, &str, Vec<u8>) = match (method, path) {
                        ("POST", "/Users/AuthenticateByName") => {
                            if req.contains("\"Username\":\"alice\"")
                                && req.contains("\"Pw\":\"hunter2\"")
                                && req.contains("MediaBrowser Client=\"velplay\"")
                            {
                                (
                                    "200 OK",
                                    "application/json",
                                    br#"{"AccessToken":"secret-token","User":{"Id":"u-42"},"ServerId":"srv-99"}"#.to_vec(),
                                )
                            } else {
                                ("401 Unauthorized", "text/plain", b"Unauthorized".to_vec())
                            }
                        }
                        ("GET", "/Users/u-42") if has_token => (
                            "200 OK",
                            "application/json",
                            br#"{"Id":"u-42","ServerId":"srv-99"}"#.to_vec(),
                        ),
                        ("GET", "/Artists/AlbumArtists") if has_token => (
                            "200 OK",
                            "application/json",
                            br#"{"Items":[{"Id":"ar-1","Name":"Air","AlbumCount":2,"ImageTags":{"Primary":"t1"}}]}"#.to_vec(),
                        ),
                        ("GET", "/Users/u-42/Items/ar-1") if has_token => (
                            "200 OK",
                            "application/json",
                            br#"{"Id":"ar-1","Name":"Air","Overview":"French duo &amp; pioneers."}"#.to_vec(),
                        ),
                        ("GET", "/Users/u-42/Items/al-1") if has_token => (
                            "200 OK",
                            "application/json",
                            br#"{"Id":"al-1","Name":"Moon Safari","AlbumArtist":"Air","AlbumArtists":[{"Id":"ar-1","Name":"Air"}],"ProductionYear":1998,"ImageTags":{"Primary":"al-tag"}}"#.to_vec(),
                        ),
                        ("GET", "/Users/u-42/Items") if has_token => {
                            if query.contains("ParentId=al-1") {
                                (
                                    "200 OK",
                                    "application/json",
                                    br#"{"Items":[{"Id":"s-1","Name":"Sexy Boy","Album":"Moon Safari","AlbumId":"al-1","Artists":["Air"],"ArtistItems":[{"Id":"ar-1","Name":"Air"}],"IndexNumber":2,"ParentIndexNumber":1,"RunTimeTicks":2980000000,"AlbumPrimaryImageTag":"al-tag","MediaSources":[{"Container":"flac","Bitrate":1024000,"MediaStreams":[{"Type":"Audio","SampleRate":44100,"BitDepth":16}]}]}]}"#.to_vec(),
                                )
                            } else if query.contains("IncludeItemTypes=Playlist") {
                                (
                                    "200 OK",
                                    "application/json",
                                    br#"{"Items":[{"Id":"pl-1","Name":"Chill","ChildCount":1}]}"#.to_vec(),
                                )
                            } else if query.contains("IncludeItemTypes=MusicArtist") {
                                (
                                    "200 OK",
                                    "application/json",
                                    br#"{"Items":[{"Id":"ar-1","Name":"Air","AlbumCount":1,"UserData":{"IsFavorite":true}}]}"#.to_vec(),
                                )
                            } else if query.contains("IncludeItemTypes=MusicAlbum") {
                                (
                                    "200 OK",
                                    "application/json",
                                    br#"{"Items":[{"Id":"al-1","Name":"Moon Safari","AlbumArtist":"Air","ProductionYear":1998,"ChildCount":10,"RunTimeTicks":26100000000,"ImageTags":{"Primary":"al-tag"}}]}"#.to_vec(),
                                )
                            } else if query.contains("IncludeItemTypes=Audio") {
                                (
                                    "200 OK",
                                    "application/json",
                                    br#"{"Items":[{"Id":"s-1","Name":"Sexy Boy","Album":"Moon Safari","AlbumId":"al-1","Artists":["Air"],"RunTimeTicks":2980000000}]}"#.to_vec(),
                                )
                            } else {
                                (
                                    "200 OK",
                                    "application/json",
                                    br#"{"Items":[]}"#.to_vec(),
                                )
                            }
                        }
                        ("GET", "/Playlists/pl-1/Items") if has_token => (
                            "200 OK",
                            "application/json",
                            br#"{"Items":[{"Id":"s-1","Name":"Sexy Boy","Album":"Moon Safari","AlbumId":"al-1","Artists":["Air"],"RunTimeTicks":2980000000}]}"#.to_vec(),
                        ),
                        ("GET", "/Items/s-1/InstantMix") if has_token => (
                            "200 OK",
                            "application/json",
                            br#"{"Items":[{"Id":"s-2","Name":"Kelly Watch the Stars","Album":"Moon Safari","AlbumId":"al-1","Artists":["Air"],"RunTimeTicks":2240000000,"MediaSources":[{"Container":"mp3","Bitrate":320000,"MediaStreams":[{"Type":"Audio","SampleRate":44100}]}]}]}"#.to_vec(),
                        ),
                        ("GET", "/Audio/s-1/stream") if has_token && query.contains("static=true") => (
                            "200 OK",
                            "audio/flac",
                            b"fLaC-fake-stream-bytes".to_vec(),
                        ),
                        ("POST" | "DELETE", "/Users/u-42/FavoriteItems/s-1") if has_token => (
                            "200 OK",
                            "application/json",
                            br#"{"IsFavorite":true}"#.to_vec(),
                        ),
                        ("POST", "/Sessions/Playing" | "/Sessions/Playing/Stopped")
                            if has_token && req.contains("\"ItemId\":\"s-1\"") =>
                        {
                            ("204 No Content", "application/json", Vec::new())
                        }
                        ("GET", "/Items/al-1/Images/Primary") if has_token => (
                            "200 OK",
                            "image/png",
                            b"\x89PNG\r\n\x1a\nfake-cover".to_vec(),
                        ),
                        _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                    };

                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn end_to_end_connect_and_music_backend_calls() {
        let (base, server_handle) = spawn_mock_jellyfin_server().await;

        // Invalid credentials surface a clear error.
        let bad = JellyfinClient::connect(&base, "alice", "wrong").await;
        assert!(bad.is_err());

        // Valid login works and formats auth header + cache key.
        let client = JellyfinClient::connect(&base, "alice", "hunter2")
            .await
            .unwrap();
        assert_eq!(client.user_id(), "u-42");
        assert_eq!(client.server_id(), "srv-99");
        assert!(client.auth_header().contains("Token=\"secret-token\""));
        assert_eq!(
            MusicBackend::cache_key(&client),
            format!(
                "jellyfin-{:x}",
                md5::compute(format!("{base}|srv-99").as_bytes())
            )
        );

        // Reconnecting via from_token validates against /Users/{uid}.
        let restored = JellyfinClient::from_token(&base, "u-42", "secret-token")
            .await
            .unwrap();
        assert_eq!(restored.server_id(), "srv-99");

        // Exercise MusicBackend trait object end-to-end.
        let backend: &dyn MusicBackend = &client;
        assert_eq!(backend.id(), "jellyfin");
        assert_eq!(backend.display_name(), "Jellyfin");
        assert!(!backend.capabilities().radio);

        let artists = backend.artists().await.unwrap();
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "Air");

        let (artist, artist_albums) = backend.artist("ar-1").await.unwrap();
        assert_eq!(artist.name, "Air");
        assert_eq!(artist.album_count, 1);
        assert_eq!(artist_albums.len(), 1);

        let info = backend.artist_info("ar-1").await.unwrap();
        assert_eq!(info.about(), Some("French duo & pioneers."));

        let top = backend.top_songs("Air", 5).await.unwrap();
        assert_eq!(top.len(), 1);

        let albums = backend.album_list(AlbumList::Newest, 10, 0).await.unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].name, "Moon Safari");

        let (album, songs) = backend.album("al-1").await.unwrap();
        assert_eq!(album.name, "Moon Safari");
        assert_eq!(album.song_count, 1);
        assert_eq!(album.duration, 298);
        assert_eq!(songs.len(), 1);
        assert_eq!(songs[0].title, "Sexy Boy");
        assert_eq!(songs[0].suffix.as_deref(), Some("flac"));
        assert_eq!(songs[0].bit_rate, Some(1024));
        assert_eq!(songs[0].sampling_rate, Some(44_100));
        assert_eq!(songs[0].bit_depth, Some(16));

        let playlists = backend.playlists().await.unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].name, "Chill");
        let pl_songs = backend.playlist_songs("pl-1").await.unwrap();
        assert_eq!(pl_songs.len(), 1);

        let starred = backend.starred().await.unwrap();
        assert_eq!(starred.artists.len(), 1);
        assert_eq!(starred.albums.len(), 1);
        assert_eq!(starred.songs.len(), 1);

        let mix = backend.similar_songs("s-1", 5).await.unwrap();
        assert_eq!(mix.len(), 1);
        assert_eq!(mix[0].title, "Kelly Watch the Stars");
        assert_eq!(mix[0].suffix.as_deref(), Some("mp3"));
        assert_eq!(mix[0].bit_rate, Some(320));

        let search = backend.search_page("sexy", 0, 0, 0, 5, 0, 5).await.unwrap();
        assert!(search.artists.is_empty());
        assert_eq!(search.albums.len(), 1);
        assert_eq!(search.songs.len(), 1);

        backend.set_starred(StarKind::Song, "s-1", true).await.unwrap();
        backend.set_starred(StarKind::Song, "s-1", false).await.unwrap();
        backend.scrobble("s-1", false).await.unwrap();
        backend.scrobble("s-1", true).await.unwrap();

        let cover = backend.cover_art("al-1", 300).await.unwrap();
        assert!(cover.starts_with(b"\x89PNG"));

        let source = backend.open_song(&songs[0]).await.unwrap();
        match source {
            AudioSource::Http {
                response,
                suffix,
                mime,
                live,
            } => {
                assert!(!live);
                assert_eq!(suffix.as_deref(), Some("flac"));
                assert_eq!(mime.as_deref(), Some("audio/flac"));
                let bytes = response.bytes().await.unwrap();
                assert_eq!(bytes.as_ref(), b"fLaC-fake-stream-bytes");
            }
            _ => panic!("expected AudioSource::Http"),
        }

        server_handle.abort();
    }
}
