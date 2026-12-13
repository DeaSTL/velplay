//! The play queue: songs, which one is current, and repeat mode. Every edit
//! keeps `index` pointing at the same song. Saved between sessions.

use crate::model::Song;
use anyhow::{Context, Result};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    // The aliases read queues saved before the names were lowercased.
    #[default]
    #[serde(alias = "Off")]
    Off,
    #[serde(alias = "All")]
    All,
    #[serde(alias = "One")]
    One,
}

impl Repeat {
    pub fn cycle(self) -> Self {
        match self {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Repeat::Off => "repeat off",
            Repeat::All => "repeat all",
            Repeat::One => "repeat one",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Queue {
    pub songs: Vec<Song>,
    pub index: Option<usize>,
    pub repeat: Repeat,
    /// Set while an endless mix plays: what it grew from. Similar songs are
    /// added as it runs low; replacing or clearing the queue ends it.
    #[serde(default)]
    pub mix: Option<String>,
}

impl Queue {
    pub fn current(&self) -> Option<&Song> {
        self.index.and_then(|i| self.songs.get(i))
    }

    /// What plays when the current track ends on its own.
    pub fn auto_next(&self) -> Option<usize> {
        let i = self.index?;
        match self.repeat {
            Repeat::One => Some(i),
            Repeat::All if !self.songs.is_empty() => Some((i + 1) % self.songs.len()),
            _ => (i + 1 < self.songs.len()).then_some(i + 1),
        }
    }

    /// What `>` skips to. Repeat-one doesn't trap a manual skip.
    pub fn skip_next(&self) -> Option<usize> {
        let i = self.index?;
        if i + 1 < self.songs.len() {
            Some(i + 1)
        } else {
            (self.repeat == Repeat::All && !self.songs.is_empty()).then_some(0)
        }
    }

    pub fn skip_prev(&self) -> Option<usize> {
        match self.index? {
            0 if self.repeat == Repeat::All => self.songs.len().checked_sub(1),
            0 => None,
            i => Some(i - 1),
        }
    }

    /// Replaces everything; nothing is current until playback starts.
    pub fn replace(&mut self, songs: Vec<Song>) {
        self.songs = songs;
        self.index = None;
        self.mix = None;
    }

    /// How many songs are queued after the current one.
    pub fn upcoming(&self) -> usize {
        self.songs
            .len()
            .saturating_sub(self.index.map_or(0, |i| i + 1))
    }

    /// Appends the songs that aren't queued already; returns how many.
    pub fn append_new(&mut self, songs: Vec<Song>) -> usize {
        let mut new_batch = Vec::new();
        {
            let existing: HashSet<&str> = self.songs.iter().map(|s| s.id.as_str()).collect();
            let mut batch_seen: HashSet<String> = HashSet::with_capacity(songs.len());
            for song in songs {
                if !existing.contains(song.id.as_str()) && batch_seen.insert(song.id.clone()) {
                    new_batch.push(song);
                }
            }
        }
        let added = new_batch.len();
        self.songs.extend(new_batch);
        added
    }

    /// Drops the oldest played tracks ahead of `index` when an endless mix
    /// accumulates more than `max_played` history entries.
    pub fn trim_played(&mut self, max_played: usize) {
        let Some(cur) = self.index else {
            return;
        };
        if cur > max_played {
            let drop_n = cur - max_played;
            self.songs.drain(..drop_n);
            self.index = Some(cur - drop_n);
        }
    }

    pub fn append(&mut self, songs: Vec<Song>) {
        self.songs.extend(songs);
    }

    /// Inserts right after the current song (or at the end if none).
    pub fn insert_next(&mut self, songs: Vec<Song>) {
        let at = self.index.map_or(self.songs.len(), |i| i + 1);
        self.songs.splice(at..at, songs);
    }

    /// Removes a song other than the current one.
    pub fn remove(&mut self, i: usize) -> Option<Song> {
        if i >= self.songs.len() || Some(i) == self.index {
            return None;
        }
        let song = self.songs.remove(i);
        if let Some(cur) = self.index
            && i < cur
        {
            self.index = Some(cur - 1);
        }
        Some(song)
    }

    /// Swaps song `i` with its neighbour; returns where it ended up.
    pub fn move_by(&mut self, i: usize, down: bool) -> Option<usize> {
        let j = if down { i + 1 } else { i.checked_sub(1)? };
        self.move_to(i, j).then_some(j)
    }

    /// Moves song `from` to position `to`, shifting the songs between.
    pub fn move_to(&mut self, from: usize, to: usize) -> bool {
        if from >= self.songs.len() || to >= self.songs.len() {
            return false;
        }
        let song = self.songs.remove(from);
        self.songs.insert(to, song);
        self.index = self.index.map(|cur| match cur {
            c if c == from => to,
            c if from < c && c <= to => c - 1,
            c if to <= c && c < from => c + 1,
            c => c,
        });
        true
    }

    /// Shuffles everything after the current song.
    pub fn shuffle_upcoming(&mut self) {
        let start = self.index.map_or(0, |i| i + 1).min(self.songs.len());
        self.songs[start..].shuffle(&mut rand::rng());
    }

    /// Makes song `id` (the one playing) the current song, preferring where
    /// the queue already points. False if it isn't in the queue.
    pub fn point_at(&mut self, id: &str) -> bool {
        if self.current().is_some_and(|s| s.id == id) {
            return true;
        }
        let found = self.find_from_current(id);
        if found.is_some() {
            self.index = found;
        }
        found.is_some()
    }

    /// Where song `id` sits, looking forward from the current song first.
    pub fn find_from_current(&self, id: &str) -> Option<usize> {
        let start = self.index.map_or(0, |i| i + 1);
        let len = self.songs.len();
        (0..len)
            .map(|k| (start + k) % len)
            .find(|&i| self.songs[i].id == id)
    }
}

/// Internal seam over between-session `Queue` persistence.
pub(crate) trait QueueStore: Send {
    fn load(&self) -> Option<(Queue, Duration)>;
    fn save(&self, queue: &Queue, position: Duration) -> Result<()>;
}

pub(crate) struct FileQueueStore {
    path: Option<PathBuf>,
    write_seq: std::sync::Arc<std::sync::atomic::AtomicU64>,
    write_lock: std::sync::Arc<std::sync::Mutex<()>>,
}

impl Default for FileQueueStore {
    fn default() -> Self {
        Self {
            path: path(),
            write_seq: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            write_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        }
    }
}

impl QueueStore for FileQueueStore {
    fn load(&self) -> Option<(Queue, Duration)> {
        load_from(self.path.as_deref()?)
    }

    fn save(&self, queue: &Queue, position: Duration) -> Result<()> {
        let path = self.path.as_deref().context("no state directory")?;
        let bytes = serialize_saved(queue, position)?;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let seq = self
                .write_seq
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let write_seq = std::sync::Arc::clone(&self.write_seq);
            let write_lock = std::sync::Arc::clone(&self.write_lock);
            let path = path.to_path_buf();
            handle.spawn_blocking(move || {
                let _guard = write_lock.lock().unwrap_or_else(|e| e.into_inner());
                if write_seq.load(std::sync::atomic::Ordering::SeqCst) != seq {
                    return; // a newer save superseded this one
                }
                let _ = write_atomic(&path, &bytes);
            });
            Ok(())
        } else {
            write_atomic(path, &bytes)
        }
    }
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct MemoryQueueStore {
    saved: std::sync::Arc<std::sync::Mutex<Option<(Queue, Duration)>>>,
}

#[cfg(test)]
impl MemoryQueueStore {
    pub(crate) fn empty() -> Self {
        Self::default()
    }

    pub(crate) fn seeded(queue: Queue, position: Duration) -> Self {
        Self {
            saved: std::sync::Arc::new(std::sync::Mutex::new(Some((queue, position)))),
        }
    }

    pub(crate) fn last_saved(&self) -> Option<(Queue, Duration)> {
        self.saved.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl QueueStore for MemoryQueueStore {
    fn load(&self) -> Option<(Queue, Duration)> {
        self.saved.lock().unwrap().clone()
    }

    fn save(&self, queue: &Queue, position: Duration) -> Result<()> {
        *self.saved.lock().unwrap() = Some((queue.clone(), position));
        Ok(())
    }
}

#[derive(Deserialize)]
struct Saved {
    queue: Queue,
    position_secs: u64,
}

#[derive(Serialize)]
struct SavedRef<'a> {
    queue: &'a Queue,
    position_secs: u64,
}

fn path() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|d| d.join("velplay/queue.json"))
}

fn serialize_saved(queue: &Queue, position: Duration) -> Result<Vec<u8>> {
    let saved = SavedRef {
        queue,
        position_secs: position.as_secs(),
    };
    Ok(serde_json::to_vec(&saved)?)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("couldn't write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("couldn't update {}", path.display()))
}

fn load_from(path: &Path) -> Option<(Queue, Duration)> {
    let text = std::fs::read(path).ok()?;
    let saved: Saved = serde_json::from_slice(&text).ok()?;
    let mut queue = saved.queue;
    if queue.index.is_some_and(|i| i >= queue.songs.len()) {
        queue.index = None;
    }
    Some((queue, Duration::from_secs(saved.position_secs)))
}

pub fn save(queue: &Queue, position: Duration) -> Result<()> {
    FileQueueStore::default().save(queue, position)
}

/// The queue from last time, and how far into the current song it got.
pub fn load() -> Option<(Queue, Duration)> {
    FileQueueStore::default().load()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str) -> Song {
        serde_json::from_value(serde_json::json!({ "id": id, "title": id })).unwrap()
    }

    fn queue(ids: &[&str], index: Option<usize>) -> Queue {
        Queue {
            songs: ids.iter().map(|id| song(id)).collect(),
            index,
            repeat: Repeat::Off,
            mix: None,
        }
    }

    fn ids(q: &Queue) -> Vec<&str> {
        q.songs.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn points_at_the_playing_song() {
        let mut q = queue(&["a", "b", "c", "b"], Some(1));
        assert!(q.point_at("b"));
        assert_eq!(q.index, Some(1), "already there");
        assert!(q.point_at("c"));
        assert_eq!(q.index, Some(2));
        assert!(q.point_at("b"));
        assert_eq!(q.index, Some(3), "the next copy on from the current song");
        assert!(!q.point_at("z"));
        assert_eq!(q.index, Some(3));
    }

    #[test]
    fn next_respects_repeat_modes() {
        let mut q = queue(&["a", "b"], Some(1));
        assert_eq!(q.auto_next(), None);
        assert_eq!(q.skip_next(), None);
        q.repeat = Repeat::All;
        assert_eq!(q.auto_next(), Some(0));
        assert_eq!(q.skip_next(), Some(0));
        q.repeat = Repeat::One;
        assert_eq!(q.auto_next(), Some(1));
        assert_eq!(q.skip_next(), None, "a manual skip leaves repeat-one");
    }

    #[test]
    fn edits_keep_the_current_song_current() {
        let mut q = queue(&["a", "b", "c", "d"], Some(2)); // c
        assert!(q.remove(2).is_none(), "can't remove the playing song");
        q.remove(0);
        assert_eq!(q.current().unwrap().id, "c");

        q.insert_next(vec![song("x")]);
        assert_eq!(ids(&q), ["b", "c", "x", "d"]);

        assert_eq!(q.move_by(1, false), Some(0)); // move c up
        assert_eq!(ids(&q), ["c", "b", "x", "d"]);
        assert_eq!(q.current().unwrap().id, "c");
        assert_eq!(q.move_by(0, false), None);
    }

    #[test]
    fn moves_keep_the_current_song_current() {
        let mut q = queue(&["a", "b", "c", "d", "e"], Some(2)); // c
        assert!(q.move_to(0, 3));
        assert_eq!(ids(&q), ["b", "c", "d", "a", "e"]);
        assert_eq!(q.current().unwrap().id, "c");
        assert!(q.move_to(4, 0));
        assert_eq!(ids(&q), ["e", "b", "c", "d", "a"]);
        assert_eq!(q.current().unwrap().id, "c");
        assert!(q.move_to(2, 4), "the current song can move too");
        assert_eq!(q.index, Some(4));
        assert!(!q.move_to(1, 5));
    }

    #[test]
    fn reads_repeat_modes_saved_before_they_were_lowercased() {
        let old: Repeat = serde_json::from_str("\"All\"").unwrap();
        assert_eq!(old, Repeat::All);
        assert_eq!(serde_json::to_string(&Repeat::One).unwrap(), "\"one\"");
    }

    #[test]
    fn shuffle_leaves_played_and_current_songs_alone() {
        let mut q = queue(&["a", "b", "c", "d", "e", "f"], Some(1));
        q.shuffle_upcoming();
        assert_eq!(&ids(&q)[..2], ["a", "b"]);
        let mut rest = ids(&q)[2..].to_vec();
        rest.sort();
        assert_eq!(rest, ["c", "d", "e", "f"]);
    }

    #[test]
    fn mixes_only_add_songs_not_already_queued() {
        let mut q = queue(&["a", "b", "c"], Some(1));
        assert_eq!(q.upcoming(), 1);
        assert_eq!(
            q.append_new(vec![song("c"), song("d"), song("a"), song("d")]),
            1
        );
        assert_eq!(ids(&q), ["a", "b", "c", "d"]);
        q.mix = Some("b".into());
        q.replace(vec![song("x")]);
        assert_eq!(q.mix, None, "replacing the queue ends the mix");
        assert_eq!(q.upcoming(), 1, "nothing current yet");
    }

    #[test]
    fn finds_songs_ahead_of_the_current_one_first() {
        let q = queue(&["a", "b", "a"], Some(1));
        assert_eq!(q.find_from_current("a"), Some(2));
    }

    #[test]
    fn file_store_round_trips_and_clamps_out_of_bounds_index() {
        let dir = std::env::temp_dir().join(format!("velplay-queue-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("queue.json");
        let store = FileQueueStore {
            path: Some(file),
            ..FileQueueStore::default()
        };

        let q = queue(&["a", "b"], Some(1));
        store.save(&q, Duration::from_secs(42)).unwrap();
        let (loaded, pos) = store.load().unwrap();
        assert_eq!(ids(&loaded), ["a", "b"]);
        assert_eq!(loaded.index, Some(1));
        assert_eq!(pos, Duration::from_secs(42));

        // Corrupt out-of-bounds index is cleared on load.
        let bad = queue(&["a"], Some(9));
        store.save(&bad, Duration::from_secs(5)).unwrap();
        let (loaded, _) = store.load().unwrap();
        assert_eq!(loaded.index, None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
