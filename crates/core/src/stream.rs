//! Progressive HTTP download exposed as a blocking `Read + Seek`, so the
//! decoder can start on the first few kilobytes while the rest arrives.
//!
//! Tracks above `SPILL_THRESHOLD` transparently spill to an unlinked temp file
//! (reclaimed automatically by the OS on drop/exit) so large FLAC/WAV tracks
//! keep RSS near zero while preserving instant local seeking via OS page cache.
//! Live radio streams use a bounded `VecDeque` ring buffer and strip in-band
//! ICY metadata.

use futures::future::{Either, select};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::pin::pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use tokio::sync::Notify;

/// Live mode drops played bytes once this many have piled up...
const TRIM_AT: usize = 256 << 10;
/// ...keeping this much behind the read position, just in case.
const KEEP_BEHIND: usize = 64 << 10;
/// Backpressure ceiling for live radio buffers so bursty servers can't bloat RAM.
const LIVE_MAX_BUF: usize = 512 << 10;
/// Tracks larger than this spill from RAM to an unlinked temp file.
const SPILL_THRESHOLD: usize = 2 << 20;

enum Storage {
    /// Small non-live tracks (or before reaching `SPILL_THRESHOLD`).
    Mem(Vec<u8>),
    /// Large non-live tracks spilled to an unlinked temp file.
    File { file: Arc<File>, written: u64 },
    /// Endless live stream (radio): O(1) front trimming via `VecDeque`.
    Live(VecDeque<u8>),
    /// Freed after `cancel()`.
    Empty,
}

impl Default for Storage {
    fn default() -> Self {
        Self::Mem(Vec::new())
    }
}

impl Storage {
    fn available(&self) -> u64 {
        match self {
            Self::Mem(v) => v.len() as u64,
            Self::File { written, .. } => *written,
            Self::Live(d) => d.len() as u64,
            Self::Empty => 0,
        }
    }

    fn append_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        match self {
            Self::Mem(v) => {
                if v.len() + bytes.len() > SPILL_THRESHOLD
                    && let Ok(mut file) = tempfile::tempfile()
                {
                    file.write_all(v)?;
                    file.write_all(bytes)?;
                    let written = (v.len() + bytes.len()) as u64;
                    *self = Self::File {
                        file: Arc::new(file),
                        written,
                    };
                    return Ok(());
                }
                v.extend_from_slice(bytes);
                Ok(())
            }
            Self::File { file, written } => {
                #[cfg(unix)]
                {
                    file.write_all_at(bytes, *written)?;
                }
                #[cfg(not(unix))]
                {
                    let mut f = file.as_ref();
                    f.seek(SeekFrom::Start(*written))?;
                    f.write_all(bytes)?;
                }
                *written += bytes.len() as u64;
                Ok(())
            }
            Self::Live(d) => {
                d.extend(bytes);
                Ok(())
            }
            Self::Empty => Ok(()),
        }
    }
}

#[derive(Default)]
struct Buffer {
    storage: Storage,
    /// Stream position of byte 0 in `storage`; non-zero once live mode has trimmed.
    offset: u64,
    live: bool,
    /// The latest ICY `StreamTitle`, for live streams that send one.
    title: Option<String>,
    /// Total size, when the server says (Content-Length).
    len: Option<u64>,
    done: bool,
    failed: Option<String>,
    cancelled: bool,
    /// Number of threads currently parked on `Shared::changed`.
    waiters: u32,
}

impl Buffer {
    fn append(&mut self, bytes: &[u8]) {
        if let Err(e) = self.storage.append_bytes(bytes) {
            self.failed = Some(e.to_string());
        }
    }
}

