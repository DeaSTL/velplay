//! Audio output seam, progressive track decoding, and the rodio adapter.
//!
//! Private to `crates/core`; callers drive playback through `crate::engine::Engine`.

use crate::backend::{AudioSource, MusicBackend, PcmSource, StreamControl};
use crate::model::{Song, Station};
use crate::stream;
use anyhow::{Context, Result, anyhow};
use rodio::source::SeekError;
use rodio::{ChannelCount, Decoder, DeviceSinkBuilder, MixerDeviceSink, Player as Output, Sample, SampleRate, Source};
use std::io::{BufReader, Read, Seek};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Instantaneous stereo peak levels and 8-band spectrum levels (`0..=255`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MeterSnapshot {
    pub left: u8,
    pub right: u8,
    pub bands: [u8; 8],
}

/// Lock-free real-time PCM level and 8-band spectrum meter.
///
/// Packs all 10 `u8` values (`left`, `right`, `bands[0..8]`) across two
/// `AtomicU64` words with `Ordering::Relaxed` so the audio callback never
/// locks or allocates.
#[derive(Debug, Default)]
pub struct AudioMeter {
    lr_low: AtomicU64,
    high: AtomicU64,
}

impl AudioMeter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        self.lr_low.store(0, Ordering::Relaxed);
        self.high.store(0, Ordering::Relaxed);
    }

    pub fn store(&self, snap: MeterSnapshot) {
        let low = u64::from_le_bytes([
            snap.left,
            snap.right,
            snap.bands[0],
            snap.bands[1],
            snap.bands[2],
            snap.bands[3],
            snap.bands[4],
            snap.bands[5],
        ]);
        let high = u64::from_le_bytes([snap.bands[6], snap.bands[7], 0, 0, 0, 0, 0, 0]);
        self.lr_low.store(low, Ordering::Relaxed);
        self.high.store(high, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MeterSnapshot {
        let low = self.lr_low.load(Ordering::Relaxed).to_le_bytes();
        let high = self.high.load(Ordering::Relaxed).to_le_bytes();
        MeterSnapshot {
            left: low[0],
            right: low[1],
            bands: [
                low[2], low[3], low[4], low[5], low[6], low[7], high[0], high[1],
            ],
        }
    }
}

/// Track transition observed on the audio output since the previous `poll`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SinkEvent {
    None,
    /// Playback moved gaplessly to the track previously handed to `queue_next`.
    Advanced,
    /// The current track ended with nothing queued behind it.
    Ended,
}

/// Opaque ready-to-play audio handle. Dropping it before handing it to
/// `AudioSink` cancels any underlying download stream automatically.
pub(crate) struct TrackHandle {
    pub song_id: String,
    payload: TrackPayload,
}

enum TrackPayload {
    Rodio(DecodedTrack),
    #[cfg(test)]
    Fake,
}

struct PcmSourceAdapter(Box<dyn PcmSource>);

impl Iterator for PcmSourceAdapter {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next_sample()
    }
}

impl Source for PcmSourceAdapter {
    fn current_span_len(&self) -> Option<usize> {
        self.0.current_span_len()
    }

    fn channels(&self) -> ChannelCount {
        ChannelCount::new(self.0.channels()).unwrap_or(ChannelCount::MIN)
    }

    fn sample_rate(&self) -> SampleRate {
        SampleRate::new(self.0.sample_rate()).unwrap_or(SampleRate::MIN)
    }

    fn total_duration(&self) -> Option<Duration> {
        self.0.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> std::result::Result<(), SeekError> {
        self.0
            .try_seek(pos)
            .map_err(|msg| SeekError::Other(Arc::new(std::io::Error::other(msg))))
    }
}

struct DecodedTrack {
    source: Option<Box<dyn Source + Send>>,
    control: Option<Arc<dyn StreamControl>>,
}

impl Drop for DecodedTrack {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            control.cancel();
        }
    }
}

struct CancelOnDrop(Option<Arc<dyn StreamControl>>);

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(ctrl) = self.0.take() {
            ctrl.cancel();
        }
    }
}

type RodioParts = (Box<dyn Source + Send>, Option<Arc<dyn StreamControl>>);

impl TrackHandle {
    pub(crate) async fn load_song(backend: &dyn MusicBackend, song: Song) -> Result<Self> {
        let source = backend.open_song(&song).await?;
        Self::from_audio_source(song.id, source).await
    }

    pub(crate) async fn load_station(backend: &dyn MusicBackend, station: Station) -> Result<Self> {
        let source = backend.open_station(&station).await?;
        Self::from_audio_source(station.id, source).await
    }

