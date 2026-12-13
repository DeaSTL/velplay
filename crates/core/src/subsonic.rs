//! Minimal Subsonic / OpenSubsonic API client.

pub use crate::model::{
    Album, AlbumList, Artist, ArtistInfo, Found, ItemSource, Playlist, Song, StarKind, Station,
};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

const API_VERSION: &str = "1.16.1";
const CLIENT_NAME: &str = "velplay";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

struct ClientInner {
    http: reqwest::Client,
    base: String,
    username: String,
    password: String,
    cache_key: String,
}

#[derive(Clone)]
pub struct Client(Arc<ClientInner>);

fn album_list_api_type(list: AlbumList) -> &'static str {
    match list {
        AlbumList::Newest => "newest",
        AlbumList::Recent => "recent",
        AlbumList::Frequent => "frequent",
        AlbumList::Random => "random",
        AlbumList::Alphabetical => "alphabeticalByName",
    }
}

#[derive(Deserialize)]
struct RawEnvelope<'a> {
    #[serde(rename = "subsonic-response", borrow)]
    response: &'a RawValue,
}

#[derive(Deserialize)]
struct ResponseHeader {
    status: String,
    error: Option<ApiError>,
}

#[derive(Deserialize)]
struct EmptyBody {}

#[derive(Deserialize)]
struct ApiError {
    code: i32,
    message: String,
}

#[derive(Deserialize)]
struct ArtistsBody {
    artists: ArtistIndexes,
}
#[derive(Deserialize)]
struct ArtistIndexes {
    #[serde(default)]
    index: Vec<ArtistIndex>,
}
#[derive(Deserialize)]
struct ArtistIndex {
    #[serde(default)]
    artist: Vec<Artist>,
}