#[derive(Default)]
struct Shared {
    buf: Mutex<Buffer>,
    changed: Condvar,
    cancel_notify: Notify,
    space_notify: Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Buffer> {
        self.buf.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update(&self, f: impl FnOnce(&mut Buffer)) {
        let should_wake = {
            let mut b = self.lock();
            f(&mut b);
            b.waiters > 0
        };
        if should_wake {
            self.changed.notify_all();
        }
    }
}

/// Reader side, owned by the decoder. Blocks until the requested bytes arrive.
pub struct StreamReader {
    shared: Arc<Shared>,
    pos: u64,
}

/// Control side, kept by the player to observe progress and cancel.
#[derive(Clone)]
pub struct StreamHandle {
    shared: Arc<Shared>,
}

/// Starts pulling `resp`'s body in the background.
pub fn spawn(resp: reqwest::Response) -> (StreamReader, StreamHandle) {
    start(resp, false)
}

/// Like `spawn`, for an endless live stream (internet radio).
pub fn spawn_live(resp: reqwest::Response) -> (StreamReader, StreamHandle) {
    start(resp, true)
}

fn start(mut resp: reqwest::Response, live: bool) -> (StreamReader, StreamHandle) {
    let len = if live { None } else { resp.content_length() };
    let mut icy = live
        .then(|| {
            resp.headers()
                .get("icy-metaint")?
                .to_str()
                .ok()?
                .parse()
                .ok()
        })
        .flatten()
        .filter(|&interval| interval > 0)
        .map(Icy::new);

    let initial_storage = if live {
        Storage::Live(VecDeque::with_capacity(64 << 10))
    } else if len.is_some_and(|n| n as usize > SPILL_THRESHOLD) {
        match tempfile::tempfile() {
            Ok(file) => Storage::File {
                file: Arc::new(file),
                written: 0,
            },
            Err(_) => Storage::Mem(Vec::with_capacity(64 << 10)),
        }
    } else {
        // Reserve only a modest initial slice; avoid huge upfront reservations.
        let initial = len.map_or(0, |n| (n as usize).min(64 << 10));
        Storage::Mem(Vec::with_capacity(initial))
    };

    let shared = Arc::new(Shared::default());
    shared.update(|b| {
        b.len = len;
        b.live = live;
        b.storage = initial_storage;
    });

    let downloader = Arc::clone(&shared);
    tokio::spawn(async move {
        let mut icy_scratch = Vec::new();
        loop {
            // Stop once cancelled, or once nobody but us still holds the buffer.
            let (cancelled, live_full) = {
                let b = downloader.lock();
                let full = b.live && b.storage.available() as usize >= LIVE_MAX_BUF;
                (b.cancelled, full)
            };
            if cancelled || Arc::strong_count(&downloader) == 1 {
                break;
            }
            if live_full {
                let cancel_fut = pin!(downloader.cancel_notify.notified());
                let space_fut = pin!(downloader.space_notify.notified());
                if matches!(select(cancel_fut, space_fut).await, Either::Left(_)) {
                    break;
                }
                continue;
            }

            let cancel_fut = pin!(downloader.cancel_notify.notified());
            let chunk_fut = pin!(resp.chunk());
            let chunk = match select(cancel_fut, chunk_fut).await {
                Either::Left(_) => break,
                Either::Right((res, _)) => res,
            };

            match chunk {
                Ok(Some(chunk)) => {
                    if let Some(icy) = &mut icy {
                        icy_scratch.clear();
                        let title = icy.feed(&chunk, &mut icy_scratch);
                        downloader.update(|b| {
                            if b.cancelled {
                                return;
                            }
                            if let Some(t) = title {
                                b.title = Some(t);
                            }
                            b.append(&icy_scratch);
                        });
                    } else {
                        downloader.update(|b| {
                            if !b.cancelled {
                                b.append(&chunk);
                            }
                        });
                    }
                }
                Ok(None) => {
                    downloader.update(|b| b.done = true);
                    break;
                }
                Err(e) => {
                    downloader.update(|b| b.failed = Some(e.to_string()));
                    break;
                }
            }
        }
    });

    let handle = StreamHandle {
        shared: Arc::clone(&shared),
    };
    (StreamReader { shared, pos: 0 }, handle)
}

impl StreamHandle {
    /// Makes pending and future reads fail immediately, stops the download,
    /// and immediately releases buffered memory / temp file handles.
    pub fn cancel(&self) {
        self.shared.update(|b| {
            b.cancelled = true;
            b.storage = Storage::Empty;
        });
        self.shared.cancel_notify.notify_waiters();
    }

    /// Fraction downloaded, if the total size is known.
    #[cfg(test)]
    pub fn progress(&self) -> Option<f32> {
        let b = self.shared.lock();
        if b.done {
            return Some(1.0);
        }
        b.len
            .filter(|&len| len > 0)
            .map(|len| (b.storage.available() as f64 / len as f64) as f32)
    }

