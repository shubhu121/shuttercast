use std::collections::VecDeque;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use shuttercast_codec::{AudioDecoder, AudioFrame, OPUS_CHANNELS, OPUS_SAMPLE_RATE};
use shuttercast_core::dsp::Biquad;
use shuttercast_core::receiver::AudioReceiver;

/// Prebuffer cushion before releasing decoded audio to the sink (3 x 20 ms).
pub const PREBUFFER_FRAMES: usize = 3;
/// Hard cap on the one-time prebuffer delay when audio arrives slowly.
pub const PREBUFFER_TIMEOUT: Duration = Duration::from_millis(150);
/// Bounded playout queue: 12 x 20 ms PCM frames = 240 ms. Overflow drops the
/// oldest decoded frame, mirroring the receiver's bounded audio packet queue.
pub const PLAYOUT_CAPACITY_FRAMES: usize = 12;
/// Timestamp mismatch treated as loss rather than ordinary capture jitter.
const GAP_TOLERANCE_US: i64 = 10_000;
const STATS_INTERVAL: Duration = Duration::from_secs(2);
/// Number of log-spaced spectrum bands exposed to the desktop visualizer.
pub const SPECTRUM_BANDS: usize = 48;
const SPECTRUM_FFT_SIZE: usize = 1024;
const SPECTRUM_MIN_HZ: f64 = 50.0;
const SPECTRUM_MAX_HZ: f64 = 16_000.0;
/// Maximum number of graph-equalizer nodes mirrored from the UI.
pub const EQ_MAX_NODES: usize = 7;

/// One graph-equalizer node in UI coordinates (x: 36..541 log-frequency,
/// y: 34..204 dB scale, spread: 0..100).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqNodeUi {
    pub x: f32,
    pub y: f32,
    pub spread: f32,
    pub shelf: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EqualizerConfig {
    pub nodes: Vec<EqNodeUi>,
}

pub type EqualizerHandle = Arc<Mutex<EqualizerConfig>>;

fn eq_x_to_hz(x: f32) -> f32 {
    let t = ((x - 36.0) / 505.0).clamp(0.0, 1.0);
    20.0 * 1000.0_f32.powf(t)
}

fn eq_y_to_gain_db(y: f32) -> f32 {
    ((119.0 - y) / 4.25).clamp(-20.0, 20.0)
}

fn eq_spread_to_q(spread: f32) -> f32 {
    let radius = 18.0 + spread.clamp(0.0, 100.0) * 2.4;
    let octaves = 0.744 * radius * (1000.0_f32.log2() / 505.0);
    let two_pow = 2.0_f32.powf(octaves);
    let q = two_pow.sqrt() / (two_pow - 1.0).max(1e-4);
    q.clamp(0.3, 12.0)
}

fn build_eq_band(node: EqNodeUi) -> Option<Biquad> {
    let freq = eq_x_to_hz(node.x);
    let gain_db = eq_y_to_gain_db(node.y);
    if gain_db.abs() < 0.01 {
        return None;
    }
    if node.shelf {
        let slope = (0.65 + node.spread.clamp(0.0, 100.0) / 100.0 * 1.1).clamp(0.2, 2.0);
        Some(if node.x < 300.0 {
            Biquad::low_shelf_with_slope(freq, gain_db, slope)
        } else {
            Biquad::high_shelf_with_slope(freq, gain_db, slope)
        })
    } else {
        Some(Biquad::peaking(freq, eq_spread_to_q(node.spread), gain_db))
    }
}

struct GraphEqualizer {
    applied: Vec<EqNodeUi>,
    bands: Vec<Biquad>,
}

impl GraphEqualizer {
    fn new() -> Self {
        Self {
            applied: Vec::new(),
            bands: Vec::new(),
        }
    }

    fn update(&mut self, config: &EqualizerConfig) {
        if self.applied == config.nodes {
            return;
        }
        self.applied = config.nodes.clone();
        self.bands = self
            .applied
            .iter()
            .take(EQ_MAX_NODES)
            .copied()
            .filter_map(build_eq_band)
            .collect();
    }

    fn process(&mut self, frames: &mut [f32]) {
        for band in &mut self.bands {
            band.process(frames);
        }
    }

    fn reset(&mut self) {
        for band in &mut self.bands {
            band.reset();
        }
    }
}

/// Latest normalized spectrum snapshot (0..1 per band) shared with the UI.
#[derive(Clone)]
pub struct SpectrumShared {
    levels: Arc<Mutex<Vec<f32>>>,
}

impl Default for SpectrumShared {
    fn default() -> Self {
        Self {
            levels: Arc::new(Mutex::new(vec![0.0; SPECTRUM_BANDS])),
        }
    }
}

impl SpectrumShared {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> Vec<f32> {
        self.levels.lock().unwrap().clone()
    }

    fn publish(&self, levels: &[f32]) {
        self.levels.lock().unwrap().clone_from_slice(levels);
    }
}

/// Lightweight 1024-point radix-2 FFT analyzer for the live microphone stream.
struct SpectrumAnalyzer {
    samples: Vec<f32>,
    window: Vec<f32>,
    window_sum: f32,
    re: Vec<f32>,
    im: Vec<f32>,
    band_bins: Vec<(usize, usize)>,
    levels: Vec<f32>,
}

