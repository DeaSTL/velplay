//! Things the library is browsed by: where a list of songs comes from, what a
//! mix grows from, and resolving CLI/MPRIS targets and stations.

use crate::backend::MusicBackend;
use crate::catalog::{BackendCatalog, Catalog};
use crate::control::{Kind, Target};
use crate::model::{Album, Artist, Playlist, Song, StarKind, Station};
#[cfg(feature = "backend-subsonic")]
use crate::subsonic::Client;
use anyhow::{Result, anyhow, bail};

/// Somewhere a list of songs comes from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SongSource {
    Album(String),
    Playlist(String),
    Starred,
    /// Every album by the artist, in the server's order.
    Artist(String),
}

impl SongSource {
    #[cfg(feature = "backend-subsonic")]
    pub async fn load(self, client: Client) -> Result<Vec<Song>> {
        self.load_from(&client).await
    }

    pub async fn load_from(self, backend: &dyn MusicBackend) -> Result<Vec<Song>> {
        self.load_with(&BackendCatalog(backend)).await
    }

    pub(crate) async fn load_with(self, catalog: &dyn Catalog) -> Result<Vec<Song>> {
        match self {
            SongSource::Album(id) => catalog.album_songs(&id).await,
            SongSource::Playlist(id) => catalog.playlist_songs(&id).await,
            SongSource::Starred => Ok(catalog.starred().await?.songs),
            SongSource::Artist(id) => {
                use futures::stream::{self, StreamExt, TryStreamExt};
                let albums = catalog.artist_albums(&id).await?;
                let lists: Vec<Vec<Song>> = stream::iter(albums)
                    .map(|a| async move { catalog.album_songs(&a.id).await })
                    .buffered(6)
                    .try_collect()
                    .await?;
                Ok(lists.into_iter().flatten().collect())
            }
        }
    }
}

/// What a mix grows from: a song, album or artist.
#[derive(Debug, Clone, PartialEq)]
pub struct MixSeed {
    pub id: String,
    /// Shown as "mix from {name}".
    pub name: String,
    /// A seed song plays first.
    pub song: Option<Song>,
}

impl MixSeed {
    pub fn song(song: &Song) -> Self {
        Self {
            id: song.id.clone(),
            name: format!("{} by {}", song.title, song.artist),
            song: Some(song.clone()),
        }
    }

    pub fn album(album: &Album) -> Self {
        Self {
            id: album.id.clone(),
            name: album.name.clone(),
            song: None,
        }
    }

    pub fn artist(artist: &Artist) -> Self {
        Self {
            id: artist.id.clone(),
            name: artist.name.clone(),
            song: None,
        }
    }
}

/// One thing in the library, as named by an external command.
#[derive(Debug, Clone)]
pub enum Item {
    Song(Song),
    Album(Album),
    Artist(Artist),
    Playlist(Playlist),
    Starred,
}

impl Item {
    /// The best match for `target`: an exact name if there is one, otherwise
    /// what the server ranks first.
    #[cfg(feature = "backend-subsonic")]
    pub async fn find(client: &Client, target: &Target) -> Result<Item> {
        Self::find_in(client, target).await
    }

    /// The best match for `target` on an arbitrary [`MusicBackend`].
    pub async fn find_in(backend: &dyn MusicBackend, target: &Target) -> Result<Item> {
        Self::find_with(&BackendCatalog(backend), target).await
    }

    pub(crate) async fn find_with(catalog: &dyn Catalog, target: &Target) -> Result<Item> {
        let query = target.query.trim();
        if target.kind == Kind::Starred {
            return Ok(Item::Starred);
        }
        if query.is_empty() {
            bail!("say which {} to look for", target.kind);
        }
        let missing = || anyhow!("no {} matches \u{201c}{query}\u{201d}", target.kind);
        if target.kind == Kind::Playlist {
            let lists = catalog.playlists().await?;
            return find_named(lists, query, |p| &p.name)
                .map(Item::Playlist)
                .ok_or_else(missing);
        }
        let found = catalog.search(query).await?;
        let item = match target.kind {
            Kind::Song => best(found.songs, query, |s| &s.title).map(Item::Song),
            Kind::Album => best(found.albums, query, |a| &a.name).map(Item::Album),
            Kind::Artist => best(found.artists, query, |a| &a.name).map(Item::Artist),
            Kind::Playlist | Kind::Starred => unreachable!("handled above"),
        };
        item.ok_or_else(missing)
    }

    /// For messages, e.g. "Moon Safari by Air".
    pub fn describe(&self) -> String {
        match self {
            Item::Song(s) => format!("{} by {}", s.title, s.artist),
            Item::Album(a) => format!("{} by {}", a.name, a.artist),
            Item::Artist(a) => a.name.clone(),
            Item::Playlist(p) => format!("the playlist {}", p.name),
            Item::Starred => "your starred songs".to_owned(),
        }
    }