    /// What a live stream says is playing, if it says.
    pub fn title(&self) -> Option<String> {
        self.shared.lock().title.clone()
    }
}

impl Read for StreamReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut b = self.shared.lock();
        loop {
            if b.cancelled {
                return Err(io::Error::other("stream cancelled"));
            }
            if self.pos < b.offset {
                return Err(io::Error::other("that part of the live stream is gone"));
            }
            let start_u64 = self.pos - b.offset;
            match &mut b.storage {
                Storage::Mem(data) => {
                    let start = start_u64 as usize;
                    if start < data.len() {
                        let n = out.len().min(data.len() - start);
                        out[..n].copy_from_slice(&data[start..start + n]);
                        self.pos += n as u64;
                        return Ok(n);
                    }
                }
                Storage::File { file, written } => {
                    if self.pos < *written {
                        let avail = (*written - self.pos) as usize;
                        let want = out.len().min(avail);
                        let file = Arc::clone(file);
                        let pos = self.pos;
                        // Release mutex during pread so downloader never blocks.
                        drop(b);
                        #[cfg(unix)]
                        let n = file.read_at(&mut out[..want], pos)?;
                        #[cfg(not(unix))]
                        let n = {
                            let mut f = file.as_ref();
                            f.seek(SeekFrom::Start(pos))?;
                            f.read(&mut out[..want])?
                        };
                        self.pos += n as u64;
                        return Ok(n);
                    }
                }
                Storage::Live(data) => {
                    let start = start_u64 as usize;
                    if start < data.len() {
                        let n = out.len().min(data.len() - start);
                        let (s1, s2) = data.as_slices();
                        if start < s1.len() {
                            let first = n.min(s1.len() - start);
                            out[..first].copy_from_slice(&s1[start..start + first]);
                            if first < n {
                                out[first..n].copy_from_slice(&s2[..n - first]);
                            }
                        } else {
                            let s2_start = start - s1.len();
                            out[..n].copy_from_slice(&s2[s2_start..s2_start + n]);
                        }
                        self.pos += n as u64;
                        let mut freed = false;
                        if start + n >= TRIM_AT {
                            let drop_n = start + n - KEEP_BEHIND;
                            data.drain(..drop_n);
                            b.offset += drop_n as u64;
                            freed = true;
                        }
                        drop(b);
                        if freed {
                            self.shared.space_notify.notify_one();
                        }
                        return Ok(n);
                    }
                }
                Storage::Empty => {}
            }
            if let Some(e) = &b.failed {
                return Err(io::Error::other(e.clone()));
            }
            if b.done {
                return Ok(0);
            }
            b.waiters += 1;
            b = self
                .shared
                .changed
                .wait(b)
                .unwrap_or_else(|e| e.into_inner());
            b.waiters -= 1;
        }
    }
}

impl Seek for StreamReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            SeekFrom::End(d) => self.total_len()? as i128 + d as i128,
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before start",
            ));
        }
        // Seeking past what's downloaded is fine: the next read waits for it.
        self.pos = target as u64;
        Ok(self.pos)
    }
}

impl StreamReader {
    fn total_len(&self) -> io::Result<u64> {
        let mut b = self.shared.lock();
        loop {
            if b.cancelled {
                return Err(io::Error::other("stream cancelled"));
            }
            if let Some(len) = b.len {
                return Ok(len);
            }
            if b.done || b.failed.is_some() {
                return Ok(b.offset + b.storage.available());
            }
            b.waiters += 1;
            b = self
                .shared
                .changed
                .wait(b)
                .unwrap_or_else(|e| e.into_inner());
            b.waiters -= 1;
        }
    }

    pub fn byte_len(&self) -> Option<u64> {
        self.shared.lock().len
    }
}

/// Splits a SHOUTcast/Icecast stream into audio and metadata. The server
/// sends `interval` audio bytes, then a length byte (×16), then that much
/// metadata such as `StreamTitle='Artist - Song';`, and repeats.
struct Icy {
    interval: usize,
    state: IcyState,
    meta: Vec<u8>,
}

enum IcyState {
    Audio(usize),
    Length,
    Meta(usize),
}

impl Icy {
    fn new(interval: usize) -> Self {
        Self {
            interval,
            state: IcyState::Audio(interval),
            meta: Vec::new(),
        }
    }

    /// Appends the audio in `chunk` to `audio`; returns a new title if one
    /// finished arriving.
    fn feed(&mut self, mut chunk: &[u8], audio: &mut Vec<u8>) -> Option<String> {
        let mut title = None;
        while let Some(&first) = chunk.first() {
            match self.state {
                IcyState::Audio(left) => {
                    let n = left.min(chunk.len());
                    audio.extend_from_slice(&chunk[..n]);
                    chunk = &chunk[n..];
                    self.state = if n == left {
                        IcyState::Length
                    } else {
                        IcyState::Audio(left - n)
                    };
                }
                IcyState::Length => {
                    chunk = &chunk[1..];
                    self.meta.clear();
                    self.state = match first as usize * 16 {
                        0 => IcyState::Audio(self.interval),
                        len => IcyState::Meta(len),
                    };
                }
                IcyState::Meta(left) => {
                    let n = left.min(chunk.len());
                    self.meta.extend_from_slice(&chunk[..n]);
                    chunk = &chunk[n..];
                    if n == left {
                        title = stream_title(&self.meta).or(title);
                        self.state = IcyState::Audio(self.interval);
                    } else {
                        self.state = IcyState::Meta(left - n);
                    }
                }
            }
        }
        title
    }
}