impl SpectrumAnalyzer {
    fn new() -> Self {
        let n = SPECTRUM_FFT_SIZE;
        let window: Vec<f32> = (0..n)
            .map(|i| {
                let phase = 2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32;
                0.5 - 0.5 * phase.cos()
            })
            .collect();
        let window_sum = window.iter().sum::<f32>();
        let bin_hz = OPUS_SAMPLE_RATE as f64 / n as f64;
        let mut band_bins = Vec::with_capacity(SPECTRUM_BANDS);
        for band in 0..SPECTRUM_BANDS {
            let f0 = SPECTRUM_MIN_HZ
                * (SPECTRUM_MAX_HZ / SPECTRUM_MIN_HZ).powf(band as f64 / SPECTRUM_BANDS as f64);
            let f1 = SPECTRUM_MIN_HZ
                * (SPECTRUM_MAX_HZ / SPECTRUM_MIN_HZ)
                    .powf((band + 1) as f64 / SPECTRUM_BANDS as f64);
            let lo = ((f0 / bin_hz).floor() as usize).max(1);
            let hi = ((f1 / bin_hz).ceil() as usize)
                .max(lo)
                .min(n / 2 - 1);
            band_bins.push((lo, hi));
        }
        Self {
            samples: vec![0.0; n],
            window,
            window_sum,
            re: vec![0.0; n],
            im: vec![0.0; n],
            band_bins,
            levels: vec![0.0; SPECTRUM_BANDS],
        }
    }

    fn push_frame(&mut self, incoming: &[f32]) {
        if incoming.is_empty() {
            return;
        }
        let n = SPECTRUM_FFT_SIZE;
        if incoming.len() >= n {
            self.samples
                .copy_from_slice(&incoming[incoming.len() - n..]);
        } else {
            let keep = n - incoming.len();
            self.samples.copy_within(incoming.len()..n, 0);
            self.samples[keep..].copy_from_slice(incoming);
        }
        for i in 0..n {
            self.re[i] = self.samples[i] * self.window[i];
            self.im[i] = 0.0;
        }
        fft_in_place(&mut self.re, &mut self.im);
        let scale = 2.0 / self.window_sum.max(1e-6);
        for (band, &(lo, hi)) in self.band_bins.iter().enumerate() {
            let mut power = 0.0f32;
            for bin in lo..=hi {
                power += self.re[bin] * self.re[bin] + self.im[bin] * self.im[bin];
            }
            let count = (hi - lo + 1).max(1) as f32;
            let amplitude = (power / count).sqrt() * scale;
            let db = 20.0 * (amplitude.max(1e-6)).log10();
            let target = ((db + 80.0) / 75.0).clamp(0.0, 1.0);
            let previous = self.levels[band];
            let factor = if target > previous { 0.65 } else { 0.18 };
            self.levels[band] = previous + (target - previous) * factor;
        }
    }
}

fn fft_in_place(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let angle = -2.0 * std::f32::consts::PI / len as f32;
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();
        for start in (0..n).step_by(len) {
            let mut w_re = 1.0f32;
            let mut w_im = 0.0f32;
            for k in 0..len / 2 {
                let a = start + k;
                let b = a + len / 2;
                let v_re = re[b] * w_re - im[b] * w_im;
                let v_im = re[b] * w_im + im[b] * w_re;
                let u_re = re[a];
                let u_im = im[a];
                re[a] = u_re + v_re;
                im[a] = u_im + v_im;
                re[b] = u_re - v_re;
                im[b] = u_im - v_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                let next_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
                w_im = next_im;
            }
        }
        len <<= 1;
    }
}

/// Bounded FIFO of decoded PCM frames with a one-time prebuffer gate.
pub struct PcmQueue {
    frames: VecDeque<Vec<f32>>,
    capacity: usize,
    min_buffered: usize,
    start_timeout: Duration,
    first_frame_at: Option<Instant>,
    primed: bool,
    dropped_frames: u64,
    dropped_samples: u64,
}

impl PcmQueue {
    pub fn new(capacity: usize, min_buffered: usize, start_timeout: Duration) -> Self {
        let capacity = capacity.max(1);
        Self {
            frames: VecDeque::with_capacity(capacity),
            capacity,
            min_buffered: min_buffered.clamp(1, capacity),
            start_timeout,
            first_frame_at: None,
            primed: false,
            dropped_frames: 0,
            dropped_samples: 0,
        }
    }

    /// Pushes a decoded PCM frame; returns `true` when an older frame was
    /// evicted to keep the queue bounded.
    pub fn push(&mut self, samples: Vec<f32>, now: Instant) -> bool {
        if samples.is_empty() {
            return false;
        }
        if self.first_frame_at.is_none() {
            self.first_frame_at = Some(now);
        }
        let mut dropped = false;
        if self.frames.len() >= self.capacity
            && let Some(old) = self.frames.pop_front()
        {
            self.dropped_frames += 1;
            self.dropped_samples += old.len() as u64;
            dropped = true;
        }
        self.frames.push_back(samples);
        dropped
    }

    /// Pops the oldest frame once the initial prebuffer is satisfied or its
    /// timeout elapsed. After priming, frames are released immediately.
    pub fn pop(&mut self, now: Instant) -> Option<Vec<f32>> {
        if self.frames.is_empty() {
            return None;
        }
        if !self.primed {
            let ready = self.frames.len() >= self.min_buffered
                || self
                    .first_frame_at
                    .is_some_and(|at| now.saturating_duration_since(at) >= self.start_timeout);
            if !ready {
                return None;
            }
            self.primed = true;
            tracing::debug!(buffered = self.frames.len(), "audio prebuffer primed");
        }
        self.frames.pop_front()
    }

