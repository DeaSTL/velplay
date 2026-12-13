//! Provider-agnostic music domain model shared across all backends, the
//! playback engine, queue persistence, and wire protocol.

use serde::{Deserialize, Serialize};

fn deserialize_starred<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = bool;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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

fn deserialize_biography<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.as_deref().and_then(clean_biography))
}

fn clean_biography(html: &str) -> Option<String> {
    let html = html.split("<a ").next().unwrap_or(html);
    let mut text = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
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

/// Identifies which saved profile/provider owns a catalog item when running
/// under [`crate::omni::OmniBackend`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemSource {
    pub profile_id: String,
    pub provider: String,
    pub label: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub album_count: u32,
    /// Whether the user starred it.
    #[serde(default, deserialize_with = "deserialize_starred")]
    pub starred: bool,
    /// The artist's picture, if the backend has one.
    #[serde(default)]
    pub cover_art: Option<String>,
    /// Owning profile/provider metadata when aggregated by [`crate::omni::OmniBackend`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

/// About an artist, from the backend's metadata or music services.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistInfo {
    /// Pre-cleaned plain-text biography (HTML stripped on deserialize).
    #[serde(default, deserialize_with = "deserialize_biography")]
    pub biography: Option<String>,
    #[serde(default)]
    pub similar_artist: Vec<Artist>,
}

impl ArtistInfo {
    /// The biography as plain text, without its tags or its "Read more"
    /// link. `None` if there isn't one.
    pub fn about(&self) -> Option<&str> {
        self.biography.as_deref()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Album {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub artist: String,
    pub artist_id: Option<String>,
    pub year: Option<u32>,
    #[serde(default)]
    pub song_count: u32,
    /// Seconds.
    #[serde(default)]
    pub duration: u64,
    #[serde(default, deserialize_with = "deserialize_starred")]
    pub starred: bool,
    /// Opaque id for `MusicBackend::cover_art`.
    pub cover_art: Option<String>,
    /// Owning profile/provider metadata when aggregated by [`crate::omni::OmniBackend`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Song {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    pub track: Option<u32>,
    pub disc_number: Option<u32>,
    /// Seconds.
    #[serde(default)]
    pub duration: u64,
    /// File extension, e.g. "flac"; a decoding hint.
    #[serde(default)]
    pub suffix: Option<String>,
    pub content_type: Option<String>,
    /// Audio bitrate in kbps, when reported by the backend.
    #[serde(default)]
    pub bit_rate: Option<u32>,
    /// Sample rate in Hz, when reported by the backend.
    #[serde(default)]
    pub sampling_rate: Option<u32>,
    /// Bit depth in bits, when reported by the backend.
    #[serde(default)]
    pub bit_depth: Option<u8>,
    pub album_id: Option<String>,
    pub artist_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_starred")]
    pub starred: bool,
    /// Opaque id for `MusicBackend::cover_art`.
    pub cover_art: Option<String>,
    /// Owning profile/provider metadata when aggregated by [`crate::omni::OmniBackend`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub song_count: u32,
    /// Owning profile/provider metadata when aggregated by [`crate::omni::OmniBackend`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

/// An internet radio station.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Station {
    pub id: String,
    pub name: String,
    pub stream_url: String,
    /// Owning profile/provider metadata when aggregated by [`crate::omni::OmniBackend`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Box<ItemSource>>,
}

/// Albums and songs (and artists) matching a search, or the user's stars.
/// Read with either singular (Subsonic) or plural names; written plural.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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

/// Standard album shelves / browse lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlbumList {
    Newest,
    Recent,
    Frequent,
    Random,
    Alphabetical,
}

impl AlbumList {
    pub const ALL: [AlbumList; 5] = [
        AlbumList::Newest,
        AlbumList::Recent,
        AlbumList::Frequent,
        AlbumList::Random,
        AlbumList::Alphabetical,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AlbumList::Newest => "recently added",
            AlbumList::Recent => "recently played",
            AlbumList::Frequent => "most played",
            AlbumList::Random => "random",
            AlbumList::Alphabetical => "A–Z",
        }
    }
}

/// What a star/unstar applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StarKind {
    Song,
    Album,
    Artist,
}