fn stream_title(meta: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(meta);
    let rest = text.split_once("StreamTitle='")?.1;
    // The title itself may contain quotes; the field ends at `';`.
    let title = rest.split_once("';").map_or(rest, |(t, _)| t);
    Some(title.trim_end_matches(['\0', '\'']).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    fn pair() -> (StreamReader, StreamHandle) {
        let shared = Arc::new(Shared::default());
        let handle = StreamHandle {
            shared: Arc::clone(&shared),
        };
        (StreamReader { shared, pos: 0 }, handle)
    }

    #[test]
    fn read_waits_for_data_then_hits_eof() {
        let (mut reader, handle) = pair();
        let writer = Arc::clone(&handle.shared);
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            writer.update(|b| b.append(b"hello"));
            thread::sleep(Duration::from_millis(20));
            writer.update(|b| b.done = true);
        });
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        t.join().unwrap();
        assert_eq!(out, b"hello");
        assert_eq!(handle.progress(), Some(1.0));
    }

    #[test]
    fn cancel_unblocks_a_waiting_read() {
        let (mut reader, handle) = pair();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            handle.cancel();
        });
        assert!(reader.read(&mut [0; 4]).is_err());
        t.join().unwrap();
    }

    #[test]
    fn live_mode_drops_played_bytes() {
        let (mut reader, handle) = pair();
        handle.shared.update(|b| {
            b.live = true;
            b.storage = Storage::Live(VecDeque::from(vec![7; TRIM_AT + 10]));
        });
        let mut out = vec![0; TRIM_AT];
        reader.read_exact(&mut out).unwrap();
        assert_eq!(handle.shared.lock().storage.available(), (KEEP_BEHIND + 10) as u64);
        let mut rest = [0; 10];
        reader.read_exact(&mut rest).unwrap();
        assert_eq!(rest, [7; 10]);
        assert!(
            reader
                .seek(SeekFrom::Start(0))
                .is_ok_and(|_| reader.read(&mut rest).is_err())
        );
    }

    #[test]
    fn spills_to_temp_file_above_threshold_and_supports_seek() {
        let (mut reader, handle) = pair();
        let chunk = vec![0xAB; 512 << 10];
        handle.shared.update(|b| {
            for _ in 0..5 {
                b.append(&chunk);
            }
            b.done = true;
        });
        assert!(matches!(handle.shared.lock().storage, Storage::File { .. }));
        assert_eq!(reader.seek(SeekFrom::End(-4)).unwrap(), (5 * (512 << 10) - 4) as u64);
        let mut tail = [0u8; 4];
        reader.read_exact(&mut tail).unwrap();
        assert_eq!(tail, [0xAB; 4]);
        handle.cancel();
        assert!(matches!(handle.shared.lock().storage, Storage::Empty));
    }

    #[test]
    fn icy_metadata_is_stripped_and_parsed() {
        let mut meta = b"StreamTitle='Can't Stop - It's Live';StreamUrl='';".to_vec();
        meta.resize(meta.len().div_ceil(16) * 16, 0);
        let mut wire = b"abcd".to_vec();
        wire.push((meta.len() / 16) as u8);
        wire.extend_from_slice(&meta);
        wire.extend_from_slice(b"efgh");
        wire.push(0); // no metadata this time
        wire.extend_from_slice(b"ij");

        // Feed it a byte at a time so every state boundary is crossed.
        let mut icy = Icy::new(4);
        let mut audio = Vec::new();
        let mut titles = Vec::new();
        for byte in &wire {
            titles.extend(icy.feed(std::slice::from_ref(byte), &mut audio));
        }
        assert_eq!(audio, b"abcdefghij");
        assert_eq!(titles, ["Can't Stop - It's Live"]);
    }

    #[test]
    fn seeks_relative_to_known_length() {
        let (mut reader, handle) = pair();
        handle.shared.update(|b| {
            b.len = Some(10);
            b.append(b"0123456789");
        });
        assert_eq!(reader.seek(SeekFrom::End(-3)).unwrap(), 7);
        let mut out = [0; 3];
        reader.read_exact(&mut out).unwrap();
        assert_eq!(&out, b"789");
    }
}