    /// Pops one frame regardless of the prebuffer gate (shutdown drain).
    pub fn drain_one(&mut self) -> Option<Vec<f32>> {
        self.frames.pop_front()
    }

    /// Drops stale frames and re-arms the one-time prebuffer gate.
    pub fn reset(&mut self) {
        self.frames.clear();
        self.first_frame_at = None;
        self.primed = false;
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    #[cfg(test)]
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    pub fn dropped_samples(&self) -> u64 {
        self.dropped_samples
    }
}

impl Default for PcmQueue {
    fn default() -> Self {
        Self::new(PLAYOUT_CAPACITY_FRAMES, PREBUFFER_FRAMES, PREBUFFER_TIMEOUT)
    }
}

/// Counters logged by the audio thread and available for diagnostics.
#[derive(Clone, Debug, Default)]
pub struct AudioStats {
    pub packets: u64,
    pub bytes: u64,
    pub pcm_frames: u64,
    pub samples: u64,
    pub decode_errors: u64,
    pub sink_errors: u64,
    pub playout_drops: u64,
    pub playout_dropped_samples: u64,
    /// Estimated missing audio inferred from 90 kHz timestamp gaps.
    pub lost_us: u64,
    pub loss_events: u64,
    pub bitrate_kbps: u32,
    window_bytes: u64,
    window_start: Option<Instant>,
    expected_next_pts_us: Option<i64>,
}

impl AudioStats {
    pub fn record_packet(&mut self, bytes: usize, now: Instant) {
        self.packets += 1;
        self.bytes += bytes as u64;
        self.window_bytes += bytes as u64;
        if self.window_start.is_none() {
            self.window_start = Some(now);
        }
    }

    pub fn record_decoded_frame(&mut self, samples: usize) {
        self.pcm_frames += 1;
        self.samples += samples as u64;
    }

    /// Records the timestamp/duration of a decoded packet and estimates loss
    /// from gaps between consecutive Opus packet timestamps.
    pub fn record_timing(&mut self, pts_us: i64, samples: usize) {
        if let Some(expected) = self.expected_next_pts_us {
            let gap = pts_us.saturating_sub(expected);
            if gap > GAP_TOLERANCE_US {
                self.lost_us += gap as u64;
                self.loss_events += 1;
            }
        }
        if samples > 0 {
            let duration_us = samples as i64 * 1_000_000 / i64::from(OPUS_SAMPLE_RATE);
            self.expected_next_pts_us = Some(pts_us.saturating_add(duration_us));
        } else {
            self.expected_next_pts_us = None;
        }
    }

    /// Clears timestamp continuity after a discontinuity or decode error.
    pub fn break_continuity(&mut self) {
        self.expected_next_pts_us = None;
    }

    pub fn record_playout_drop(&mut self, dropped_samples: u64) {
        self.playout_drops += 1;
        self.playout_dropped_samples += dropped_samples;
    }

    /// Returns the receive bitrate over the current window and starts a new one.
    pub fn update_bitrate(&mut self, now: Instant) -> u32 {
        let Some(start) = self.window_start else {
            return self.bitrate_kbps;
        };
        let elapsed = now.saturating_duration_since(start).as_secs_f64();
        if elapsed >= 0.001 {
            self.bitrate_kbps = (self.window_bytes as f64 * 8.0 / 1000.0 / elapsed) as u32;
            self.window_bytes = 0;
            self.window_start = Some(now);
        }
        self.bitrate_kbps
    }
}

pub trait AudioSink: Send {
    fn write(&mut self, samples: &[f32]) -> Result<(), String>;
    fn finish(&mut self);
}

/// Safe default sink: decodes and counts audio without touching a device.
pub struct NullSink {
    frames: u64,
    samples: u64,
}

impl NullSink {
    pub fn new() -> Self {
        Self {
            frames: 0,
            samples: 0,
        }
    }
}

impl Default for NullSink {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSink for NullSink {
    fn write(&mut self, samples: &[f32]) -> Result<(), String> {
        self.frames += 1;
        self.samples += samples.len() as u64;
        Ok(())
    }