#[derive(Deserialize)]
struct ArtistBody {
    artist: ArtistAlbums,
}
#[derive(Deserialize)]
struct ArtistAlbums {
    #[serde(flatten)]
    artist: Artist,
    #[serde(default)]
    album: Vec<Album>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlbumListBody {
    album_list2: AlbumListAlbums,
}
#[derive(Deserialize)]
struct AlbumListAlbums {
    #[serde(default)]
    album: Vec<Album>,
}

#[derive(Deserialize)]
struct PlaylistsBody {
    playlists: PlaylistsList,
}
#[derive(Deserialize)]
struct PlaylistsList {
    #[serde(default)]
    playlist: Vec<Playlist>,
}

#[derive(Deserialize)]
struct PlaylistBody {
    playlist: PlaylistEntries,
}
#[derive(Deserialize)]
struct PlaylistEntries {
    #[serde(default)]
    entry: Vec<Song>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StationsBody {
    internet_radio_stations: StationList,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StationList {
    #[serde(default)]
    internet_radio_station: Vec<Station>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SimilarBody {
    #[serde(default)]
    similar_songs2: SongList,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StarredBody {
    starred2: Found,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchBody {
    search_result3: Found,
}

#[derive(Deserialize)]
struct AlbumBody {
    album: AlbumSongs,
}
#[derive(Deserialize)]
struct AlbumSongs {
    #[serde(flatten)]
    album: Album,
    #[serde(default)]
    song: Vec<Song>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArtistInfoBody {
    #[serde(default)]
    artist_info2: ArtistInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TopSongsBody {
    #[serde(default)]
    top_songs: SongList,
}

#[derive(Deserialize, Default)]
struct SongList {
    #[serde(default)]
    song: Vec<Song>,
}

impl Client {
    pub fn new(server: &str, username: &str, password: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("velplay/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(30))
            .build()?;
        let base = normalize_server(server);
        let digest = md5::compute(format!("{base}\n{username}"));
        let cache_key = format!("{digest:x}")[..12].to_owned();
        Ok(Self(Arc::new(ClientInner {
            http,
            base,
            username: username.to_owned(),
            password: password.to_owned(),
            cache_key,
        })))
    }

    /// Identifies this server and account, e.g. to keep their caches apart.
    pub fn cache_key(&self) -> &str {
        &self.0.cache_key
    }

    /// Token auth: t = md5(password + salt), with a fresh salt per request.
    fn auth(&self) -> [(&'static str, Cow<'_, str>); 6] {
        let salt = format!("{:016x}", rand::random::<u64>());
        let mut ctx = md5::Context::new();
        ctx.consume(self.0.password.as_bytes());
        ctx.consume(salt.as_bytes());
        let token = format!("{:x}", ctx.finalize());
        [
            ("u", Cow::Borrowed(self.0.username.as_str())),
            ("t", Cow::Owned(token)),
            ("s", Cow::Owned(salt)),
            ("v", Cow::Borrowed(API_VERSION)),
            ("c", Cow::Borrowed(CLIENT_NAME)),
            ("f", Cow::Borrowed("json")),
        ]
    }

    fn request(&self, endpoint: &str, params: &[(&str, &str)]) -> reqwest::RequestBuilder {
        self.0
            .http
            .get(format!("{}/rest/{endpoint}", self.0.base))
            .query(&self.auth())
            .query(params)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
    ) -> Result<T> {
        let bytes = self
            .request(endpoint, params)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await
            .with_context(|| format!("unexpected response from {endpoint}"))?;
        parse_response_bytes(&bytes)
            .with_context(|| format!("unexpected response from {endpoint}"))
    }

    pub async fn ping(&self) -> Result<()> {
        self.call::<EmptyBody>("ping", &[]).await.map(drop)
    }

    pub async fn artists(&self) -> Result<Vec<Artist>> {
        let body: ArtistsBody = self.call("getArtists", &[]).await?;
        Ok(body
            .artists
            .index
            .into_iter()
            .flat_map(|i| i.artist)
            .collect())
    }

    /// An artist and their albums.
    pub async fn artist(&self, artist_id: &str) -> Result<(Artist, Vec<Album>)> {
        let body: ArtistBody = self.call("getArtist", &[("id", artist_id)]).await?;
        Ok((body.artist.artist, body.artist.album))
    }

    pub async fn albums(&self, artist_id: &str) -> Result<Vec<Album>> {
        Ok(self.artist(artist_id).await?.1)
    }

    /// An album and its songs, in disc and track order.
    pub async fn album(&self, album_id: &str) -> Result<(Album, Vec<Song>)> {
        let body: AlbumBody = self.call("getAlbum", &[("id", album_id)]).await?;
        let AlbumSongs { album, mut song } = body.album;
        song.sort_by_key(|s| (s.disc_number.unwrap_or(1), s.track.unwrap_or(0)));
        Ok((album, song))
    }

    pub async fn songs(&self, album_id: &str) -> Result<Vec<Song>> {
        Ok(self.album(album_id).await?.1)
    }

    /// Up to `size` albums of `list`, skipping the first `offset`.
    pub async fn album_list(
        &self,
        list: AlbumList,
        size: usize,
        offset: usize,
    ) -> Result<Vec<Album>> {
        let (size, offset) = (size.to_string(), offset.to_string());
        let params = [
            ("type", album_list_api_type(list)),
            ("size", size.as_str()),
            ("offset", offset.as_str()),
        ];
        let body: AlbumListBody = self.call("getAlbumList2", &params).await?;
        Ok(body.album_list2.album)
    }

    pub async fn playlists(&self) -> Result<Vec<Playlist>> {
        let body: PlaylistsBody = self.call("getPlaylists", &[]).await?;
        Ok(body.playlists.playlist)
    }

    pub async fn playlist_songs(&self, playlist_id: &str) -> Result<Vec<Song>> {
        let body: PlaylistBody = self.call("getPlaylist", &[("id", playlist_id)]).await?;
        Ok(body.playlist.entry)
    }

    /// The artist's biography and similar artists. Empty if the server has
    /// no music service to ask.
    pub async fn artist_info(&self, artist_id: &str) -> Result<ArtistInfo> {
        let params = [("id", artist_id), ("count", "8")];
        let body: ArtistInfoBody = self.call("getArtistInfo2", &params).await?;
        Ok(body.artist_info2)
    }

    /// The artist's most played songs, by name as the server's music services
    /// know them. Often empty.
    pub async fn top_songs(&self, artist: &str, count: usize) -> Result<Vec<Song>> {
        let count = count.to_string();
        let params = [("artist", artist), ("count", count.as_str())];
        let body: TopSongsBody = self.call("getTopSongs", &params).await?;
        Ok(body.top_songs.song)
    }

    pub async fn starred(&self) -> Result<Found> {
        let body: StarredBody = self.call("getStarred2", &[]).await?;
        Ok(body.starred2)
    }

    pub async fn search(&self, query: &str) -> Result<Found> {
        self.search_page(query, 0, 30, 0, 60, 0, 150).await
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
        let artist_count = artist_count.to_string();
        let artist_offset = artist_offset.to_string();
        let album_count = album_count.to_string();
        let album_offset = album_offset.to_string();
        let song_count = song_count.to_string();
        let song_offset = song_offset.to_string();
        let params = [
            ("query", query),
            ("artistCount", artist_count.as_str()),
            ("artistOffset", artist_offset.as_str()),
            ("albumCount", album_count.as_str()),
            ("albumOffset", album_offset.as_str()),
            ("songCount", song_count.as_str()),
            ("songOffset", song_offset.as_str()),
        ];
        let body: SearchBody = self.call("search3", &params).await?;
        Ok(body.search_result3)
    }

    pub async fn set_starred(&self, kind: StarKind, id: &str, starred: bool) -> Result<()> {
        let param = match kind {
            StarKind::Song => "id",
            StarKind::Album => "albumId",
            StarKind::Artist => "artistId",
        };
        let endpoint = if starred { "star" } else { "unstar" };
        self.call::<EmptyBody>(endpoint, &[(param, id)])
            .await
            .map(drop)
    }

    pub async fn stations(&self) -> Result<Vec<Station>> {
        let body: StationsBody = self.call("getInternetRadioStations", &[]).await?;
        Ok(body.internet_radio_stations.internet_radio_station)
    }

    /// Opens a station's live stream. It comes straight from the station,
    /// not the Subsonic server, so no credentials are sent.
    pub async fn radio_stream(&self, url: &str) -> Result<reqwest::Response> {
        let resp = self
            .0
            .http
            .get(url)
            .header("Icy-MetaData", "1") // ask for track titles in the stream
            .send()
            .await?
            .error_for_status()?;
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if ["mpegurl", "scpls", "text/", "html"]
            .iter()
            .any(|t| content_type.contains(t))
        {
            bail!(
                "the station's URL is a playlist or web page ({content_type}), not an audio stream"
            );
        }
        Ok(resp)
    }

    /// Songs like a song, album or artist, from the server's music services
    /// (Last.fm, ListenBrainz, Deezer). Empty if it has none to ask.
    pub async fn similar_songs(&self, id: &str, count: usize) -> Result<Vec<Song>> {
        let count = count.to_string();
        let body: SimilarBody = self
            .call("getSimilarSongs2", &[("id", id), ("count", &count)])
            .await?;
        Ok(body.similar_songs2.song)
    }

    /// `submission: false` reports "now playing"; `true` records a play.
    pub async fn scrobble(&self, song_id: &str, submission: bool) -> Result<()> {
        let submission = if submission { "true" } else { "false" };
        self.call::<EmptyBody>("scrobble", &[("id", song_id), ("submission", submission)])
            .await
            .map(drop)
    }

    /// Cover art as image bytes (JPEG or PNG), at most `size` pixels across.
    pub async fn cover_art(&self, id: &str, size: u32) -> Result<Bytes> {
        let size = size.to_string();
        let resp = self
            .request("getCoverArt", &[("id", id), ("size", &size)])
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await?
            .error_for_status()?;
        let is_image = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("image/"));
        if !is_image {
            bail!("the server has no cover art for {id}");
        }
        Ok(resp.bytes().await?)
    }

    /// Opens the (untranscoded) audio for a song. The body is not read yet.
    pub async fn stream(&self, song_id: &str) -> Result<reqwest::Response> {
        let resp = self
            .request("stream", &[("id", song_id)])
            .send()
            .await?
            .error_for_status()?;
        // Errors come back as a normal 200 response with a JSON body.
        let is_error = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("json") || ct.contains("xml"));
        if is_error {
            let bytes = resp.bytes().await.context("stream failed")?;
            parse_response_bytes::<EmptyBody>(&bytes)?;
            bail!("server returned no audio");
        }
        Ok(resp)
    }
}

/// Accepts `music.example.com` as well as full URLs; defaults to https.
pub fn normalize_server(server: &str) -> String {
    let server = server.trim().trim_end_matches('/');
    if server.contains("://") {
        server.to_owned()
    } else {
        format!("https://{server}")
    }
}

fn parse_response_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let envelope: RawEnvelope<'_> = serde_json::from_slice(bytes)?;
    parse_raw_response(envelope.response.get())
}

fn parse_raw_response<T: DeserializeOwned>(raw: &str) -> Result<T> {
    let header: ResponseHeader = serde_json::from_str(raw)?;
    if header.status != "ok" {
        match header.error {
            Some(e) => bail!("server error {}: {}", e.code, e.message),
            None => bail!("server returned status {:?}", header.status),
        }
    }
    serde_json::from_str(raw).context("couldn't parse server response")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse<T: DeserializeOwned>(json: &str) -> Result<T> {
        parse_response_bytes(json.as_bytes())
    }

    #[test]
    fn parses_artists_index() {
        let json = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome",
            "artists":{"index":[{"name":"A","artist":[{"id":"1","name":"Air","albumCount":3}]},
                                {"name":"B","artist":[{"id":"2","name":"Bjork"}]}]}}}"#;
        let body: ArtistsBody = parse(json).unwrap();
        let names: Vec<_> = body
            .artists
            .index
            .into_iter()
            .flat_map(|i| i.artist)
            .map(|a| a.name)
            .collect();
        assert_eq!(names, ["Air", "Bjork"]);
    }

    #[test]
    fn parses_album_songs() {
        let json = r#"{"subsonic-response":{"status":"ok","album":{"id":"al","name":"X",
            "songCount":1,"duration":200,
            "song":[{"id":"s1","title":"One","track":1,"discNumber":1,"duration":200,"artist":"Air","album":"X"}]}}}"#;
        let body: AlbumBody = parse(json).unwrap();
        assert_eq!(body.album.song[0].duration, 200);
        let album = body.album.album;
        assert_eq!(
            (album.name.as_str(), album.song_count, album.duration),
            ("X", 1, 200)
        );
    }

