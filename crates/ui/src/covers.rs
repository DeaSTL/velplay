//! 24x24 (576-slot) LRU cover-art atlas allocator matching `vellum::vulkan::TILE_ATLAS_DIM`
//! + 1-thread off-thread image decode worker signaling completion via a non-blocking Linux `eventfd`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use vellum::vulkan::TILE_ATLAS_DIM;

pub const ATLAS_SIZE: u32 = TILE_ATLAS_DIM;
pub const TILE_SIZE: u32 = 160;
pub const TILE_PAD: u32 = 4;
/// Stride per tile cell: 4px margin on each side of the 160px tile = 168px.
/// 24 * 168 = 4032 <= 4096, giving 24x24 = 576 slots with 8px inter-tile gutters.
pub const TILE_STRIDE: u32 = TILE_SIZE + TILE_PAD * 2;
pub const GRID_DIM: u32 = 24;
pub const MAX_SLOTS: usize = (GRID_DIM * GRID_DIM) as usize;

const WORKER_THREADS: usize = 1;
const MAX_PENDING_JOBS: usize = 64;

const _: () = assert!(TILE_STRIDE == 168);
const _: () = assert!(GRID_DIM * TILE_STRIDE <= ATLAS_SIZE);

struct Job {
    cover_id: String,
    path: PathBuf,
}

struct DecodedCover {
    cover_id: String,
    rgba: Option<Vec<u8>>,
}

struct WorkerQueue {
    jobs: VecDeque<Job>,
    shutdown: bool,
}

#[derive(Clone, Default)]
struct AtlasSlot {
    cover_id: Option<String>,
    last_used_frame: u64,
    uv: [f32; 4],
}

pub struct CoverAtlas {
    slots: Vec<AtlasSlot>,
    id_to_slot: HashMap<String, usize>,
    in_flight: HashSet<String>,
    requested_paths: HashSet<String>,
    failed: HashSet<String>,

    queue: Arc<(Mutex<WorkerQueue>, Condvar)>,
    results: Arc<Mutex<VecDeque<DecodedCover>>>,
    event_fd: RawFd,
    workers: Vec<JoinHandle<()>>,
}