    fn finish(&mut self) {
        tracing::info!(
            frames = self.frames,
            samples = self.samples,
            "audio null sink finished"
        );
    }
}

/// Writes decoded mono f32 PCM as a 48 kHz 16-bit PCM WAV file.
pub struct WavFileSink {
    file: File,
    data_bytes: u32,
    frames: u64,
    finished: bool,
}

impl WavFileSink {
    pub fn new(path: &Path) -> Result<Self, String> {
        let mut file = File::create(path).map_err(|err| err.to_string())?;
        write_wav_header(&mut file).map_err(|err| err.to_string())?;
        Ok(Self {
            file,
            data_bytes: 0,
            frames: 0,
            finished: false,
        })
    }
}

const WAV_HEADER_LEN: usize = 44;

fn write_wav_header(file: &mut File) -> std::io::Result<()> {
    let mut header = [0u8; WAV_HEADER_LEN];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&36u32.to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    header[22..24].copy_from_slice(&OPUS_CHANNELS.to_le_bytes());
    header[24..28].copy_from_slice(&OPUS_SAMPLE_RATE.to_le_bytes());
    let byte_rate = OPUS_SAMPLE_RATE * u32::from(OPUS_CHANNELS) * 2;
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&(OPUS_CHANNELS * 2).to_le_bytes());
    header[34..36].copy_from_slice(&16u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&0u32.to_le_bytes());
    file.write_all(&header)
}

pub(crate) fn sample_to_i16(sample: f32) -> i16 {
    let clamped = if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    (clamped * f32::from(i16::MAX)).round() as i16
}

impl AudioSink for WavFileSink {
    fn write(&mut self, samples: &[f32]) -> Result<(), String> {
        if samples.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &sample in samples {
            bytes.extend_from_slice(&sample_to_i16(sample).to_le_bytes());
        }
        self.file.write_all(&bytes).map_err(|err| err.to_string())?;
        self.data_bytes = self
            .data_bytes
            .saturating_add(u32::try_from(bytes.len()).unwrap_or(u32::MAX));
        self.frames += 1;
        Ok(())
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let result = (|| -> std::io::Result<()> {
            self.file.flush()?;
            self.file.seek(SeekFrom::Start(4))?;
            self.file
                .write_all(&self.data_bytes.saturating_add(36).to_le_bytes())?;
            self.file.seek(SeekFrom::Start(40))?;
            self.file.write_all(&self.data_bytes.to_le_bytes())?;
            self.file.flush()
        })();
        if let Err(err) = result {
            tracing::warn!(%err, "cannot finalize the WAV audio sink");
        } else {
            tracing::info!(
                frames = self.frames,
                bytes = self.data_bytes,
                "audio WAV sink finished"
            );
        }
    }
}

impl Drop for WavFileSink {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Opens the configured audio output. Errors fall back to the safe null sink.
pub fn open_sink(mode: &str, file: Option<&Path>) -> (Box<dyn AudioSink>, String) {
    match mode {
        "file" => match file.filter(|path| !path.as_os_str().is_empty()) {
            Some(path) => match WavFileSink::new(path) {
                Ok(sink) => (Box::new(sink), format!("WAV file {}", path.display())),
                Err(err) => {
                    tracing::warn!(%err, path = %path.display(), "cannot open the audio file sink; using null");
                    (Box::new(NullSink::new()), "null (file unavailable)".into())
                }
            },
            None => {
                tracing::warn!("audio_monitor=file requires audio_file; using null");
                (
                    Box::new(NullSink::new()),
                    "null (missing audio_file)".into(),
                )
            }
        },
        "device" => match open_device_sink() {
            Ok((sink, label)) => (sink, label),
            Err(err) => {
                tracing::warn!(%err, "audio device monitor unavailable; using null");
                (Box::new(NullSink::new()), format!("null ({err})"))
            }
        },
        "virtual" => match crate::virtual_mic::open() {
            Ok((sink, label)) => (sink, label),
            Err(err) => {
                tracing::warn!(%err, "audio virtual microphone unavailable; using null");
                (Box::new(NullSink::new()), format!("null ({err})"))
            }
        },
        _ => (Box::new(NullSink::new()), "null".into()),
    }
}

/// Opens the configured sink from desktop config strings.
pub fn open_configured_sink(mode: &str, file: &str) -> (Box<dyn AudioSink>, String) {
    let path = (!file.is_empty()).then(|| Path::new(file));
    open_sink(mode, path)
}

#[cfg(not(feature = "audio-monitor"))]
fn open_device_sink() -> Result<(Box<dyn AudioSink>, String), String> {
    Err("built without the audio-monitor feature".into())
}

#[cfg(feature = "audio-monitor")]
fn open_device_sink() -> Result<(Box<dyn AudioSink>, String), String> {
    monitor::DeviceSink::new().map(|(sink, label)| (Box::new(sink) as Box<dyn AudioSink>, label))
}

pub struct AudioInput {
    pub audio: AudioReceiver,
    pub sink: Box<dyn AudioSink>,
    pub equalizer: Option<EqualizerHandle>,
}

pub struct AudioHandle {
    thread: Option<JoinHandle<()>>,
    stats: Arc<Mutex<AudioStats>>,
    spectrum: SpectrumShared,
}

impl AudioHandle {
    #[allow(dead_code)]
    pub fn stats(&self) -> AudioStats {
        self.stats.lock().unwrap().clone()
    }

    /// Latest normalized live spectrum bands from decoded PCM.
    pub fn spectrum(&self) -> Vec<f32> {
        self.spectrum.snapshot()
    }