    #[cfg(feature = "backend-subsonic")]
    pub async fn songs(self, client: Client) -> Result<Vec<Song>> {
        self.songs_from(&client).await
    }

    pub async fn songs_from(self, backend: &dyn MusicBackend) -> Result<Vec<Song>> {
        self.songs_with(&BackendCatalog(backend)).await
    }

    pub(crate) async fn songs_with(self, catalog: &dyn Catalog) -> Result<Vec<Song>> {
        let source = match self {
            Item::Song(song) => return Ok(vec![song]),
            Item::Album(a) => SongSource::Album(a.id),
            Item::Artist(a) => SongSource::Artist(a.id),
            Item::Playlist(p) => SongSource::Playlist(p.id),
            Item::Starred => SongSource::Starred,
        };
        source.load_with(catalog).await
    }

    /// Mixes grow from a song, album or artist.
    pub fn seed(&self) -> Option<MixSeed> {
        match self {
            Item::Song(s) => Some(MixSeed::song(s)),
            Item::Album(a) => Some(MixSeed::album(a)),
            Item::Artist(a) => Some(MixSeed::artist(a)),
            Item::Playlist(_) | Item::Starred => None,
        }
    }

    /// What starring it means to the server, if it can be starred.
    pub fn star(&self) -> Option<(StarKind, &str)> {
        match self {
            Item::Song(s) => Some((StarKind::Song, &s.id)),
            Item::Album(a) => Some((StarKind::Album, &a.id)),
            Item::Artist(a) => Some((StarKind::Artist, &a.id)),
            Item::Playlist(_) | Item::Starred => None,
        }
    }
}

/// Finds a radio station by case-insensitive exact match, falling back to first
/// case-insensitive substring match.
#[cfg(feature = "backend-subsonic")]
pub async fn find_station(client: &Client, name: &str) -> Result<Station> {
    find_station_in(client, name).await
}

/// Finds a radio station on an arbitrary [`MusicBackend`].
pub async fn find_station_in(backend: &dyn MusicBackend, name: &str) -> Result<Station> {
    find_station_with(&BackendCatalog(backend), name).await
}

pub(crate) async fn find_station_with(catalog: &dyn Catalog, name: &str) -> Result<Station> {
    let query = name.trim();
    if query.is_empty() {
        bail!("say which station to play");
    }
    let stations = catalog.stations().await?;
    find_named(stations, query, |s| &s.name)
        .ok_or_else(|| anyhow!("no station matches \u{201c}{query}\u{201d}"))
}

/// Exact case-insensitive match first, else first substring match.
fn find_named<T>(items: Vec<T>, query: &str, name: impl Fn(&T) -> &str) -> Option<T> {
    let lowered = query.to_lowercase();
    let exact = items.iter().position(|item| name(item).to_lowercase() == lowered);
    let near = || {
        items
            .iter()
            .position(|item| name(item).to_lowercase().contains(&lowered))
    };
    let i = exact.or_else(near)?;
    items.into_iter().nth(i)
}

/// The first exact (case-insensitive) name match, else the first item.
fn best<T>(items: Vec<T>, query: &str, name: impl Fn(&T) -> &str) -> Option<T> {
    let lowered = query.to_lowercase();
    let i = items
        .iter()
        .position(|item| name(item).to_lowercase() == lowered)
        .unwrap_or(0);
    items.into_iter().nth(i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::fake::FakeCatalog;
    use futures::FutureExt;

    #[test]
    fn prefers_an_exact_name_over_the_first_result() {
        let names = vec!["Air Album 1", "Air", "Airwaves"];
        assert_eq!(best(names.clone(), "air", |n| n), Some("Air"));
        assert_eq!(best(names, "ai", |n| n), Some("Air Album 1"));
        assert_eq!(best(Vec::<&str>::new(), "x", |n| n), None);
    }

    #[test]
    fn find_station_prefers_exact_match_then_substring() {
        let catalog = FakeCatalog {
            stations: vec![
                Station {
                    id: "1".into(),
                    name: "NTS 2".into(),
                    stream_url: "https://nts/2".into(),
                    source: None,
                },
                Station {
                    id: "2".into(),
                    name: "NTS".into(),
                    stream_url: "https://nts/1".into(),
                    source: None,
                },
            ],
            ..FakeCatalog::default()
        };
        let exact = find_station_with(&catalog, "nts")
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(exact.id, "2");

        let sub = find_station_with(&catalog, "2")
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(sub.id, "1");

        assert!(find_station_with(&catalog, "   ").now_or_never().unwrap().is_err());
        assert!(find_station_with(&catalog, "fip").now_or_never().unwrap().is_err());
    }
}
