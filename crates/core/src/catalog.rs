//! Internal seam over music catalog queries, track/station loading,
//! scrobbling, and starring. Private to `crates/core`.

use crate::audio::TrackHandle;
use crate::backend::MusicBackend;
use crate::model::{Album, Found, Playlist, Song, StarKind, Station};
use anyhow::Result;
use futures::future::BoxFuture;

pub(crate) trait Catalog: Send + Sync {
    fn load_song<'a>(&'a self, song: Song) -> BoxFuture<'a, Result<TrackHandle>>;
    fn warm_song<'a>(&'a self, _song: &'a Song) -> BoxFuture<'a, Result<()>> {
        Box::pin(std::future::ready(Ok(())))
    }
    fn load_station<'a>(&'a self, station: Station) -> BoxFuture<'a, Result<TrackHandle>>;
    fn album_songs<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>>;
    fn artist_albums<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<Vec<Album>>>;
    fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>>;
    fn playlist_songs<'a>(&'a self, playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>>;
    fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>>;
    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Found>>;
    fn stations<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Station>>>;
    fn similar_songs<'a>(&'a self, id: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>>;
    fn set_starred<'a>(&'a self, kind: StarKind, id: &'a str, on: bool) -> BoxFuture<'a, Result<()>>;
    fn scrobble<'a>(&'a self, song_id: &'a str, submission: bool) -> BoxFuture<'a, Result<()>>;
}

pub(crate) struct BackendCatalog<'b>(pub(crate) &'b dyn MusicBackend);