    pub fn join(mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Starts the dedicated audio decode/output thread. The thread exits when the
/// receiver closes the `AudioReceiver` queue, after draining it and finalizing
/// the sink.
pub fn spawn(input: AudioInput) -> AudioHandle {
    let stats = Arc::new(Mutex::new(AudioStats::default()));
    let thread_stats = stats.clone();
    let spectrum = SpectrumShared::new();
    let thread_spectrum = spectrum.clone();
    let thread = thread::Builder::new()
        .name("shuttercast-audio".into())
        .spawn(move || run(input, thread_stats, thread_spectrum))
        .expect("the audio thread can be created");
    AudioHandle {
        thread: Some(thread),
        stats,
        spectrum,
    }
}

fn run(input: AudioInput, stats: Arc<Mutex<AudioStats>>, spectrum: SpectrumShared) {
    let AudioInput {
        mut audio,
        mut sink,
        equalizer,
    } = input;
    let mut decoder = match AudioDecoder::new() {
        Ok(decoder) => decoder,
        Err(err) => {
            tracing::error!(%err, "cannot create the Opus decoder");
            sink.finish();
            return;
        }
    };
    if decoder.sample_rate() != OPUS_SAMPLE_RATE || decoder.channels() != OPUS_CHANNELS {
        tracing::warn!(
            sample_rate = decoder.sample_rate(),
            channels = decoder.channels(),
            "unexpected Opus decoder format"
        );
    }
    let runtime = match tokio::runtime::Builder::new_current_thread().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(%err, "cannot create the audio receive runtime");
            sink.finish();
            return;
        }
    };
    let mut queue = PcmQueue::default();
    let mut analyzer = SpectrumAnalyzer::new();
    let mut eq_processor = GraphEqualizer::new();
    let mut last_pts90: Option<u64> = None;
    let mut last_log = Instant::now();
    runtime.block_on(async {
        while let Some(frame) = audio.recv().await {
            let now = Instant::now();
            if frame.is_discont() {
                if let Err(err) = decoder.reset() {
                    tracing::warn!(%err, "cannot reset the audio decoder after a discontinuity");
                }
                queue.reset();
                eq_processor.reset();
                last_pts90 = None;
                stats.lock().unwrap().break_continuity();
            }
            let pts90 = frame.pts90(last_pts90);
            last_pts90 = Some(pts90);
            let pts_us = (pts90 * 1000 / 90) as i64;
            stats.lock().unwrap().record_packet(frame.data.len(), now);
            match decoder.push(&frame.data, pts_us) {
                Ok(frames) => {
                    let samples = play_frames(
                        frames,
                        now,
                        &mut queue,
                        sink.as_mut(),
                        &stats,
                        &mut analyzer,
                        &spectrum,
                        equalizer.as_ref(),
                        &mut eq_processor,
                    );
                    stats.lock().unwrap().record_timing(pts_us, samples);
                }
                Err(err) => {
                    tracing::warn!(%err, "cannot decode an Opus packet");
                    let mut stats = stats.lock().unwrap();
                    stats.decode_errors += 1;
                    stats.break_continuity();
                }
            }
            if now.saturating_duration_since(last_log) >= STATS_INTERVAL {
                log_stats(&stats, now, false);
                last_log = now;
            }
        }
        match decoder.flush() {
            Ok(frames) => {
                play_frames(
                    frames,
                    Instant::now(),
                    &mut queue,
                    sink.as_mut(),
                    &stats,
                    &mut analyzer,
                    &spectrum,
                    equalizer.as_ref(),
                    &mut eq_processor,
                );
            }
            Err(err) => {
                tracing::warn!(%err, "cannot flush the audio decoder");
                stats.lock().unwrap().decode_errors += 1;
            }
        }
    });
    // Drain any buffered tail even if the prebuffer gate never primed.
    while let Some(samples) = queue.drain_one() {
        if let Err(err) = sink.write(&samples) {
            tracing::warn!(%err, "cannot write decoded audio to the sink");
            stats.lock().unwrap().sink_errors += 1;
        }
    }
    sink.finish();
    log_stats(&stats, Instant::now(), true);
}

fn play_frames(
    frames: Vec<AudioFrame>,
    now: Instant,
    queue: &mut PcmQueue,
    sink: &mut dyn AudioSink,
    stats: &Arc<Mutex<AudioStats>>,
    analyzer: &mut SpectrumAnalyzer,
    spectrum: &SpectrumShared,
    equalizer: Option<&EqualizerHandle>,
    eq_processor: &mut GraphEqualizer,
) -> usize {
    if let Some(handle) = equalizer {
        let config = handle.lock().unwrap().clone();
        eq_processor.update(&config);
    }
    let mut decoded_samples = 0usize;
    for frame in frames {
        let mut samples = frame.into_samples();
        if samples.is_empty() {
            continue;
        }
        eq_processor.process(&mut samples);
        analyzer.push_frame(&samples);
        spectrum.publish(&analyzer.levels);
        let len = samples.len();
        let dropped_before = queue.dropped_samples();
        let dropped = queue.push(samples, now);
        {
            let mut stats = stats.lock().unwrap();
            stats.record_decoded_frame(len);
            if dropped {
                stats.record_playout_drop(queue.dropped_samples() - dropped_before);
            }
        }
        decoded_samples += len;
    }
    while let Some(samples) = queue.pop(now) {
        if let Err(err) = sink.write(&samples) {
            tracing::warn!(%err, "cannot write decoded audio to the sink");
            stats.lock().unwrap().sink_errors += 1;
        }
    }
    decoded_samples
}

fn log_stats(stats: &Arc<Mutex<AudioStats>>, now: Instant, final_log: bool) {
    let mut stats = stats.lock().unwrap();
    let bitrate_kbps = stats.update_bitrate(now);
    if final_log {
        tracing::info!(
            packets = stats.packets,
            bytes = stats.bytes,
            pcm_frames = stats.pcm_frames,
            samples = stats.samples,
            bitrate_kbps,
            loss_ms = stats.lost_us / 1000,
            loss_events = stats.loss_events,
            decode_errors = stats.decode_errors,
            sink_errors = stats.sink_errors,
            playout_drops = stats.playout_drops,
            "audio stats"
        );
    } else {
        tracing::info!(
            packets = stats.packets,
            bytes = stats.bytes,
            pcm_frames = stats.pcm_frames,
            bitrate_kbps,
            loss_ms = stats.lost_us / 1000,
            loss_events = stats.loss_events,
            decode_errors = stats.decode_errors,
            playout_drops = stats.playout_drops,
            "audio stats"
        );
    }
}

#[cfg(feature = "audio-monitor")]
mod monitor {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};