    pub(crate) async fn from_audio_source(song_id: String, source: AudioSource) -> Result<Self> {
        match source {
            AudioSource::Http {
                response,
                suffix,
                mime,
                live,
            } => {
                let (reader, handle) = if live {
                    stream::spawn_live(response)
                } else {
                    stream::spawn(response)
                };
                let byte_len = reader.byte_len();
                let control: Arc<dyn StreamControl> = Arc::new(handle);
                let mut cancel_guard = CancelOnDrop(Some(Arc::clone(&control)));
                // Probing reads the file header, which may wait on the network.
                let decoder = tokio::task::spawn_blocking(move || {
                    decoder_for(reader, byte_len, suffix.as_deref(), mime.as_deref())
                })
                .await?;
                match decoder {
                    Ok(decoder) => {
                        cancel_guard.disarm();
                        Ok(Self {
                            song_id,
                            payload: TrackPayload::Rodio(DecodedTrack {
                                source: Some(Box::new(decoder)),
                                control: Some(control),
                            }),
                        })
                    }
                    Err(e) => Err(anyhow!(e).context("couldn't decode audio")),
                }
            }
            AudioSource::File { path, suffix, mime } => {
                let decoder = tokio::task::spawn_blocking(move || -> Result<Box<dyn Source + Send>> {
                    let file = std::fs::File::open(&path)
                        .with_context(|| format!("couldn't open audio file {}", path.display()))?;
                    let byte_len = file.metadata().ok().map(|m| m.len());
                    let ext = suffix.or_else(|| {
                        path.extension()
                            .and_then(|e| e.to_str())
                            .map(str::to_owned)
                    });
                    let reader = BufReader::new(file);
                    let decoder = decoder_for(reader, byte_len, ext.as_deref(), mime.as_deref())
                        .map_err(|e| anyhow!(e).context("couldn't decode audio"))?;
                    Ok(Box::new(decoder))
                })
                .await??;
                Ok(Self {
                    song_id,
                    payload: TrackPayload::Rodio(DecodedTrack {
                        source: Some(decoder),
                        control: None,
                    }),
                })
            }
            AudioSource::Pcm { source, control } => Ok(Self {
                song_id,
                payload: TrackPayload::Rodio(DecodedTrack {
                    source: Some(Box::new(PcmSourceAdapter(source))),
                    control,
                }),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn fake(song_id: impl Into<String>) -> Self {
        Self {
            song_id: song_id.into(),
            payload: TrackPayload::Fake,
        }
    }

    fn into_rodio(self) -> Option<RodioParts> {
        match self.payload {
            TrackPayload::Rodio(mut decoded) => {
                Some((decoded.source.take()?, decoded.control.take()))
            }
            #[cfg(test)]
            TrackPayload::Fake => None,
        }
    }
}

fn decoder_for<R: Read + Seek + Send + Sync + 'static>(
    reader: R,
    byte_len: Option<u64>,
    suffix: Option<&str>,
    mime: Option<&str>,
) -> Result<Decoder<R>, rodio::decoder::DecoderError> {
    let mut builder = Decoder::builder().with_data(reader).with_gapless(true);
    if let Some(len) = byte_len {
        builder = builder.with_byte_len(len);
    }
    if let Some(suffix) = suffix {
        builder = builder.with_hint(suffix);
    }
    if let Some(mime) = mime {
        builder = builder.with_mime_type(mime);
    }
    builder.build()
}

/// Internal seam over audio hardware (production: `RodioSink`; tests: `FakeAudioSink`).
pub(crate) trait AudioSink: Send {
    fn play(&mut self, track: TrackHandle);
    fn queue_next(&mut self, track: TrackHandle);
    fn cancel_queued(&mut self);
    fn skip_to_queued(&mut self);
    fn pause(&mut self);
    fn resume(&mut self);
    fn stop(&mut self);
    fn seek_to(&mut self, pos: Duration) -> Result<()>;
    fn set_volume(&mut self, gain: f32);
    fn position(&self) -> Duration;
    fn live_title(&self) -> Option<String>;
    fn poll(&mut self) -> SinkEvent;
    fn meter(&self) -> MeterSnapshot {
        MeterSnapshot::default()
    }
}

const RING_MIN_SAMPLES: usize = 16_384;
const RING_MAX_SAMPLES: usize = 131_072;
/// Samples decoded per batch before publishing to the lock-free ring buffer.
const DECODE_CHUNK_SAMPLES: usize = 1024;
/// Fallback park timeout so a missed unpark can never stall decoding or exit.
const DECODE_PARK_TIMEOUT: Duration = Duration::from_millis(5);

fn ring_capacity(sample_rate: SampleRate, channels: ChannelCount) -> usize {
    let target = (sample_rate.get() as usize)
        .saturating_mul(channels.get() as usize)
        .saturating_mul(2)
        / 5;
    target.clamp(RING_MIN_SAMPLES, RING_MAX_SAMPLES)
}

/// Lock-free coordination between the `velplay-decode` producer thread and
/// `BufferedSource` on the real-time audio callback thread.
struct DecodeControl {
    cancelled: Arc<AtomicBool>,
    closed: AtomicBool,
    eof: AtomicBool,
    exited: AtomicBool,
    producer_parked: AtomicBool,
    seek_target_ns: AtomicU64,
    seek_req_gen: AtomicU64,
    seek_paused_gen: AtomicU64,
    seek_drained_gen: AtomicU64,
    seek_ack_gen: AtomicU64,
}

impl DecodeControl {
    fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            cancelled,
            closed: AtomicBool::new(false),
            eof: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            producer_parked: AtomicBool::new(false),
            seek_target_ns: AtomicU64::new(0),
            seek_req_gen: AtomicU64::new(0),
            seek_paused_gen: AtomicU64::new(0),
            seek_drained_gen: AtomicU64::new(0),
            seek_ack_gen: AtomicU64::new(0),
        }
    }

    fn is_stopped(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.cancelled.load(Ordering::Acquire)
    }
}

/// Log-spaced 1-pole low-pass cutoffs (Hz) splitting mono audio into 8 bands
/// from sub-bass (< 60 Hz) through air (> 12 kHz).
const BAND_CUTOFFS_HZ: [f32; 7] = [60.0, 160.0, 400.0, 1000.0, 2400.0, 5500.0, 12_000.0];
/// Per-band gain compensation for 1-pole crossover difference width and pink-noise rolloff.
const BAND_GAINS: [f32; 8] = [1.0, 1.4, 1.6, 1.8, 2.0, 2.3, 2.6, 2.8];

#[inline]
fn to_meter_u8(peak: f32) -> u8 {
    let clamped = peak.clamp(0.0, 1.0);
    if clamped == 0.0 {
        0
    } else {
        (clamped.powf(0.55) * 255.0).round() as u8
    }
}

/// Real-time per-sample peak & 8-band 1-pole IIR analyzer owned by `BufferedSource`.
struct MeterTap {
    meter: Arc<AudioMeter>,
    channels: u16,
    update_frames: u32,
    frame_count: u32,
    channel_idx: u16,
    cur_l: f32,
    cur_r: f32,
    peak_l: f32,
    peak_r: f32,
    alphas: [f32; 7],
    lp: [f32; 7],
    band_peaks: [f32; 8],
    has_played: bool,
}

impl MeterTap {
    fn new(meter: Arc<AudioMeter>, sample_rate: SampleRate, channels: ChannelCount) -> Self {
        let sr = sample_rate.get().max(1) as f32;
        let mut alphas = [0.0f32; 7];
        for (dst, &fc) in alphas.iter_mut().zip(&BAND_CUTOFFS_HZ) {
            *dst = (1.0 - (-std::f32::consts::TAU * fc / sr).exp()).clamp(0.0001, 0.99);
        }
        Self {
            meter,
            channels: channels.get().max(1),
            update_frames: (sample_rate.get() / 40).max(256),
            frame_count: 0,
            channel_idx: 0,
            cur_l: 0.0,
            cur_r: 0.0,
            peak_l: 0.0,
            peak_r: 0.0,
            alphas,
            lp: [0.0; 7],
            band_peaks: [0.0; 8],
            has_played: false,
        }
    }

    #[inline]
    fn push_sample(&mut self, raw: Sample) {
        let s = if raw.is_finite() { raw } else { 0.0 };
        self.has_played = true;
        if self.channels <= 1 {
            self.push_frame(s, s);
            return;
        }
        match self.channel_idx {
            0 => self.cur_l = s,
            1 => self.cur_r = s,
            _ => {}
        }
        self.channel_idx += 1;
        if self.channel_idx >= self.channels {
            self.channel_idx = 0;
            self.push_frame(self.cur_l, self.cur_r);
        }
    }