impl CoverAtlas {
    pub fn new() -> io::Result<Self> {
        let event_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if event_fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let queue = Arc::new((
            Mutex::new(WorkerQueue {
                jobs: VecDeque::with_capacity(MAX_PENDING_JOBS),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let results = Arc::new(Mutex::new(VecDeque::new()));
        let mut workers = Vec::with_capacity(WORKER_THREADS);

        for idx in 0..WORKER_THREADS {
            let q = Arc::clone(&queue);
            let res = Arc::clone(&results);
            let efd = event_fd;
            match thread::Builder::new()
                .name(format!("velplay-img-{idx}"))
                .spawn(move || worker_loop(q, res, efd))
            {
                Ok(handle) => workers.push(handle),
                Err(e) => {
                    {
                        let (lock, cvar) = &*queue;
                        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                        guard.shutdown = true;
                        cvar.notify_all();
                    }
                    for w in workers {
                        let _ = w.join();
                    }
                    unsafe {
                        libc::close(event_fd);
                    }
                    return Err(e);
                }
            }
        }

        Ok(Self {
            slots: vec![AtlasSlot::default(); MAX_SLOTS],
            id_to_slot: HashMap::with_capacity(MAX_SLOTS),
            in_flight: HashSet::new(),
            requested_paths: HashSet::new(),
            failed: HashSet::new(),
            queue,
            results,
            event_fd,
            workers,
        })
    }

    pub fn event_fd(&self) -> RawFd {
        self.event_fd
    }

    /// Reads and resets the `eventfd` readiness counter after `epoll` wakes up.
    pub fn drain_eventfd(&self) {
        let mut val: u64 = 0;
        unsafe {
            libc::read(
                self.event_fd,
                (&mut val as *mut u64).cast::<c_void>(),
                std::mem::size_of::<u64>(),
            );
        }
    }

    /// Looks up cached UV coordinates for `cover_id` and bumps its LRU timestamp.
    pub fn get_uv(&mut self, cover_id: &str, frame: u64) -> Option<[f32; 4]> {
        let &slot_idx = self.id_to_slot.get(cover_id)?;
        let slot = &mut self.slots[slot_idx];
        slot.last_used_frame = frame;
        Some(slot.uv)
    }

    /// True if `cover_id` has not been cached, queued for decode, requested from
    /// `velplayd`, or permanently marked failed.
    pub fn needs_path(&self, cover_id: &str) -> bool {
        !self.id_to_slot.contains_key(cover_id)
            && !self.in_flight.contains(cover_id)
            && !self.requested_paths.contains(cover_id)
            && !self.failed.contains(cover_id)
    }

    /// Marks that `ui-cover` has been sent to `velplayd` for `cover_id`.
    pub fn mark_path_requested(&mut self, cover_id: &str) {
        if !self.id_to_slot.contains_key(cover_id) && !self.in_flight.contains(cover_id) {
            self.requested_paths.insert(cover_id.to_owned());
        }
    }

    /// Enqueues an off-thread image decode job for `cover_id` at `path`.
    /// Drops the oldest pending job if the bounded queue (`64`) is saturated.
    pub fn submit_path(&mut self, cover_id: String, path: PathBuf) {
        self.requested_paths.remove(&cover_id);
        if self.id_to_slot.contains_key(&cover_id) || self.in_flight.contains(&cover_id) {
            return;
        }
        self.failed.remove(&cover_id);

        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        while guard.jobs.len() >= MAX_PENDING_JOBS {
            if let Some(dropped) = guard.jobs.pop_front() {
                self.in_flight.remove(&dropped.cover_id);
            }
        }
        self.in_flight.insert(cover_id.clone());
        guard.jobs.push_back(Job { cover_id, path });
        drop(guard);
        cvar.notify_one();
    }

    /// True if `cover_id` is currently requested from `velplayd` or queued/decoding off-thread.
    #[allow(dead_code)]
    pub fn is_loading(&self, cover_id: &str) -> bool {
        self.in_flight.contains(cover_id) || self.requested_paths.contains(cover_id)
    }

    /// True if `cover_id` previously failed to fetch or decode.
    #[allow(dead_code)]
    pub fn is_failed(&self, cover_id: &str) -> bool {
        self.failed.contains(cover_id)
    }

    /// True if any cover is currently requested from `velplayd` or decoding off-thread.
    pub fn has_pending(&self) -> bool {
        !self.in_flight.is_empty() || !self.requested_paths.is_empty()
    }

    /// Marks `cover_id` as unavailable (e.g. `UiCover { path: None }`) so the UI
    /// does not re-request it every frame.
    pub fn mark_failed(&mut self, cover_id: &str) {
        self.requested_paths.remove(cover_id);
        self.in_flight.remove(cover_id);
        self.failed.insert(cover_id.to_owned());
    }

    /// Drains decoded covers, allocates/evicts LRU atlas slots, and returns
    /// `(x, y, 160, 160, rgba)` tiles ready for `VkRenderer::queue_cover_upload`.
    pub fn poll_decoded(&mut self, frame: u64) -> Vec<(u32, u32, u32, u32, Vec<u8>)> {
        let finished: Vec<DecodedCover> = {
            let mut guard = self.results.lock().unwrap_or_else(|p| p.into_inner());
            guard.drain(..).collect()
        };
        let mut uploads = Vec::with_capacity(finished.len());
        for item in finished {
            self.in_flight.remove(&item.cover_id);
            let Some(rgba) = item.rgba else {
                self.failed.insert(item.cover_id);
                continue;
            };
            let (x, y) = self.insert_slot(item.cover_id, frame);
            uploads.push((x, y, TILE_SIZE, TILE_SIZE, rgba));
        }
        uploads
    }

    fn insert_slot(&mut self, cover_id: String, frame: u64) -> (u32, u32) {
        let slot_idx = if let Some(&existing) = self.id_to_slot.get(&cover_id) {
            existing
        } else if let Some(free) = self.slots.iter().position(|s| s.cover_id.is_none()) {
            free
        } else {
            // Evict least-recently-used slot.
            self.slots
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.last_used_frame)
                .map(|(i, _)| i)
                .unwrap_or(0)
        };

        if let Some(prev) = self.slots[slot_idx].cover_id.take()
            && prev != cover_id
        {
            self.id_to_slot.remove(&prev);
        }

        let (x, y) = slot_origin(slot_idx);
        let uv = slot_uv(x, y);
        self.slots[slot_idx] = AtlasSlot {
            cover_id: Some(cover_id.clone()),
            last_used_frame: frame,
            uv,
        };
        self.id_to_slot.insert(cover_id, slot_idx);
        (x, y)
    }
}

impl Drop for CoverAtlas {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.queue;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            guard.shutdown = true;
            cvar.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
        unsafe {
            libc::close(self.event_fd);
        }
    }
}

#[inline]
pub const fn slot_origin(slot_idx: usize) -> (u32, u32) {
    let idx = slot_idx as u32;
    let col = idx % GRID_DIM;
    let row = idx / GRID_DIM;
    (col * TILE_STRIDE + TILE_PAD, row * TILE_STRIDE + TILE_PAD)
}

#[inline]
pub fn slot_uv(x: u32, y: u32) -> [f32; 4] {
    let inv = 1.0 / ATLAS_SIZE as f32;
    // Half-texel inset keeps LINEAR sampling strictly inside the 160x160 tile.
    [
        (x as f32 + 0.5) * inv,
        (y as f32 + 0.5) * inv,
        ((x + TILE_SIZE) as f32 - 0.5) * inv,
        ((y + TILE_SIZE) as f32 - 0.5) * inv,
    ]
}

fn worker_loop(
    queue: Arc<(Mutex<WorkerQueue>, Condvar)>,
    results: Arc<Mutex<VecDeque<DecodedCover>>>,
    event_fd: RawFd,
) {
    let (lock, cvar) = &*queue;
    let mut did_work = false;
    loop {
        let job = {
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            while guard.jobs.is_empty() && !guard.shutdown {
                if did_work {
                    drop(guard);
                    crate::trim_allocator(true);
                    did_work = false;
                    guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                    continue;
                }
                guard = cvar.wait(guard).unwrap_or_else(|p| p.into_inner());
            }
            if guard.shutdown {
                break;
            }
            guard.jobs.pop_front()
        };

        let Some(job) = job else {
            continue;
        };

        let rgba = decode_cover(&job.path);
        did_work = true;
        {
            let mut res = results.lock().unwrap_or_else(|p| p.into_inner());
            res.push_back(DecodedCover {
                cover_id: job.cover_id,
                rgba,
            });
        }
        let one: u64 = 1;
        unsafe {
            libc::write(
                event_fd,
                (&one as *const u64).cast::<c_void>(),
                std::mem::size_of::<u64>(),
            );
        }
    }
}

fn decode_cover(path: &Path) -> Option<Vec<u8>> {
    let img = image::open(path).ok()?;
    let resized = img.resize_to_fill(TILE_SIZE, TILE_SIZE, image::imageops::FilterType::Triangle);
    drop(img);
    let rgba = resized.into_rgba8();
    if rgba.width() == TILE_SIZE && rgba.height() == TILE_SIZE {
        Some(rgba.into_raw())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_uv_math_in_bounds_and_non_overlapping() {
        let mut rects = Vec::with_capacity(MAX_SLOTS);
        for idx in 0..MAX_SLOTS {
            let (x, y) = slot_origin(idx);
            assert!(x >= TILE_PAD);
            assert!(y >= TILE_PAD);
            assert!(x + TILE_SIZE + TILE_PAD <= ATLAS_SIZE);
            assert!(y + TILE_SIZE + TILE_PAD <= ATLAS_SIZE);

            let uv = slot_uv(x, y);
            for &v in &uv {
                assert!((0.0..=1.0).contains(&v), "uv out of [0,1]: {uv:?}");
            }
            assert!(uv[0] < uv[2] && uv[1] < uv[3]);

            for &(ox, oy) in &rects {
                let sep_x = x + TILE_SIZE + TILE_PAD <= ox || ox + TILE_SIZE + TILE_PAD <= x;
                let sep_y = y + TILE_SIZE + TILE_PAD <= oy || oy + TILE_SIZE + TILE_PAD <= y;
                assert!(
                    sep_x || sep_y,
                    "slot {idx} ({x},{y}) overlaps/touches ({ox},{oy})"
                );
            }
            rects.push((x, y));
        }
    }

    #[test]
    fn lru_slot_allocation_and_eviction_order() {
        let mut atlas = CoverAtlas::new().expect("atlas init");

        // Fill all 576 slots at frames 1..=576.
        for i in 0..MAX_SLOTS {
            let id = format!("c{i}");
            let (x, y) = atlas.insert_slot(id.clone(), (i + 1) as u64);
            assert_eq!((x, y), slot_origin(i));
            assert!(!atlas.needs_path(&id));
        }

        // Touch c0 at frame 1000 so c1 becomes the least-recently-used slot.
        assert!(atlas.get_uv("c0", 1000).is_some());

        // Inserting c_new must evict c1 (last_used_frame = 2) and reuse slot 1.
        let (x, y) = atlas.insert_slot("c_new".to_owned(), 1001);
        assert_eq!((x, y), slot_origin(1));
        assert!(atlas.get_uv("c1", 1002).is_none());
        assert!(atlas.needs_path("c1"));
        assert!(atlas.get_uv("c0", 1002).is_some());
        assert!(atlas.get_uv("c_new", 1002).is_some());
    }

    #[test]
    fn real_png_decode_signals_eventfd_and_uploads() {
        let mut atlas = CoverAtlas::new().expect("atlas init");
        let tmp = std::env::temp_dir().join(format!(
            "velplay-cover-test-{}.png",
            std::process::id()
        ));

        // Create a real non-square 200x120 PNG so center-crop + Triangle resize is exercised.
        let img = image::RgbaImage::from_fn(200, 120, |x, y| {
            image::Rgba([((x * 255) / 200) as u8, ((y * 255) / 120) as u8, 200, 255])
        });
        img.save(&tmp).expect("write test png");

        assert!(atlas.needs_path("al-1"));
        assert!(!atlas.is_loading("al-1"));
        assert!(!atlas.is_failed("al-1"));
        assert!(!atlas.has_pending());

        atlas.mark_path_requested("al-1");
        assert!(!atlas.needs_path("al-1"));
        assert!(atlas.is_loading("al-1"));
        assert!(atlas.has_pending());

        atlas.submit_path("al-1".to_owned(), tmp.clone());
        assert!(atlas.is_loading("al-1"));
        assert!(atlas.has_pending());

        let mut pfd = libc::pollfd {
            fd: atlas.event_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 5000) };
        assert!(ready > 0 && (pfd.revents & libc::POLLIN) != 0);
        atlas.drain_eventfd();

        let uploads = atlas.poll_decoded(10);
        assert!(!atlas.is_loading("al-1"));
        assert!(!atlas.is_failed("al-1"));
        assert!(!atlas.has_pending());
        assert_eq!(uploads.len(), 1);
        let (x, y, w, h, rgba) = &uploads[0];
        assert_eq!((*x, *y), slot_origin(0));
        assert_eq!((*w, *h), (TILE_SIZE, TILE_SIZE));
        assert_eq!(rgba.len(), (TILE_SIZE * TILE_SIZE * 4) as usize);
        // Blue channel should be ~200 across the decoded RGBA image.
        assert!(rgba[2] >= 190 && rgba[3] == 255);

        let uv = atlas.get_uv("al-1", 11).expect("cached uv");
        assert_eq!(uv, slot_uv(*x, *y));

        atlas.mark_failed("al-missing");
        assert!(atlas.is_failed("al-missing"));
        assert!(!atlas.is_loading("al-missing"));
        assert!(!atlas.needs_path("al-missing"));

        let _ = std::fs::remove_file(&tmp);
    }
}