    const RING_CAPACITY_SAMPLES: usize = 12 * 960; // 240 ms at 48 kHz mono

    struct MonitorRing {
        samples: Mutex<VecDeque<f32>>,
        dropped: AtomicU64,
    }

    impl MonitorRing {
        fn new() -> Self {
            Self {
                samples: Mutex::new(VecDeque::with_capacity(RING_CAPACITY_SAMPLES)),
                dropped: AtomicU64::new(0),
            }
        }

        fn push(&self, samples: &[f32]) {
            let mut queue = self.samples.lock().unwrap();
            queue.extend(samples.iter().copied());
            while queue.len() > RING_CAPACITY_SAMPLES {
                queue.pop_front();
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn pop(&self) -> f32 {
            self.samples.lock().unwrap().pop_front().unwrap_or(0.0)
        }
    }

    /// Simple hold resampler used only when the OS device cannot run 48 kHz.
    struct Resampler {
        step: f64,
        phase: f64,
        current: f32,
        loaded: bool,
    }

    impl Resampler {
        fn new(device_rate: u32) -> Self {
            Self {
                step: f64::from(OPUS_SAMPLE_RATE) / f64::from(device_rate.max(1)),
                phase: 0.0,
                current: 0.0,
                loaded: false,
            }
        }

        fn next(&mut self, ring: &MonitorRing, passthrough: bool) -> f32 {
            if passthrough {
                return ring.pop();
            }
            if !self.loaded {
                self.current = ring.pop();
                self.loaded = true;
                return self.current;
            }
            self.phase += self.step;
            while self.phase >= 1.0 {
                self.current = ring.pop();
                self.phase -= 1.0;
            }
            self.current
        }
    }

    pub struct DeviceSink {
        stream: Option<cpal::Stream>,
        ring: Arc<MonitorRing>,
    }

    struct Selected {
        config: StreamConfig,
        format: SampleFormat,
    }

    fn select_config(device: &cpal::Device) -> Result<Selected, String> {
        let default = device
            .default_output_config()
            .map_err(|err| err.to_string())?;
        let mut chosen = None;
        if let Ok(configs) = device.supported_output_configs() {
            for range in configs {
                if range.channels() <= 2
                    && range.min_sample_rate() <= OPUS_SAMPLE_RATE
                    && range.max_sample_rate() >= OPUS_SAMPLE_RATE
                    && let Some(config) = range.try_with_sample_rate(OPUS_SAMPLE_RATE)
                {
                    let preferred =
                        config.sample_format() == SampleFormat::F32 && config.channels() <= 2;
                    chosen = Some(config);
                    if preferred {
                        break;
                    }
                }
            }
        }
        let config = chosen.unwrap_or(default);
        Ok(Selected {
            config: config.config(),
            format: config.sample_format(),
        })
    }

    fn build_stream<T>(
        device: &cpal::Device,
        config: &StreamConfig,
        ring: Arc<MonitorRing>,
        channels: usize,
        device_rate: u32,
    ) -> Result<cpal::Stream, String>
    where
        T: SizedSample + FromSample<f32>,
    {
        let passthrough = device_rate == OPUS_SAMPLE_RATE;
        let mut resampler = Resampler::new(device_rate);
        device
            .build_output_stream(
                *config,
                move |data: &mut [T], _| {
                    for frame in data.chunks_mut(channels) {
                        let sample = resampler.next(&ring, passthrough);
                        let value = T::from_sample(sample);
                        for out in frame.iter_mut() {
                            *out = value;
                        }
                    }
                },
                |err| tracing::warn!(%err, "audio monitor stream error"),
                None,
            )
            .map_err(|err| err.to_string())
    }

    impl DeviceSink {
        pub fn new() -> Result<(Self, String), String> {
            let host = cpal::default_host();
            let device = host
                .default_output_device()
                .ok_or_else(|| "no default audio output device".to_string())?;
            let device_name = device
                .id()
                .map(|id| id.to_string())
                .unwrap_or_else(|_| "default output".into());
            let selected = select_config(&device)?;
            let channels = usize::from(selected.config.channels.max(1));
            let device_rate = selected.config.sample_rate;
            let ring = Arc::new(MonitorRing::new());
            let stream = match selected.format {
                SampleFormat::F32 => build_stream::<f32>(
                    &device,
                    &selected.config,
                    ring.clone(),
                    channels,
                    device_rate,
                )?,
                SampleFormat::I16 => build_stream::<i16>(
                    &device,
                    &selected.config,
                    ring.clone(),
                    channels,
                    device_rate,
                )?,
                SampleFormat::U16 => build_stream::<u16>(
                    &device,
                    &selected.config,
                    ring.clone(),
                    channels,
                    device_rate,
                )?,
                SampleFormat::I32 => build_stream::<i32>(
                    &device,
                    &selected.config,
                    ring.clone(),
                    channels,
                    device_rate,
                )?,
                SampleFormat::U32 => build_stream::<u32>(
                    &device,
                    &selected.config,
                    ring.clone(),
                    channels,
                    device_rate,
                )?,
                SampleFormat::F64 => build_stream::<f64>(
                    &device,
                    &selected.config,
                    ring.clone(),
                    channels,
                    device_rate,
                )?,
                format => {
                    return Err(format!("unsupported output sample format {format:?}"));
                }
            };
            stream.play().map_err(|err| err.to_string())?;
            let label = format!(
                "default output {device_name} ({} Hz, {} ch, {:?})",
                device_rate, channels, selected.format
            );
            Ok((
                Self {
                    stream: Some(stream),
                    ring,
                },
                label,
            ))
        }
    }

    impl AudioSink for DeviceSink {
        fn write(&mut self, samples: &[f32]) -> Result<(), String> {
            self.ring.push(samples);
            Ok(())
        }

        fn finish(&mut self) {
            self.stream.take();
            let dropped = self.ring.dropped.swap(0, Ordering::Relaxed);
            if dropped > 0 {
                tracing::warn!(
                    dropped,
                    "audio monitor ring overflowed; oldest samples dropped"
                );
            }
            tracing::info!("audio device monitor finished");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(id: f32, len: usize) -> Vec<f32> {
        vec![id; len]
    }

    #[test]
    fn spectrum_analyzer_tracks_a_real_tone_and_decays_on_silence() {
        let mut analyzer = SpectrumAnalyzer::new();
        for _ in 0..12 {
            for _ in 0..2 {
                let mut frame = Vec::with_capacity(480);
                for i in 0..480 {
                    let phase =
                        2.0 * std::f32::consts::PI * 1_000.0 * i as f32 / OPUS_SAMPLE_RATE as f32;
                    frame.push(0.5 * phase.sin());
                }
                analyzer.push_frame(&frame);
            }
        }
        let peak = analyzer
            .levels
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap();
        assert!(
            (20..=29).contains(&peak.0),
            "1 kHz should land in the mid bands, peak was band {}",
            peak.0
        );
        assert!(*peak.1 > 0.45, "tone should produce strong energy: {peak:?}");
        let far_low = analyzer.levels[0];
        let far_high = analyzer.levels[SPECTRUM_BANDS - 1];
        assert!(far_low < *peak.1 * 0.4);
        assert!(far_high < *peak.1 * 0.4);

        for _ in 0..20 {
            analyzer.push_frame(&vec![0.0; 960]);
        }
        assert!(
            analyzer.levels.iter().cloned().fold(0.0, f32::max) < 0.05,
            "silence should decay the analyzer"
        );
    }

    #[test]
    fn spectrum_analyzer_stays_quiet_for_silence() {
        let mut analyzer = SpectrumAnalyzer::new();
        for _ in 0..10 {
            analyzer.push_frame(&vec![0.0; 960]);
        }
        assert!(analyzer.levels.iter().all(|level| *level == 0.0));
    }

    #[test]
    fn graph_equalizer_maps_ui_geometry_and_changes_real_pcm() {
        assert!((eq_x_to_hz(36.0) - 20.0).abs() < 0.01);
        assert!((eq_x_to_hz(541.0) - 20_000.0).abs() < 1.0);
        assert!((eq_x_to_hz(322.0) - 1_000.0).abs() < 20.0);
        assert!((eq_y_to_gain_db(119.0)).abs() < 0.01);
        assert!((eq_y_to_gain_db(68.0) - 12.0).abs() < 0.01);
        assert!(eq_spread_to_q(35.0) > 0.3);

        let tone = || {
            (0..4_800)
                .map(|i| {
                    let phase =
                        2.0 * std::f32::consts::PI * 1_000.0 * i as f32 / OPUS_SAMPLE_RATE as f32;
                    0.1 * phase.sin()
                })
                .collect::<Vec<_>>()
        };
        let rms = |samples: &[f32]| {
            (samples[2_000..].iter().map(|v| v * v).sum::<f32>()
                / (samples.len() - 2_000) as f32)
                .sqrt()
        };
        let dry = tone();
        let mut processor = GraphEqualizer::new();
        processor.update(&EqualizerConfig {
            nodes: vec![EqNodeUi {
                x: 322.0,
                y: 68.0,
                spread: 35.0,
                shelf: false,
            }],
        });
        let mut boosted = dry.clone();
        processor.process(&mut boosted);
        assert!(
            rms(&boosted) > rms(&dry) * 2.0,
            "a +12 dB peaking node must boost 1 kHz PCM"
        );

        let mut cut_processor = GraphEqualizer::new();
        cut_processor.update(&EqualizerConfig {
            nodes: vec![EqNodeUi {
                x: 322.0,
                y: 170.0,
                spread: 35.0,
                shelf: false,
            }],
        });
        let mut cut = dry.clone();
        cut_processor.process(&mut cut);
        assert!(
            rms(&cut) < rms(&dry) * 0.5,
            "a -12 dB peaking node must cut 1 kHz PCM"
        );
    }

    #[test]
    fn prebuffer_gates_until_min_frames_then_drains_fifo() {
        let now = Instant::now();
        let mut queue = PcmQueue::new(4, 3, Duration::from_secs(60));
        assert!(!queue.push(pcm(1.0, 4), now));
        assert!(!queue.push(pcm(2.0, 4), now));
        assert!(
            queue.pop(now).is_none(),
            "2 frames are below the 3-frame prebuffer"
        );
        assert!(!queue.push(pcm(3.0, 4), now));
        assert_eq!(queue.pop(now).unwrap()[0], 1.0);
        assert_eq!(queue.pop(now).unwrap()[0], 2.0);
        assert_eq!(queue.pop(now).unwrap()[0], 3.0);
        assert!(queue.pop(now).is_none());
    }

    #[test]
    fn prebuffer_timeout_primes_when_audio_arrives_slowly() {
        let now = Instant::now();
        let mut queue = PcmQueue::new(4, 3, Duration::from_millis(5));
        queue.push(pcm(7.0, 4), now);
        assert!(queue.pop(now).is_none(), "timeout has not elapsed");
        assert_eq!(queue.pop(now + Duration::from_millis(10)).unwrap()[0], 7.0);
    }

    #[test]
    fn prebuffer_overflow_drops_oldest_and_counts_samples() {
        let now = Instant::now();
        let mut queue = PcmQueue::new(2, 1, Duration::from_secs(60));
        queue.push(pcm(1.0, 3), now);
        queue.push(pcm(2.0, 4), now);
        assert!(
            queue.push(pcm(3.0, 5), now),
            "third frame evicts the oldest"
        );
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.dropped_frames(), 1);
        assert_eq!(queue.dropped_samples(), 3);
        assert_eq!(queue.pop(now).unwrap()[0], 2.0);
        assert_eq!(queue.pop(now).unwrap()[0], 3.0);
    }

    #[test]
    fn reset_clears_frames_and_rearms_prebuffer() {
        let now = Instant::now();
        let mut queue = PcmQueue::new(4, 2, Duration::from_secs(60));
        queue.push(pcm(1.0, 4), now);
        queue.push(pcm(2.0, 4), now);
        assert!(queue.pop(now).is_some());
        queue.reset();
        assert!(queue.is_empty());
        queue.push(pcm(9.0, 4), now);
        assert!(
            queue.pop(now).is_none(),
            "one frame is below the re-armed gate"
        );
    }

    #[test]
    fn stats_account_bitrate_decode_errors_and_timestamp_loss() {
        let t0 = Instant::now();
        let mut stats = AudioStats::default();
        stats.record_packet(1000, t0);
        stats.record_decoded_frame(960);
        stats.record_timing(0, 960);
        assert_eq!(stats.update_bitrate(t0 + Duration::from_secs(1)), 8);
        assert_eq!(stats.lost_us, 0);
        stats.record_packet(500, t0 + Duration::from_secs(1));
        stats.record_timing(20_000, 960);
        assert_eq!(stats.lost_us, 0, "contiguous 20 ms packets are not loss");
        stats.record_packet(500, t0 + Duration::from_secs(1));
        stats.record_timing(60_000, 960);
        assert_eq!(stats.lost_us, 20_000, "a missing 20 ms packet is reported");
        assert_eq!(stats.loss_events, 1);
        assert_eq!(stats.packets, 3);
        assert_eq!(stats.bytes, 2000);
        assert_eq!(stats.pcm_frames, 1);
        assert_eq!(stats.samples, 960);
        stats.break_continuity();
        stats.record_timing(200_000, 960);
        assert_eq!(stats.lost_us, 20_000, "resets do not invent a loss gap");
        stats.decode_errors += 1;
        assert_eq!(stats.decode_errors, 1);
    }

    #[test]
    fn wav_file_sink_writes_header_pcm_and_finalizes_sizes() {
        let path = std::env::temp_dir().join(format!(
            "shuttercast-audio-{}-{}.wav",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        {
            let mut sink = WavFileSink::new(&path).unwrap();
            sink.write(&[0.0, 0.5, -0.5, 1.5, f32::NAN]).unwrap();
            sink.finish();
        }
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(bytes.len(), WAV_HEADER_LEN + 5 * 2);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            (bytes.len() - 8) as u32
        );
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 10);
        let samples: Vec<i16> = bytes[WAV_HEADER_LEN..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| i16::from_le_bytes(*pair))
            .collect();
        assert_eq!(samples[0], 0);
        assert_eq!(samples[1], sample_to_i16(0.5));
        assert_eq!(samples[2], sample_to_i16(-0.5));
        assert_eq!(samples[3], i16::MAX, "samples are clamped");
        assert_eq!(samples[4], 0, "non-finite samples become silence");
    }

    #[test]
    fn unknown_or_unavailable_sinks_fall_back_to_null() {
        let (mut sink, label) = open_configured_sink("null", "");
        assert_eq!(label, "null");
        sink.write(&[0.0; 4]).unwrap();
        sink.finish();
        let (_, label) = open_configured_sink("file", "");
        assert!(label.starts_with("null"), "missing path falls back safely");
        let missing_dir = std::env::temp_dir().join("shuttercast-no-such-dir/file.wav");
        let (_, label) = open_sink("file", Some(&missing_dir));
        assert!(
            label.starts_with("null"),
            "unwritable path falls back safely"
        );
    }
}