    #[inline]
    fn push_frame(&mut self, l: f32, r: f32) {
        let al = l.abs();
        let ar = r.abs();
        if al > self.peak_l {
            self.peak_l = al;
        }
        if ar > self.peak_r {
            self.peak_r = ar;
        }

        let m = 0.5 * (l + r);
        for i in 0..7 {
            self.lp[i] += self.alphas[i] * (m - self.lp[i]);
        }

        let vals = [
            self.lp[0].abs(),
            (self.lp[1] - self.lp[0]).abs(),
            (self.lp[2] - self.lp[1]).abs(),
            (self.lp[3] - self.lp[2]).abs(),
            (self.lp[4] - self.lp[3]).abs(),
            (self.lp[5] - self.lp[4]).abs(),
            (self.lp[6] - self.lp[5]).abs(),
            (m - self.lp[6]).abs(),
        ];
        for (peak, val) in self.band_peaks.iter_mut().zip(vals) {
            if val > *peak {
                *peak = val;
            }
        }

        self.frame_count += 1;
        if self.frame_count >= self.update_frames {
            self.flush();
        }
    }

    fn flush(&mut self) {
        let left = to_meter_u8(self.peak_l);
        let right = to_meter_u8(self.peak_r);
        let mut bands = [0u8; 8];
        for (dst, (&peak, &gain)) in bands
            .iter_mut()
            .zip(self.band_peaks.iter().zip(&BAND_GAINS))
        {
            *dst = to_meter_u8(peak * gain);
        }
        self.meter.store(MeterSnapshot { left, right, bands });
        self.frame_count = 0;
        self.peak_l = 0.0;
        self.peak_r = 0.0;
        self.band_peaks = [0.0; 8];
        for v in &mut self.lp {
            if v.abs() < 1e-12 {
                *v = 0.0;
            }
        }
    }

    fn clear(&mut self) {
        self.frame_count = 0;
        self.channel_idx = 0;
        self.peak_l = 0.0;
        self.peak_r = 0.0;
        self.lp = [0.0; 7];
        self.band_peaks = [0.0; 8];
        if self.has_played {
            self.meter.clear();
        }
    }
}

/// Decodes audio on a dedicated `velplay-decode` thread into a bounded lock-free
/// `rtrb` SPSC ring buffer so the real-time audio callback (`next`) and `try_seek`
/// never lock a mutex, block on a condvar, or touch `StreamReader` / Symphonia.
struct BufferedSource {
    consumer: rtrb::Consumer<Sample>,
    capacity: usize,
    channels: ChannelCount,
    sample_rate: SampleRate,
    total_duration: Option<Duration>,
    control: Arc<DecodeControl>,
    decoder_thread: std::thread::Thread,
    seek_gen: u64,
    drained_seek_gen: u64,
    meter: MeterTap,
}

impl BufferedSource {
    fn try_new<S: Source + Send + 'static>(
        source: S,
        cancelled: Arc<AtomicBool>,
        meter: Arc<AudioMeter>,
    ) -> std::io::Result<Self> {
        let channels = source.channels();
        let sample_rate = source.sample_rate();
        let total_duration = source.total_duration();
        let capacity = ring_capacity(sample_rate, channels);
        let (producer, consumer) = rtrb::RingBuffer::new(capacity);
        let control = Arc::new(DecodeControl::new(cancelled));
        let worker_control = Arc::clone(&control);
        let handle = std::thread::Builder::new()
            .name("velplay-decode".into())
            .spawn(move || decode_loop(source, producer, worker_control))?;
        let decoder_thread = handle.thread().clone();
        Ok(Self {
            consumer,
            capacity,
            channels,
            sample_rate,
            total_duration,
            control,
            decoder_thread,
            seek_gen: 0,
            drained_seek_gen: 0,
            meter: MeterTap::new(meter, sample_rate, channels),
        })
    }

    #[cfg(test)]
    fn new<S: Source + Send + 'static>(
        source: S,
        cancelled: Arc<AtomicBool>,
        meter: Arc<AudioMeter>,
    ) -> Self {
        Self::try_new(source, cancelled, meter).expect("failed to spawn velplay-decode thread")
    }

    fn decoder_thread(&self) -> std::thread::Thread {
        self.decoder_thread.clone()
    }

    fn wake_decoder(&self) {
        if self.control.producer_parked.swap(false, Ordering::AcqRel) {
            self.decoder_thread.unpark();
        }
    }

    fn drain_consumer(&mut self) {
        loop {
            let avail = self.consumer.slots();
            if avail == 0 {
                break;
            }
            match self.consumer.read_chunk(avail) {
                Ok(chunk) => chunk.commit_all(),
                Err(_) => break,
            }
        }
    }
}

impl Drop for BufferedSource {
    fn drop(&mut self) {
        self.meter.clear();
        self.control.closed.store(true, Ordering::Release);
        self.decoder_thread.unpark();
    }
}

impl Iterator for BufferedSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.control.cancelled.load(Ordering::Acquire) {
            self.meter.clear();
            self.control.closed.store(true, Ordering::Release);
            self.decoder_thread.unpark();
            return None;
        }

        // While an async seek is in flight, drain stale pre-seek samples once
        // the decoder has paused producing and emit silence without blocking.
        if self.control.seek_ack_gen.load(Ordering::Acquire) < self.seek_gen {
            if self.control.seek_paused_gen.load(Ordering::Acquire) == self.seek_gen
                && self.drained_seek_gen < self.seek_gen
            {
                self.drain_consumer();
                self.drained_seek_gen = self.seek_gen;
                self.control
                    .seek_drained_gen
                    .store(self.seek_gen, Ordering::Release);
                self.decoder_thread.unpark();
            }
            if self.control.exited.load(Ordering::Acquire) {
                self.meter.clear();
                return None;
            }
            self.meter.push_sample(0.0);
            return Some(0.0);
        }

        match self.consumer.pop() {
            Ok(sample) => {
                if self.consumer.slots() <= self.capacity / 2
                    && self.control.producer_parked.load(Ordering::Relaxed)
                {
                    self.wake_decoder();
                }
                self.meter.push_sample(sample);
                Some(sample)
            }
            Err(_) => {
                if self.control.eof.load(Ordering::Acquire)
                    || self.control.exited.load(Ordering::Acquire)
                {
                    if let Ok(sample) = self.consumer.pop() {
                        self.meter.push_sample(sample);
                        return Some(sample);
                    }
                    self.meter.clear();
                    self.control.closed.store(true, Ordering::Release);
                    self.decoder_thread.unpark();
                    None
                } else {
                    self.wake_decoder();
                    self.meter.push_sample(0.0);
                    Some(0.0)
                }
            }
        }
    }
}

impl Source for BufferedSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.seek_gen += 1;
        let ns = pos.as_nanos().min(u64::MAX as u128) as u64;
        self.control.seek_target_ns.store(ns, Ordering::Relaxed);
        self.control
            .seek_req_gen
            .store(self.seek_gen, Ordering::Release);
        self.decoder_thread.unpark();
        Ok(())
    }
}