    #[test]
    fn parses_artist_info_and_cleans_up_the_biography() {
        let json = r#"{"subsonic-response":{"status":"ok","artistInfo2":{
            "biography":"Air are a <b>French</b> duo &amp; more.\n  Formed in 1995. <a target='_blank' href=\"https://last.fm\">Read more on Last.fm</a>",
            "similarArtist":[{"id":"2","name":"Daft Punk","coverArt":"ar-2"}]}}}"#;
        let body: ArtistInfoBody = parse(json).unwrap();
        let info = body.artist_info2;
        assert_eq!(
            info.about(),
            Some("Air are a French duo & more. Formed in 1995.")
        );
        assert_eq!(info.similar_artist[0].cover_art.as_deref(), Some("ar-2"));

        // Servers without a music service send an empty object, or nothing.
        let json = r#"{"subsonic-response":{"status":"ok","artistInfo2":{}}}"#;
        let body: ArtistInfoBody = parse(json).unwrap();
        assert_eq!(body.artist_info2.about(), None);
        let json = r#"{"subsonic-response":{"status":"ok","topSongs":{}}}"#;
        let body: TopSongsBody = parse(json).unwrap();
        assert!(body.top_songs.song.is_empty());
    }

    #[test]
    fn parses_an_artist_with_albums() {
        let json = r#"{"subsonic-response":{"status":"ok","artist":{"id":"ar","name":"Air",
            "albumCount":1,"album":[{"id":"al","name":"Moon Safari","year":1998}]}}}"#;
        let body: ArtistBody = parse(json).unwrap();
        assert_eq!(body.artist.artist.name, "Air");
        assert_eq!(body.artist.album[0].name, "Moon Safari");

        // An artist without albums leaves the list out altogether.
        let json = r#"{"subsonic-response":{"status":"ok","artist":{"id":"ar","name":"Air"}}}"#;
        let body: ArtistBody = parse(json).unwrap();
        assert!(body.artist.album.is_empty());
    }

    #[test]
    fn parses_starred_and_search_results() {
        let json = r#"{"subsonic-response":{"status":"ok","starred2":{
            "album":[{"id":"al1","name":"Moon Safari","artist":"Air","artistId":"ar1","year":1998,"starred":"2024-01-01T00:00:00Z"}],
            "song":[{"id":"s1","title":"La femme d'argent","albumId":"al1","starred":"2024-01-01T00:00:00Z"}]}}}"#;
        let body: StarredBody = parse(json).unwrap();
        assert_eq!(body.starred2.albums[0].artist_id.as_deref(), Some("ar1"));
        assert!(body.starred2.songs[0].starred);
        assert!(body.starred2.artists.is_empty());

        let json = r#"{"subsonic-response":{"status":"ok","searchResult3":{"song":[{"id":"s2","title":"Kelly"}]}}}"#;
        let body: SearchBody = parse(json).unwrap();
        assert_eq!(body.search_result3.songs[0].title, "Kelly");
    }

    #[test]
    fn parses_album_lists_and_playlists() {
        let json = r#"{"subsonic-response":{"status":"ok","albumList2":{"album":[{"id":"a","name":"X","artist":"Y"}]}}}"#;
        let body: AlbumListBody = parse(json).unwrap();
        assert_eq!(body.album_list2.album[0].artist, "Y");

        let json = r#"{"subsonic-response":{"status":"ok","playlist":{"id":"p","name":"Mix","entry":[{"id":"s","title":"T"}]}}}"#;
        let body: PlaylistBody = parse(json).unwrap();
        assert_eq!(body.playlist.entry.len(), 1);
    }

    #[test]
    fn parses_radio_stations() {
        let json = r#"{"subsonic-response":{"status":"ok","internetRadioStations":{"internetRadioStation":[
            {"id":"r1","name":"SomaFM Groove Salad","streamUrl":"https://ice1.somafm.com/groovesalad-128-mp3","homePageUrl":"https://somafm.com"}]}}}"#;
        let body: StationsBody = parse(json).unwrap();
        let station = &body.internet_radio_stations.internet_radio_station[0];
        assert_eq!(
            station.stream_url,
            "https://ice1.somafm.com/groovesalad-128-mp3"
        );

        let json = r#"{"subsonic-response":{"status":"ok","internetRadioStations":{}}}"#;
        let body: StationsBody = parse(json).unwrap();
        assert!(
            body.internet_radio_stations
                .internet_radio_station
                .is_empty()
        );
    }

    #[test]
    fn parses_similar_songs_even_when_there_are_none() {
        let json = r#"{"subsonic-response":{"status":"ok","similarSongs2":{"song":[{"id":"s1","title":"Lost"}]}}}"#;
        let body: SimilarBody = parse(json).unwrap();
        assert_eq!(body.similar_songs2.song[0].id, "s1");
        for json in [
            r#"{"subsonic-response":{"status":"ok","similarSongs2":{}}}"#,
            r#"{"subsonic-response":{"status":"ok"}}"#,
        ] {
            let body: SimilarBody = parse(json).unwrap();
            assert!(body.similar_songs2.song.is_empty());
        }
    }

    #[test]
    fn parses_song_codec_and_bitrate_metadata() {
        let json = r#"{"subsonic-response":{"status":"ok","album":{"id":"al","name":"HiRes",
            "songCount":2,"duration":420,
            "song":[
                {"id":"s1","title":"Lossless","suffix":"flac","bitRate":1411,"samplingRate":96000,"bitDepth":24},
                {"id":"s2","title":"Minimal"}
            ]}}}"#;
        let body: AlbumBody = parse(json).unwrap();
        let hi = &body.album.song[0];
        assert_eq!(hi.suffix.as_deref(), Some("flac"));
        assert_eq!(hi.bit_rate, Some(1411));
        assert_eq!(hi.sampling_rate, Some(96_000));
        assert_eq!(hi.bit_depth, Some(24));

        let lo = &body.album.song[1];
        assert_eq!(lo.suffix, None);
        assert_eq!(lo.bit_rate, None);
        assert_eq!(lo.sampling_rate, None);
        assert_eq!(lo.bit_depth, None);
    }

    #[test]
    fn surfaces_api_errors() {
        let json = r#"{"subsonic-response":{"status":"failed","error":{"code":40,"message":"Wrong username or password"}}}"#;
        let err = parse::<serde_json::Value>(json).unwrap_err().to_string();
        assert_eq!(err, "server error 40: Wrong username or password");
    }
}