impl Catalog for BackendCatalog<'_> {
    fn load_song<'a>(&'a self, song: Song) -> BoxFuture<'a, Result<TrackHandle>> {
        Box::pin(TrackHandle::load_song(self.0, song))
    }

    fn warm_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<()>> {
        self.0.warm_song(song)
    }

    fn load_station<'a>(&'a self, station: Station) -> BoxFuture<'a, Result<TrackHandle>> {
        Box::pin(TrackHandle::load_station(self.0, station))
    }

    fn album_songs<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
        Box::pin(async move { Ok(self.0.album(album_id).await?.1) })
    }

    fn artist_albums<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<Vec<Album>>> {
        Box::pin(async move { Ok(self.0.artist(artist_id).await?.1) })
    }

    fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
        self.0.playlists()
    }

    fn playlist_songs<'a>(&'a self, playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
        self.0.playlist_songs(playlist_id)
    }

    fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
        self.0.starred()
    }

    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Found>> {
        self.0.search(query)
    }

    fn stations<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Station>>> {
        self.0.stations()
    }

    fn similar_songs<'a>(&'a self, id: &'a str, count: usize) -> BoxFuture<'a, Result<Vec<Song>>> {
        self.0.similar_songs(id, count)
    }

    fn set_starred<'a>(&'a self, kind: StarKind, id: &'a str, on: bool) -> BoxFuture<'a, Result<()>> {
        self.0.set_starred(kind, id, on)
    }

    fn scrobble<'a>(&'a self, song_id: &'a str, submission: bool) -> BoxFuture<'a, Result<()>> {
        self.0.scrobble(song_id, submission)
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use crate::model::Artist;
    use anyhow::anyhow;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    pub(crate) struct FakeCatalog {
        pub songs: Vec<Song>,
        pub albums: Vec<Album>,
        pub artists: Vec<Artist>,
        pub album_songs: HashMap<String, Vec<Song>>,
        pub artist_albums: HashMap<String, Vec<Album>>,
        pub playlists: Vec<Playlist>,
        pub playlist_songs: HashMap<String, Vec<Song>>,
        pub stations: Vec<Station>,
        pub similar: HashMap<String, Vec<Song>>,
        pub starred_found: Found,
        pub fail_load_song: Option<String>,
        pub fail_load_station: Option<String>,
        pub fail_star: Option<String>,
        pub fail_scrobble: Option<String>,
        pub scrobbles: Mutex<Vec<(String, bool)>>,
        pub star_calls: Mutex<Vec<(StarKind, String, bool)>>,
        pub warmed_songs: Mutex<Vec<String>>,
    }

    impl FakeCatalog {
        pub(crate) fn scrobbles(&self) -> Vec<(String, bool)> {
            self.scrobbles.lock().unwrap().clone()
        }

        pub(crate) fn star_calls(&self) -> Vec<(StarKind, String, bool)> {
            self.star_calls.lock().unwrap().clone()
        }

        pub(crate) fn warmed_songs(&self) -> Vec<String> {
            self.warmed_songs.lock().unwrap().clone()
        }
    }

    impl Catalog for FakeCatalog {
        fn load_song<'a>(&'a self, song: Song) -> BoxFuture<'a, Result<TrackHandle>> {
            let res = match &self.fail_load_song {
                Some(err) => Err(anyhow!("{err}")),
                None => Ok(TrackHandle::fake(song.id)),
            };
            Box::pin(std::future::ready(res))
        }

        fn warm_song<'a>(&'a self, song: &'a Song) -> BoxFuture<'a, Result<()>> {
            self.warmed_songs.lock().unwrap().push(song.id.clone());
            Box::pin(std::future::ready(Ok(())))
        }

        fn load_station<'a>(&'a self, station: Station) -> BoxFuture<'a, Result<TrackHandle>> {
            let res = match &self.fail_load_station {
                Some(err) => Err(anyhow!("{err}")),
                None => Ok(TrackHandle::fake(station.id)),
            };
            Box::pin(std::future::ready(res))
        }

        fn album_songs<'a>(&'a self, album_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
            let songs = self.album_songs.get(album_id).cloned().unwrap_or_default();
            Box::pin(std::future::ready(Ok(songs)))
        }

        fn artist_albums<'a>(&'a self, artist_id: &'a str) -> BoxFuture<'a, Result<Vec<Album>>> {
            let albums = self.artist_albums.get(artist_id).cloned().unwrap_or_default();
            Box::pin(std::future::ready(Ok(albums)))
        }

        fn playlists<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Playlist>>> {
            Box::pin(std::future::ready(Ok(self.playlists.clone())))
        }

        fn playlist_songs<'a>(&'a self, playlist_id: &'a str) -> BoxFuture<'a, Result<Vec<Song>>> {
            let songs = self
                .playlist_songs
                .get(playlist_id)
                .cloned()
                .unwrap_or_default();
            Box::pin(std::future::ready(Ok(songs)))
        }

        fn starred<'a>(&'a self) -> BoxFuture<'a, Result<Found>> {
            Box::pin(std::future::ready(Ok(self.starred_found.clone())))
        }

        fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Found>> {
            let q = query.to_lowercase();
            let found = Found {
                artists: self
                    .artists
                    .iter()
                    .filter(|a| a.name.to_lowercase().contains(&q))
                    .cloned()
                    .collect(),
                albums: self
                    .albums
                    .iter()
                    .filter(|a| a.name.to_lowercase().contains(&q))
                    .cloned()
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

        fn similar_songs<'a>(
            &'a self,
            id: &'a str,
            count: usize,
        ) -> BoxFuture<'a, Result<Vec<Song>>> {
            let mut songs = self.similar.get(id).cloned().unwrap_or_default();
            songs.truncate(count);
            Box::pin(std::future::ready(Ok(songs)))
        }

        fn set_starred<'a>(
            &'a self,
            kind: StarKind,
            id: &'a str,
            on: bool,
        ) -> BoxFuture<'a, Result<()>> {
            if let Some(err) = &self.fail_star {
                return Box::pin(std::future::ready(Err(anyhow!("{err}"))));
            }
            self.star_calls
                .lock()
                .unwrap()
                .push((kind, id.to_owned(), on));
            Box::pin(std::future::ready(Ok(())))
        }

        fn scrobble<'a>(&'a self, song_id: &'a str, submission: bool) -> BoxFuture<'a, Result<()>> {
            if submission && let Some(err) = &self.fail_scrobble {
                return Box::pin(std::future::ready(Err(anyhow!("{err}"))));
            }
            self.scrobbles
                .lock()
                .unwrap()
                .push((song_id.to_owned(), submission));
            Box::pin(std::future::ready(Ok(())))
        }
    }
}