fn decode_loop<S: Source + Send + 'static>(
    mut source: S,
    mut producer: rtrb::Producer<Sample>,
    control: Arc<DecodeControl>,
) {
    let mut handled_seek_gen = 0u64;
    let mut staging = [0.0 as Sample; DECODE_CHUNK_SAMPLES];

    'outer: loop {
        if control.is_stopped() || producer.is_abandoned() {
            break;
        }

        // Handle any pending asynchronous seek completely off the RT/UI thread.
        let req_gen = control.seek_req_gen.load(Ordering::Acquire);
        if req_gen != handled_seek_gen {
            control.eof.store(false, Ordering::Release);
            control.seek_paused_gen.store(req_gen, Ordering::Release);
            let target = Duration::from_nanos(control.seek_target_ns.load(Ordering::Acquire));
            let _ = source.try_seek(target);

            // Wait for the consumer to drain any pre-seek samples so zero stale
            // samples can follow the seek boundary.
            while control.seek_drained_gen.load(Ordering::Acquire) < req_gen {
                if control.is_stopped() || producer.is_abandoned() {
                    break 'outer;
                }
                if control.seek_req_gen.load(Ordering::Acquire) != req_gen {
                    continue 'outer;
                }
                control.producer_parked.store(true, Ordering::Release);
                if control.seek_drained_gen.load(Ordering::Acquire) < req_gen
                    && !control.is_stopped()
                    && !producer.is_abandoned()
                    && control.seek_req_gen.load(Ordering::Acquire) == req_gen
                {
                    std::thread::park_timeout(DECODE_PARK_TIMEOUT);
                }
                control.producer_parked.store(false, Ordering::Release);
            }

            if control.seek_req_gen.load(Ordering::Acquire) != req_gen {
                continue;
            }
            handled_seek_gen = req_gen;
            control.seek_ack_gen.store(req_gen, Ordering::Release);
        }

        let free = producer.slots();
        if free == 0 {
            control.producer_parked.store(true, Ordering::Release);
            if producer.slots() == 0
                && !control.is_stopped()
                && !producer.is_abandoned()
                && control.seek_req_gen.load(Ordering::Acquire) == handled_seek_gen
            {
                std::thread::park_timeout(DECODE_PARK_TIMEOUT);
            }
            control.producer_parked.store(false, Ordering::Release);
            continue;
        }

        let want = free.min(DECODE_CHUNK_SAMPLES);
        let mut count = 0usize;
        let mut hit_eof = false;
        while count < want {
            if control.is_stopped()
                || control.seek_req_gen.load(Ordering::Acquire) != handled_seek_gen
            {
                break;
            }
            match source.next() {
                Some(sample) => {
                    staging[count] = sample;
                    count += 1;
                }
                None => {
                    hit_eof = true;
                    break;
                }
            }
        }

        if control.is_stopped() || producer.is_abandoned() {
            break;
        }
        if control.seek_req_gen.load(Ordering::Acquire) != handled_seek_gen {
            // Discard samples decoded before a seek arrived mid-chunk.
            continue;
        }
        if count > 0 {
            let _ = producer.push_entire_slice(&staging[..count]);
        }

        if hit_eof {
            control.eof.store(true, Ordering::Release);
            // Keep the decoder alive while the consumer drains buffered tail
            // samples so a seek before track end can still succeed.
            loop {
                if control.is_stopped() || producer.is_abandoned() {
                    break 'outer;
                }
                if control.seek_req_gen.load(Ordering::Acquire) != handled_seek_gen {
                    continue 'outer;
                }
                control.producer_parked.store(true, Ordering::Release);
                if !control.is_stopped()
                    && !producer.is_abandoned()
                    && control.seek_req_gen.load(Ordering::Acquire) == handled_seek_gen
                {
                    std::thread::park_timeout(DECODE_PARK_TIMEOUT);
                }
                control.producer_parked.store(false, Ordering::Release);
            }
        }
    }

    control.eof.store(true, Ordering::Release);
    control.exited.store(true, Ordering::Release);
}

/// Wraps a rodio source with atomic cancellation (so invalidated queued tracks
/// yield zero samples without interrupting current playback) and start tracking.
struct TrackedSource<S> {
    inner: S,
    cancelled: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
    started_local: bool,
    /// Counts down between atomic `cancelled` polls to avoid a load every sample.
    check_in: u16,
}

const CANCEL_POLL_STRIDE: u16 = 256;

impl<S: Source> Iterator for TrackedSource<S> {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.check_in == 0 {
            if self.cancelled.load(Ordering::Acquire) {
                return None;
            }
            self.check_in = CANCEL_POLL_STRIDE;
        }
        self.check_in -= 1;
        if !self.started_local {
            self.started_local = true;
            self.started.store(true, Ordering::Release);
        }
        self.inner.next()
    }
}

impl<S: Source> Source for TrackedSource<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }

    fn channels(&self) -> ChannelCount {
        self.inner.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(pos)
    }
}

struct ActiveTrack {
    control: Option<Arc<dyn StreamControl>>,
    cancelled: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
    decoder_thread: std::thread::Thread,
}

impl ActiveTrack {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(control) = &self.control {
            control.cancel();
        }
        self.decoder_thread.unpark();
    }
}

struct OpenDevice {
    // Playback stops when the device sink is dropped, so it lives here.
    _device: MixerDeviceSink,
    out: Output,
}

pub(crate) struct RodioSink {
    /// Opened lazily on first playback and dropped on `stop()` so PipeWire/ALSA
    /// can auto-suspend when stopped or idle-paused.
    active: Option<OpenDevice>,
    volume: f32,
    current: Option<ActiveTrack>,
    queued: Option<ActiveTrack>,
    /// Cancelled tracks still sitting in rodio's queue ahead of `queued`, so
    /// `skip_to_queued` knows how many tombstones to skip past.
    tombstones: usize,
    meter: Arc<AudioMeter>,
}

impl RodioSink {
    pub(crate) fn open(initial_volume: f32) -> Result<Self> {
        Ok(Self {
            active: None,
            volume: initial_volume.clamp(0.0, 1.0),
            current: None,
            queued: None,
            tombstones: 0,
            meter: Arc::new(AudioMeter::new()),
        })
    }

    fn ensure_device(&mut self) -> Option<&OpenDevice> {
        if self.active.is_none() {
            let mut device = DeviceSinkBuilder::open_default_sink()
                .context("couldn't open the audio device")
                .ok()?;
            device.log_on_drop(false);
            let out = Output::connect_new(device.mixer());
            out.set_volume(self.volume);
            self.active = Some(OpenDevice {
                _device: device,
                out,
            });
        }
        self.active.as_ref()
    }

    fn append_tracked(&mut self, track: TrackHandle) -> Option<ActiveTrack> {
        let meter = Arc::clone(&self.meter);
        let dev = self.ensure_device()?;
        let (source, control) = track.into_rodio()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicBool::new(false));
        let buffered = BufferedSource::try_new(source, Arc::clone(&cancelled), meter).ok()?;
        let decoder_thread = buffered.decoder_thread();
        dev.out.append(TrackedSource {
            inner: buffered,
            cancelled: Arc::clone(&cancelled),
            started: Arc::clone(&started),
            started_local: false,
            check_in: 0,
        });
        Some(ActiveTrack {
            control,
            cancelled,
            started,
            decoder_thread,
        })
    }

    fn halt(&mut self, release_device: bool) {
        self.meter.clear();
        if let Some(cur) = self.current.take() {
            cur.cancel();
        }
        if let Some(q) = self.queued.take() {
            q.cancel();
        }
        self.tombstones = 0;
        if release_device {
            // Dropping `OpenDevice` closes the cpal stream immediately,
            // freeing audio threads and allowing PipeWire/ALSA to suspend.
            self.active = None;
        } else if let Some(dev) = &self.active {
            dev.out.clear();
        }
    }
}

impl AudioSink for RodioSink {
    fn play(&mut self, track: TrackHandle) {
        self.halt(false);
        self.current = self.append_tracked(track);
        if let Some(dev) = &self.active {
            dev.out.play();
        }
    }

    fn queue_next(&mut self, track: TrackHandle) {
        self.cancel_queued();
        self.queued = self.append_tracked(track);
    }

    fn cancel_queued(&mut self) {
        if let Some(q) = self.queued.take() {
            q.cancel();
            self.tombstones += 1;
        }
    }

    fn skip_to_queued(&mut self) {
        self.meter.clear();
        if let Some(cur) = self.current.take() {
            cur.cancel();
        }
        let skips = 1 + self.tombstones;
        self.tombstones = 0;
        self.current = self.queued.take();
        if let Some(dev) = &self.active {
            for _ in 0..skips {
                dev.out.skip_one();
            }
            dev.out.play();
        }
    }

    fn pause(&mut self) {
        self.meter.clear();
        if let Some(dev) = &self.active {
            dev.out.pause();
        }
    }

    fn resume(&mut self) {
        if let Some(dev) = &self.active {
            dev.out.play();
        }
    }

    fn stop(&mut self) {
        self.halt(true);
    }

    fn seek_to(&mut self, pos: Duration) -> Result<()> {
        let Some(dev) = &self.active else {
            return Ok(());
        };
        dev.out
            .try_seek(pos)
            .map_err(|e| anyhow!("seek failed: {e:?}"))
    }

    fn set_volume(&mut self, gain: f32) {
        self.volume = gain.clamp(0.0, 1.0);
        if let Some(dev) = &self.active {
            dev.out.set_volume(self.volume);
        }
    }

    fn position(&self) -> Duration {
        self.active.as_ref().map_or(Duration::ZERO, |d| d.out.get_pos())
    }

    fn live_title(&self) -> Option<String> {
        self.current
            .as_ref()?
            .control
            .as_ref()?
            .live_title()
            .filter(|t| !t.is_empty())
    }

    fn poll(&mut self) -> SinkEvent {
        if let Some(q) = &self.queued
            && q.started.load(Ordering::Acquire)
        {
            if let Some(old) = self.current.take() {
                old.cancel();
            }
            self.tombstones = 0;
            self.current = self.queued.take();
            return SinkEvent::Advanced;
        }
        if self.active.as_ref().is_none_or(|d| d.out.empty()) {
            if let Some(q) = self.queued.take() {
                if let Some(old) = self.current.take() {
                    old.cancel();
                }
                self.tombstones = 0;
                self.current = Some(q);
                return SinkEvent::Advanced;
            }
            if self.current.take().is_some() {
                self.tombstones = 0;
                self.meter.clear();
                return SinkEvent::Ended;
            }
        }
        SinkEvent::None
    }

    fn meter(&self) -> MeterSnapshot {
        if self
            .active
            .as_ref()
            .is_none_or(|d| d.out.is_paused() || d.out.empty())
        {
            return MeterSnapshot::default();
        }
        self.meter.snapshot()
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub(crate) struct FakeAudioState {
        pub current: Option<String>,
        pub queued: Option<String>,
        pub paused: bool,
        pub position: Duration,
        pub volume: f32,
        pub live_title: Option<String>,
        pub cancelled_queued: Vec<String>,
        pub pending_event: Option<SinkEvent>,
        pub seek_error: Option<String>,
    }

    #[derive(Clone, Default)]
    pub(crate) struct FakeAudio {
        pub state: Arc<Mutex<FakeAudioState>>,
    }

    impl FakeAudio {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        pub(crate) fn set_position(&self, pos: Duration) {
            self.state.lock().unwrap().position = pos;
        }

        pub(crate) fn position(&self) -> Duration {
            self.state.lock().unwrap().position
        }

        pub(crate) fn volume(&self) -> f32 {
            self.state.lock().unwrap().volume
        }

        pub(crate) fn current_id(&self) -> Option<String> {
            self.state.lock().unwrap().current.clone()
        }

        pub(crate) fn queued_id(&self) -> Option<String> {
            self.state.lock().unwrap().queued.clone()
        }

        pub(crate) fn cancelled_queued(&self) -> Vec<String> {
            self.state.lock().unwrap().cancelled_queued.clone()
        }

        pub(crate) fn finish_current(&self) {
            let mut s = self.state.lock().unwrap();
            if let Some(next) = s.queued.take() {
                s.current = Some(next);
                s.position = Duration::ZERO;
                s.pending_event = Some(SinkEvent::Advanced);
            } else {
                s.current = None;
                s.position = Duration::ZERO;
                s.pending_event = Some(SinkEvent::Ended);
            }
        }
    }

    impl AudioSink for FakeAudio {
        fn play(&mut self, track: TrackHandle) {
            let mut s = self.state.lock().unwrap();
            s.current = Some(track.song_id);
            s.queued = None;
            s.paused = false;
            s.position = Duration::ZERO;
            s.pending_event = None;
        }

        fn queue_next(&mut self, track: TrackHandle) {
            self.state.lock().unwrap().queued = Some(track.song_id);
        }

        fn cancel_queued(&mut self) {
            let mut s = self.state.lock().unwrap();
            if let Some(id) = s.queued.take() {
                s.cancelled_queued.push(id);
            }
        }

        fn skip_to_queued(&mut self) {
            let mut s = self.state.lock().unwrap();
            s.current = s.queued.take();
            s.paused = false;
            s.position = Duration::ZERO;
            s.pending_event = None;
        }

        fn pause(&mut self) {
            self.state.lock().unwrap().paused = true;
        }

        fn resume(&mut self) {
            self.state.lock().unwrap().paused = false;
        }

        fn stop(&mut self) {
            let mut s = self.state.lock().unwrap();
            s.current = None;
            s.queued = None;
            s.paused = false;
            s.position = Duration::ZERO;
            s.pending_event = None;
        }

        fn seek_to(&mut self, pos: Duration) -> Result<()> {
            let mut s = self.state.lock().unwrap();
            if let Some(err) = &s.seek_error {
                return Err(anyhow!("{err}"));
            }
            s.position = pos;
            Ok(())
        }

        fn set_volume(&mut self, gain: f32) {
            self.state.lock().unwrap().volume = gain.clamp(0.0, 1.0);
        }

        fn position(&self) -> Duration {
            self.state.lock().unwrap().position
        }

        fn live_title(&self) -> Option<String> {
            self.state.lock().unwrap().live_title.clone()
        }

        fn poll(&mut self) -> SinkEvent {
            self.state
                .lock()
                .unwrap()
                .pending_event
                .take()
                .unwrap_or(SinkEvent::None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    /// One second of 16-bit mono silence at 44.1 kHz, as a WAV file.
    fn wav() -> Vec<u8> {
        let samples = 44_100u32;
        let data_len = samples * 2;
        let mut w = Vec::new();
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + data_len).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes()); // PCM
        w.extend_from_slice(&1u16.to_le_bytes()); // mono
        w.extend_from_slice(&44_100u32.to_le_bytes());
        w.extend_from_slice(&(44_100u32 * 2).to_le_bytes());
        w.extend_from_slice(&2u16.to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&data_len.to_le_bytes());
        w.resize(w.len() + data_len as usize, 0);
        w
    }

    /// Serves `body` once, stalling for `stall` after the first 16 KiB.
    fn serve_slowly(body: Vec<u8>, stall: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/song", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = [0u8; 1024];
            let _ = sock.read(&mut req);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).unwrap();
            sock.write_all(&body[..16 * 1024]).unwrap();
            sock.flush().unwrap();
            std::thread::sleep(stall);
            let _ = sock.write_all(&body[16 * 1024..]);
        });
        url
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn decodes_before_the_download_finishes() {
        let url = serve_slowly(wav(), Duration::from_secs(3));
        let started = Instant::now();
        let resp = reqwest::get(url).await.unwrap();
        let (reader, handle) = stream::spawn(resp);

        let first_audio = tokio::task::spawn_blocking(move || {
            let byte_len = reader.byte_len();
            let decoder = decoder_for(reader, byte_len, Some("wav"), None).unwrap();
            // 4096 samples is well inside the first 16 KiB.
            assert_eq!(decoder.take(4096).count(), 4096);
            started.elapsed()
        })
        .await
        .unwrap();

        assert!(
            first_audio < Duration::from_secs(1),
            "waited {first_audio:?}"
        );
        assert!(
            handle.progress().unwrap() < 1.0,
            "download should still be in progress"
        );
        handle.cancel();
    }

    struct MockPcmSource {
        samples: Vec<Sample>,
        pos: usize,
        channels: ChannelCount,
        sample_rate: SampleRate,
        seek_delay: Duration,
        decoder_thread_name: Arc<std::sync::Mutex<Option<String>>>,
        seek_calls: Arc<std::sync::Mutex<Vec<Duration>>>,
    }

    impl MockPcmSource {
        fn new(samples: Vec<Sample>, sample_rate: u32, channels: u16) -> Self {
            Self {
                samples,
                pos: 0,
                channels: std::num::NonZero::new(channels).unwrap(),
                sample_rate: std::num::NonZero::new(sample_rate).unwrap(),
                seek_delay: Duration::ZERO,
                decoder_thread_name: Arc::new(std::sync::Mutex::new(None)),
                seek_calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
    }

    impl Iterator for MockPcmSource {
        type Item = Sample;

        fn next(&mut self) -> Option<Self::Item> {
            let mut name = self.decoder_thread_name.lock().unwrap();
            if name.is_none() {
                *name = std::thread::current().name().map(str::to_owned);
            }
            drop(name);
            let sample = *self.samples.get(self.pos)?;
            self.pos += 1;
            Some(sample)
        }
    }

    impl Source for MockPcmSource {
        fn current_span_len(&self) -> Option<usize> {
            None
        }

        fn channels(&self) -> ChannelCount {
            self.channels
        }

        fn sample_rate(&self) -> SampleRate {
            self.sample_rate
        }

        fn total_duration(&self) -> Option<Duration> {
            let frames = self.samples.len() as u64 / self.channels.get() as u64;
            Some(Duration::from_secs_f64(
                frames as f64 / self.sample_rate.get() as f64,
            ))
        }

        fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
            if !self.seek_delay.is_zero() {
                std::thread::sleep(self.seek_delay);
            }
            self.seek_calls.lock().unwrap().push(pos);
            let frame = (pos.as_secs_f64() * self.sample_rate.get() as f64).round() as usize;
            let idx = frame.saturating_mul(self.channels.get() as usize);
            self.pos = idx.min(self.samples.len());
            Ok(())
        }
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        pred()
    }

    #[test]
    fn buffered_source_decodes_on_dedicated_thread_and_plays_to_eof() {
        // Larger than one ring capacity so producer has to park and wake across refills.
        let total = 40_000usize;
        let expected: Vec<Sample> = (0..total).map(|i| ((i % 97) + 1) as Sample / 100.0).collect();
        let src = MockPcmSource::new(expected.clone(), 44_100, 1);
        let thread_name = Arc::clone(&src.decoder_thread_name);
        let cancelled = Arc::new(AtomicBool::new(false));

        let buffered = BufferedSource::new(src, cancelled, Arc::new(AudioMeter::new()));
        let control = Arc::clone(&buffered.control);
        assert_eq!(buffered.capacity, 17_640);

        // Wait for the initial prefill before draining.
        assert!(wait_until(Duration::from_secs(1), || buffered.consumer.slots() > 0));
        assert_eq!(
            thread_name.lock().unwrap().as_deref(),
            Some("velplay-decode")
        );

        let mut got = Vec::with_capacity(total);
        let deadline = Instant::now() + Duration::from_secs(2);
        for sample in buffered {
            if sample != 0.0 {
                got.push(sample);
            } else {
                // Allow brief refill without busy-spinning endlessly in CI.
                std::thread::yield_now();
            }
            assert!(Instant::now() < deadline, "timed out after {} samples", got.len());
        }
        assert_eq!(got, expected);
        assert!(
            wait_until(Duration::from_secs(1), || control.exited.load(Ordering::Acquire)),
            "decoder thread must exit cleanly after EOF"
        );
    }

    #[test]
    fn buffered_source_async_seek_does_not_block_and_drops_stale_samples() {
        let sample_rate = 10_000u32;
        let mut samples = vec![0.25 as Sample; 20_000];
        samples.extend(std::iter::repeat_n(0.75 as Sample, 20_000));
        let mut src = MockPcmSource::new(samples, sample_rate, 1);
        src.seek_delay = Duration::from_millis(80);
        let seek_calls = Arc::clone(&src.seek_calls);
        let cancelled = Arc::new(AtomicBool::new(false));

        let mut buffered = BufferedSource::new(src, cancelled, Arc::new(AudioMeter::new()));
        let control = Arc::clone(&buffered.control);

        // Let the ring buffer fill with pre-seek 0.25 samples.
        assert!(wait_until(Duration::from_secs(1), || {
            buffered.consumer.slots() >= 4096
        }));
        assert_eq!(buffered.next(), Some(0.25));

        // Seeking into the 0.75 region must return immediately (never block on 80ms seek_delay).
        let seek_started = Instant::now();
        buffered.try_seek(Duration::from_secs(2)).unwrap();
        assert!(
            seek_started.elapsed() < Duration::from_millis(20),
            "try_seek blocked caller for {:?}",
            seek_started.elapsed()
        );

        // Pull samples until post-seek data arrives: during the seek we must ONLY
        // see silence (0.0), NEVER stale 0.25 pre-seek samples, then 0.75 samples.
        let mut saw_silence = false;
        let mut saw_post_seek = 0usize;
        let deadline = Instant::now() + Duration::from_secs(2);
        while saw_post_seek < 256 && Instant::now() < deadline {
            match buffered.next() {
                Some(0.0) => {
                    saw_silence = true;
                    std::thread::sleep(Duration::from_millis(2));
                }
                Some(s) if (s - 0.75).abs() < 1e-6 => saw_post_seek += 1,
                other => panic!("unexpected sample after seek: {other:?}"),
            }
        }
        assert!(saw_silence, "expected non-blocking silence frames while seek ran");
        assert_eq!(saw_post_seek, 256);
        assert_eq!(seek_calls.lock().unwrap().as_slice(), &[Duration::from_secs(2)]);

        drop(buffered);
        assert!(
            wait_until(Duration::from_secs(1), || control.exited.load(Ordering::Acquire)),
            "decoder thread must exit cleanly on drop"
        );
    }

    #[test]
    fn buffered_source_cancel_and_drop_exit_decoder_cleanly() {
        // Test 1: cancelling via external `cancelled` flag while ring is full & parked.
        let src = MockPcmSource::new(vec![0.5; 200_000], 44_100, 2);
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut buffered =
            BufferedSource::new(src, Arc::clone(&cancelled), Arc::new(AudioMeter::new()));
        let control = Arc::clone(&buffered.control);
        let thread = buffered.decoder_thread();

        assert!(wait_until(Duration::from_secs(1), || {
            buffered.consumer.slots() == buffered.capacity
        }));
        cancelled.store(true, Ordering::Release);
        thread.unpark();
        assert_eq!(buffered.next(), None);
        assert!(
            wait_until(Duration::from_secs(1), || control.exited.load(Ordering::Acquire)),
            "decoder thread must exit cleanly on cancel"
        );

        // Test 2: dropping BufferedSource directly while ring is full & parked.
        let src2 = MockPcmSource::new(vec![0.5; 200_000], 44_100, 2);
        let buffered2 = BufferedSource::new(
            src2,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AudioMeter::new()),
        );
        let control2 = Arc::clone(&buffered2.control);
        assert!(wait_until(Duration::from_secs(1), || {
            buffered2.consumer.slots() == buffered2.capacity
        }));
        drop(buffered2);
        assert!(
            wait_until(Duration::from_secs(1), || control2.exited.load(Ordering::Acquire)),
            "decoder thread must exit cleanly on drop"
        );
    }

    #[test]
    fn audio_meter_round_trips_and_clears() {
        let meter = AudioMeter::new();
        assert_eq!(meter.snapshot(), MeterSnapshot::default());

        let snap = MeterSnapshot {
            left: 210,
            right: 175,
            bands: [12, 34, 56, 78, 90, 123, 200, 255],
        };
        meter.store(snap);
        assert_eq!(meter.snapshot(), snap);

        meter.clear();
        assert_eq!(meter.snapshot(), MeterSnapshot::default());
    }

    #[test]
    fn buffered_source_meters_440hz_sine_and_zeroes_silence_and_eof() {
        let sample_rate = 44_100u32;
        let frames = 4_096usize;
        let mut sine = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let t = n as f32 / sample_rate as f32;
            let v = (std::f32::consts::TAU * 440.0 * t).sin();
            // Asymmetric stereo amplitude so L/R peaks can be verified distinctly.
            sine.push(v * 0.8);
            sine.push(v * 0.4);
        }

        let meter = Arc::new(AudioMeter::new());
        let src = MockPcmSource::new(sine, sample_rate, 2);
        let mut buffered =
            BufferedSource::new(src, Arc::new(AtomicBool::new(false)), Arc::clone(&meter));
        assert!(wait_until(Duration::from_secs(1), || {
            buffered.consumer.slots() >= 4096
        }));

        // Consume enough stereo frames (~25ms = 1102 frames -> > 3000 samples) to publish snapshots.
        for _ in 0..6_000 {
            assert!(buffered.next().is_some());
        }
        let snap = meter.snapshot();
        assert!(snap.left > snap.right, "expected left > right: {snap:?}");
        assert!(snap.right > 50, "expected audible right channel: {snap:?}");
        let mid_peak = snap.bands[2].max(snap.bands[3]);
        assert!(mid_peak > 80, "expected strong 440 Hz mid-range band: {snap:?}");
        assert!(
            mid_peak > snap.bands[6] && mid_peak > snap.bands[7],
            "expected 440 Hz mid band to dominate treble: {snap:?}"
        );

        // Draining to EOF clears the meter automatically.
        let deadline = Instant::now() + Duration::from_secs(2);
        while buffered.next().is_some() {
            assert!(Instant::now() < deadline, "timed out draining sine source");
        }
        assert_eq!(meter.snapshot(), MeterSnapshot::default());

        // Pure silence produces exact zeros.
        let silence = vec![0.0 as Sample; frames * 2];
        let silent_src = MockPcmSource::new(silence, sample_rate, 2);
        let mut silent_buf = BufferedSource::new(
            silent_src,
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&meter),
        );
        assert!(wait_until(Duration::from_secs(1), || {
            silent_buf.consumer.slots() >= 4096
        }));
        for _ in 0..6_000 {
            assert!(silent_buf.next().is_some());
        }
        assert_eq!(meter.snapshot(), MeterSnapshot::default());
        drop(silent_buf);
    }

    struct SinePcmSource {
        samples: Vec<f32>,
        pos: usize,
        sample_rate: u32,
        channels: u16,
        seeks: Arc<std::sync::Mutex<Vec<Duration>>>,
    }

    impl PcmSource for SinePcmSource {
        fn channels(&self) -> u16 {
            self.channels
        }

        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }

        fn total_duration(&self) -> Option<Duration> {
            let frames = self.samples.len() as u64 / self.channels as u64;
            Some(Duration::from_secs_f64(
                frames as f64 / self.sample_rate as f64,
            ))
        }

        fn next_sample(&mut self) -> Option<f32> {
            let s = *self.samples.get(self.pos)?;
            self.pos += 1;
            Some(s)
        }

        fn try_seek(&mut self, pos: Duration) -> std::result::Result<(), String> {
            self.seeks.lock().unwrap().push(pos);
            let frame = (pos.as_secs_f64() * self.sample_rate as f64).round() as usize;
            self.pos = (frame * self.channels as usize).min(self.samples.len());
            Ok(())
        }
    }

    struct TestStreamControl {
        cancelled: AtomicBool,
        title: Option<String>,
    }

    impl StreamControl for TestStreamControl {
        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }

        fn live_title(&self) -> Option<String> {
            self.title.clone()
        }
    }

    fn stereo_sine_wav(sample_rate: u32, frames: usize, freq_hz: f32) -> Vec<u8> {
        let channels = 2u16;
        let data_len = (frames * channels as usize * 2) as u32;
        let mut w = Vec::with_capacity(44 + data_len as usize);
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + data_len).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes()); // PCM
        w.extend_from_slice(&channels.to_le_bytes());
        w.extend_from_slice(&sample_rate.to_le_bytes());
        w.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
        w.extend_from_slice(&(channels * 2).to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&data_len.to_le_bytes());
        for n in 0..frames {
            let t = n as f32 / sample_rate as f32;
            let v = (std::f32::consts::TAU * freq_hz * t).sin();
            let l = (v * 0.8 * i16::MAX as f32).round() as i16;
            let r = (v * 0.4 * i16::MAX as f32).round() as i16;
            w.extend_from_slice(&l.to_le_bytes());
            w.extend_from_slice(&r.to_le_bytes());
        }
        w
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn from_audio_source_pcm_decodes_meters_seeks_and_cancels_on_drop() {
        let sample_rate = 44_100u32;
        let frames = 4_096usize;
        let mut samples = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let t = n as f32 / sample_rate as f32;
            let v = (std::f32::consts::TAU * 440.0 * t).sin();
            samples.push(v * 0.8);
            samples.push(v * 0.4);
        }
        let seeks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ctrl = Arc::new(TestStreamControl {
            cancelled: AtomicBool::new(false),
            title: Some("Live PCM Stream".into()),
        });

        let handle = TrackHandle::from_audio_source(
            "pcm-1".into(),
            AudioSource::Pcm {
                source: Box::new(SinePcmSource {
                    samples: samples.clone(),
                    pos: 0,
                    sample_rate,
                    channels: 2,
                    seeks: Arc::clone(&seeks),
                }),
                control: Some(Arc::clone(&ctrl) as Arc<dyn StreamControl>),
            },
        )
        .await
        .unwrap();
        assert_eq!(handle.song_id, "pcm-1");

        let (src, extracted_ctrl) = handle.into_rodio().unwrap();
        assert_eq!(
            extracted_ctrl.as_ref().and_then(|c| c.live_title()).as_deref(),
            Some("Live PCM Stream")
        );

        let meter = Arc::new(AudioMeter::new());
        let mut buffered =
            BufferedSource::new(src, Arc::new(AtomicBool::new(false)), Arc::clone(&meter));
        assert!(wait_until(Duration::from_secs(1), || {
            buffered.consumer.slots() >= 4096
        }));

        for _ in 0..6_000 {
            assert!(buffered.next().is_some());
        }
        let snap = meter.snapshot();
        assert!(snap.left > snap.right, "expected left > right: {snap:?}");
        assert!(snap.right > 50, "expected audible right channel: {snap:?}");

        buffered.try_seek(Duration::from_millis(20)).unwrap();
        assert!(wait_until(Duration::from_secs(1), || {
            !seeks.lock().unwrap().is_empty()
        }));
        assert_eq!(seeks.lock().unwrap()[0], Duration::from_millis(20));
        drop(buffered);

        // Dropping an unplayed TrackHandle cancels its StreamControl automatically.
        let unused_ctrl = Arc::new(TestStreamControl {
            cancelled: AtomicBool::new(false),
            title: None,
        });
        let unused = TrackHandle::from_audio_source(
            "pcm-drop".into(),
            AudioSource::Pcm {
                source: Box::new(SinePcmSource {
                    samples,
                    pos: 0,
                    sample_rate,
                    channels: 2,
                    seeks: Arc::new(std::sync::Mutex::new(Vec::new())),
                }),
                control: Some(Arc::clone(&unused_ctrl) as Arc<dyn StreamControl>),
            },
        )
        .await
        .unwrap();
        assert!(!unused_ctrl.cancelled.load(Ordering::SeqCst));
        drop(unused);
        assert!(unused_ctrl.cancelled.load(Ordering::SeqCst));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn from_audio_source_file_decodes_wav_through_buffered_source_and_meter() {
        let dir = std::env::temp_dir().join(format!("velplay-audio-wav-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("tone.wav");
        std::fs::write(&wav_path, stereo_sine_wav(44_100, 4_096, 440.0)).unwrap();

        let handle = TrackHandle::from_audio_source(
            "file-1".into(),
            AudioSource::File {
                path: wav_path.clone(),
                suffix: None,
                mime: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(handle.song_id, "file-1");

        let (src, ctrl) = handle.into_rodio().unwrap();
        assert!(ctrl.is_none());

        let meter = Arc::new(AudioMeter::new());
        let mut buffered =
            BufferedSource::new(src, Arc::new(AtomicBool::new(false)), Arc::clone(&meter));
        assert!(wait_until(Duration::from_secs(1), || {
            buffered.consumer.slots() >= 4096
        }));

        for _ in 0..6_000 {
            assert!(buffered.next().is_some());
        }
        let snap = meter.snapshot();
        assert!(snap.left > snap.right, "expected left > right: {snap:?}");
        assert!(snap.right > 50, "expected audible right channel: {snap:?}");
        let mid_peak = snap.bands[2].max(snap.bands[3]);
        assert!(mid_peak > 80, "expected strong 440 Hz mid band: {snap:?}");

        // Drain to EOF cleanly and verify meter resets.
        let deadline = Instant::now() + Duration::from_secs(2);
        while buffered.next().is_some() {
            assert!(Instant::now() < deadline, "timed out draining WAV file");
        }
        assert_eq!(meter.snapshot(), MeterSnapshot::default());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_on_drop_cancels_unless_disarmed() {
        let ctrl_dropped = Arc::new(TestStreamControl {
            cancelled: AtomicBool::new(false),
            title: None,
        });
        {
            let _guard = CancelOnDrop(Some(Arc::clone(&ctrl_dropped) as Arc<dyn StreamControl>));
            assert!(!ctrl_dropped.cancelled.load(Ordering::SeqCst));
        }
        assert!(
            ctrl_dropped.cancelled.load(Ordering::SeqCst),
            "dropping armed CancelOnDrop must cancel StreamControl"
        );

        let ctrl_disarmed = Arc::new(TestStreamControl {
            cancelled: AtomicBool::new(false),
            title: None,
        });
        {
            let mut guard =
                CancelOnDrop(Some(Arc::clone(&ctrl_disarmed) as Arc<dyn StreamControl>));
            guard.disarm();
        }
        assert!(
            !ctrl_disarmed.cancelled.load(Ordering::SeqCst),
            "dropping disarmed CancelOnDrop must not cancel StreamControl"
        );
    }
}
