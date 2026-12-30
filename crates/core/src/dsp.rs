//! Pure, deterministic mono audio effects for the desktop audio settings.
//!
//! Everything in this module operates on mono `f32` frames at [`SAMPLE_RATE`]
//! (48 kHz). Effects are dependency-free, allocate their delay memory up front
//! and expose both frame-at-a-time (`process_frame`) and in-place buffer
//! (`process`) APIs through [`AudioEffect`].
//!
//! Parameters are sanitized on construction/update: non-finite values fall back
//! to defaults and out-of-range values are clamped, so audio processing never
//! needs to special-case bad UI input. Changing parameters takes effect
//! immediately; delay-based effects do not crossfade when a delay length or
//! reverb room size changes.

use std::f32::consts::TAU;

/// Processing sample rate in Hz. All time/frequency parameters assume this.
pub const SAMPLE_RATE: u32 = 48_000;
/// Processing sample rate as `f32`.
pub const SAMPLE_RATE_F32: f32 = SAMPLE_RATE as f32;
/// Highest usable frequency for filters (just below Nyquist).
pub const MAX_FILTER_HZ: f32 = SAMPLE_RATE_F32 * 0.49;
/// Maximum delay time accepted by [`Delay`] and [`Echo`], in milliseconds.
pub const MAX_DELAY_MS: f32 = 2_000.0;
/// Default seed used by [`NoiseFloor`] when no explicit seed is given.
pub const DEFAULT_NOISE_SEED: u32 = 0x9E37_79B9;

/// Convert decibels to a linear amplitude. `NEG_INFINITY` maps to `0.0`.
pub fn db_to_linear(db: f32) -> f32 {
    if db.is_nan() {
        return 1.0;
    }
    10.0_f32.powf(db / 20.0)
}

/// Convert a linear amplitude to decibels. Non-positive values map to
/// `NEG_INFINITY`.
pub fn linear_to_db(linear: f32) -> f32 {
    if linear <= 0.0 {
        f32::NEG_INFINITY
    } else {
        20.0 * linear.log10()
    }
}

fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

fn clamp_finite(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    finite_or(value, fallback).clamp(min, max)
}

fn ms_to_frames(ms: f32) -> usize {
    let frames = (ms * SAMPLE_RATE_F32 / 1000.0).round();
    if frames.is_finite() {
        frames.max(0.0) as usize
    } else {
        0
    }
}

/// One-pole smoothing coefficient for a time constant in milliseconds.
fn smoothing_coeff(ms: f32, fallback_ms: f32) -> f32 {
    let ms = clamp_finite(ms, 0.01, 10_000.0, fallback_ms);
    let samples = (ms * SAMPLE_RATE_F32 / 1000.0).max(1.0);
    (-1.0 / samples).exp()
}

/// Common interface for all mono effects. `process_frame` consumes one input
/// frame and returns one output frame; effects retain internal state until
/// `reset`.
pub trait AudioEffect: Send {
    /// Process one mono `f32` frame.
    fn process_frame(&mut self, frame: f32) -> f32;

    /// Process a buffer in place.
    fn process(&mut self, frames: &mut [f32]) {
        for frame in frames {
            *frame = self.process_frame(*frame);
        }
    }

    /// Clear all internal state (delays, envelopes, LFO phase, etc.).
    fn reset(&mut self);
}

/// Adds an inherent in-place `process` helper plus the [`AudioEffect`] impl.
macro_rules! impl_audio_effect {
    ($t:ident) => {
        impl $t {
            /// Process a buffer in place.
            pub fn process(&mut self, frames: &mut [f32]) {
                for frame in frames {
                    *frame = self.process_frame(*frame);
                }
            }
        }

        impl AudioEffect for $t {
            fn process_frame(&mut self, frame: f32) -> f32 {
                $t::process_frame(self, frame)
            }

            fn reset(&mut self) {
                $t::reset(self);
            }
        }
    };
}

// ---------------------------------------------------------------------------
// Biquad filters
// ---------------------------------------------------------------------------

/// Normalized biquad coefficients (the transfer function's `a0` is 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiquadCoeffs {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    pub a1: f32,
    pub a2: f32,
}

impl BiquadCoeffs {
    /// Unity-gain passthrough coefficients.
    pub fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }

    /// Normalize raw coefficients by `a0`. Non-finite or degenerate input
    /// yields identity coefficients.
    pub fn normalized(b0: f32, b1: f32, b2: f32, a0: f32, a1: f32, a2: f32) -> Self {
        if !a0.is_finite() || a0.abs() < 1e-12 {
            return Self::identity();
        }
        let inv = 1.0 / a0;
        let coeffs = Self {
            b0: b0 * inv,
            b1: b1 * inv,
            b2: b2 * inv,
            a1: a1 * inv,
            a2: a2 * inv,
        };
        if coeffs.b0.is_finite()
            && coeffs.b1.is_finite()
            && coeffs.b2.is_finite()
            && coeffs.a1.is_finite()
            && coeffs.a2.is_finite()
        {
            coeffs
        } else {
            Self::identity()
        }
    }
}

/// A second-order (biquad) filter using transposed direct form II.
#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    coeffs: BiquadCoeffs,
    z1: f32,
    z2: f32,
}

impl Biquad {
    /// Build a biquad from already-normalized coefficients.
    pub fn from_coeffs(coeffs: BiquadCoeffs) -> Self {
        let valid = coeffs.b0.is_finite()
            && coeffs.b1.is_finite()
            && coeffs.b2.is_finite()
            && coeffs.a1.is_finite()
            && coeffs.a2.is_finite();
        Self {
            coeffs: if valid {
                coeffs
            } else {
                BiquadCoeffs::identity()
            },
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Build a unity-gain passthrough biquad.
    pub fn identity() -> Self {
        Self::from_coeffs(BiquadCoeffs::identity())
    }

    /// Peaking EQ band from the RBJ cookbook. At `freq_hz` the gain is
    /// `gain_db`.
    pub fn peaking(freq_hz: f32, q: f32, gain_db: f32) -> Self {
        let freq = clamp_finite(freq_hz, 20.0, MAX_FILTER_HZ, 1_000.0);
        let q = clamp_finite(q, 0.1, 20.0, 0.9);
        let gain_db = clamp_finite(gain_db, -24.0, 24.0, 0.0);
        let a = 10.0_f32.powf(gain_db / 40.0);
        let w0 = TAU * freq / SAMPLE_RATE_F32;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;

        Self::from_coeffs(BiquadCoeffs::normalized(b0, b1, b2, a0, a1, a2))
    }

    /// Low shelf with the standard RBJ slope of 1.0.
    pub fn low_shelf(freq_hz: f32, gain_db: f32) -> Self {
        Self::low_shelf_with_slope(freq_hz, gain_db, 1.0)
    }

    /// Low shelf with an explicit RBJ shelf slope (`0.1..=2.0`).
    pub fn low_shelf_with_slope(freq_hz: f32, gain_db: f32, slope: f32) -> Self {
        let freq = clamp_finite(freq_hz, 20.0, MAX_FILTER_HZ, 120.0);
        let gain_db = clamp_finite(gain_db, -24.0, 24.0, 0.0);
        let slope = clamp_finite(slope, 0.1, 2.0, 1.0);
        let a = 10.0_f32.powf(gain_db / 40.0);
        let w0 = TAU * freq / SAMPLE_RATE_F32;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let radicand = ((a + 1.0 / a) * (1.0 / slope - 1.0) + 2.0).max(0.0);
        let alpha = sin_w0 / 2.0 * radicand.sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha;

        Self::from_coeffs(BiquadCoeffs::normalized(b0, b1, b2, a0, a1, a2))
    }

    /// High shelf with the standard RBJ slope of 1.0.
    pub fn high_shelf(freq_hz: f32, gain_db: f32) -> Self {
        Self::high_shelf_with_slope(freq_hz, gain_db, 1.0)
    }

    /// High shelf with an explicit RBJ shelf slope (`0.1..=2.0`).
    pub fn high_shelf_with_slope(freq_hz: f32, gain_db: f32, slope: f32) -> Self {
        let freq = clamp_finite(freq_hz, 20.0, MAX_FILTER_HZ, 8_000.0);
        let gain_db = clamp_finite(gain_db, -24.0, 24.0, 0.0);
        let slope = clamp_finite(slope, 0.1, 2.0, 1.0);
        let a = 10.0_f32.powf(gain_db / 40.0);
        let w0 = TAU * freq / SAMPLE_RATE_F32;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let radicand = ((a + 1.0 / a) * (1.0 / slope - 1.0) + 2.0).max(0.0);
        let alpha = sin_w0 / 2.0 * radicand.sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha;

        Self::from_coeffs(BiquadCoeffs::normalized(b0, b1, b2, a0, a1, a2))
    }

    /// Second-order low-pass filter.
    pub fn low_pass(freq_hz: f32, q: f32) -> Self {
        let freq = clamp_finite(freq_hz, 20.0, MAX_FILTER_HZ, 2_000.0);
        let q = clamp_finite(q, 0.1, 20.0, 0.707);
        let w0 = TAU * freq / SAMPLE_RATE_F32;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);

        let b0 = (1.0 - cos_w0) * 0.5;
        let b1 = 1.0 - cos_w0;
        let b2 = b0;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self::from_coeffs(BiquadCoeffs::normalized(b0, b1, b2, a0, a1, a2))
    }

    /// Second-order high-pass filter.
    pub fn high_pass(freq_hz: f32, q: f32) -> Self {
        let freq = clamp_finite(freq_hz, 20.0, MAX_FILTER_HZ, 80.0);
        let q = clamp_finite(q, 0.1, 20.0, 0.707);
        let w0 = TAU * freq / SAMPLE_RATE_F32;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);

        let b0 = (1.0 + cos_w0) * 0.5;
        let b1 = -(1.0 + cos_w0);
        let b2 = b0;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self::from_coeffs(BiquadCoeffs::normalized(b0, b1, b2, a0, a1, a2))
    }

    /// Current normalized coefficients.
    pub fn coeffs(&self) -> BiquadCoeffs {
        self.coeffs
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        let x = frame;
        let y = self.coeffs.b0 * x + self.z1;
        self.z1 = self.coeffs.b1 * x - self.coeffs.a1 * y + self.z2;
        self.z2 = self.coeffs.b2 * x - self.coeffs.a2 * y;
        y
    }

    /// Clear filter history.
    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

impl_audio_effect!(Biquad);

// ---------------------------------------------------------------------------
// Parametric EQ
// ---------------------------------------------------------------------------

/// Parameters for [`ParametricEq`]: optional high-pass/low-pass plus a low
/// shelf, peaking band and high shelf.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqParams {
    /// High-pass cutoff; `None` disables the high-pass stage.
    pub high_pass_hz: Option<f32>,
    pub low_shelf_hz: f32,
    pub low_shelf_db: f32,
    pub peak_hz: f32,
    pub peak_q: f32,
    pub peak_db: f32,
    pub high_shelf_hz: f32,
    pub high_shelf_db: f32,
    /// Low-pass cutoff; `None` disables the low-pass stage.
    pub low_pass_hz: Option<f32>,
}

impl Default for EqParams {
    fn default() -> Self {
        Self {
            high_pass_hz: None,
            low_shelf_hz: 120.0,
            low_shelf_db: 0.0,
            peak_hz: 1_000.0,
            peak_q: 0.9,
            peak_db: 0.0,
            high_shelf_hz: 8_000.0,
            high_shelf_db: 0.0,
            low_pass_hz: None,
        }
    }
}

impl EqParams {
    /// Build EQ parameters from a named preset.
    pub fn from_preset(preset: EqPreset) -> Self {
        preset.params()
    }

    fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            high_pass_hz: self
                .high_pass_hz
                .map(|f| clamp_finite(f, 20.0, MAX_FILTER_HZ, 80.0)),
            low_shelf_hz: clamp_finite(
                self.low_shelf_hz,
                20.0,
                MAX_FILTER_HZ,
                defaults.low_shelf_hz,
            ),
            low_shelf_db: clamp_finite(self.low_shelf_db, -24.0, 24.0, defaults.low_shelf_db),
            peak_hz: clamp_finite(self.peak_hz, 20.0, MAX_FILTER_HZ, defaults.peak_hz),
            peak_q: clamp_finite(self.peak_q, 0.1, 20.0, defaults.peak_q),
            peak_db: clamp_finite(self.peak_db, -24.0, 24.0, defaults.peak_db),
            high_shelf_hz: clamp_finite(
                self.high_shelf_hz,
                20.0,
                MAX_FILTER_HZ,
                defaults.high_shelf_hz,
            ),
            high_shelf_db: clamp_finite(self.high_shelf_db, -24.0, 24.0, defaults.high_shelf_db),
            low_pass_hz: self
                .low_pass_hz
                .map(|f| clamp_finite(f, 20.0, MAX_FILTER_HZ, 16_000.0)),
        }
    }
}

/// Named EQ presets for the desktop audio settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EqPreset {
    Flat,
    Voice,
    Podcast,
    BassBoost,
    TrebleBoost,
    Warm,
    Bright,
    Telephone,
}

impl EqPreset {
    /// Parameters for this preset.
    pub fn params(self) -> EqParams {
        let flat = EqParams::default();
        match self {
            EqPreset::Flat => flat,
            EqPreset::Voice => EqParams {
                high_pass_hz: Some(80.0),
                low_shelf_hz: 150.0,
                low_shelf_db: -2.0,
                peak_hz: 1_800.0,
                peak_q: 0.9,
                peak_db: 3.5,
                high_shelf_hz: 6_500.0,
                high_shelf_db: 1.5,
                low_pass_hz: None,
            },
            EqPreset::Podcast => EqParams {
                high_pass_hz: Some(70.0),
                low_shelf_hz: 140.0,
                low_shelf_db: -1.0,
                peak_hz: 3_200.0,
                peak_q: 1.0,
                peak_db: 3.0,
                high_shelf_hz: 9_000.0,
                high_shelf_db: 1.5,
                low_pass_hz: Some(16_000.0),
            },
            EqPreset::BassBoost => EqParams {
                low_shelf_hz: 100.0,
                low_shelf_db: 6.0,
                ..flat
            },
            EqPreset::TrebleBoost => EqParams {
                high_shelf_hz: 6_000.0,
                high_shelf_db: 6.0,
                ..flat
            },
            EqPreset::Warm => EqParams {
                low_shelf_hz: 200.0,
                low_shelf_db: 3.5,
                peak_hz: 350.0,
                peak_q: 0.8,
                peak_db: 1.5,
                high_shelf_hz: 5_000.0,
                high_shelf_db: -2.5,
                ..flat
            },
            EqPreset::Bright => EqParams {
                high_pass_hz: Some(40.0),
                low_shelf_hz: 120.0,
                low_shelf_db: -1.0,
                peak_hz: 2_500.0,
                peak_q: 0.9,
                peak_db: 2.5,
                high_shelf_hz: 6_000.0,
                high_shelf_db: 4.0,
                low_pass_hz: None,
            },
            EqPreset::Telephone => EqParams {
                high_pass_hz: Some(300.0),
                low_shelf_hz: 150.0,
                low_shelf_db: 0.0,
                peak_hz: 1_200.0,
                peak_q: 1.2,
                peak_db: 4.0,
                high_shelf_hz: 8_000.0,
                high_shelf_db: -2.0,
                low_pass_hz: Some(3_400.0),
            },
        }
    }
}

/// Five-stage parametric EQ: high-pass, low shelf, peak, high shelf, low-pass.
#[derive(Clone, Debug)]
pub struct ParametricEq {
    params: EqParams,
    high_pass: Option<Biquad>,
    low_shelf: Biquad,
    peak: Biquad,
    high_shelf: Biquad,
    low_pass: Option<Biquad>,
}

impl ParametricEq {
    /// Create an EQ from parameters.
    pub fn new(params: EqParams) -> Self {
        let params = params.sanitized();
        let high_pass = params
            .high_pass_hz
            .map(|hz| Biquad::high_pass(hz, std::f32::consts::FRAC_1_SQRT_2));
        let low_shelf = Biquad::low_shelf(params.low_shelf_hz, params.low_shelf_db);
        let peak = Biquad::peaking(params.peak_hz, params.peak_q, params.peak_db);
        let high_shelf = Biquad::high_shelf(params.high_shelf_hz, params.high_shelf_db);
        let low_pass = params
            .low_pass_hz
            .map(|hz| Biquad::low_pass(hz, std::f32::consts::FRAC_1_SQRT_2));
        Self {
            params,
            high_pass,
            low_shelf,
            peak,
            high_shelf,
            low_pass,
        }
    }

    /// Create an EQ from a named preset.
    pub fn from_preset(preset: EqPreset) -> Self {
        Self::new(preset.params())
    }

    /// Current sanitized parameters.
    pub fn params(&self) -> EqParams {
        self.params
    }

    /// Replace parameters. Filter stage memories are cleared when the
    /// coefficients are rebuilt.
    pub fn set_params(&mut self, params: EqParams) {
        *self = Self::new(params);
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        let mut y = frame;
        if let Some(hp) = &mut self.high_pass {
            y = hp.process_frame(y);
        }
        y = self.low_shelf.process_frame(y);
        y = self.peak.process_frame(y);
        y = self.high_shelf.process_frame(y);
        if let Some(lp) = &mut self.low_pass {
            y = lp.process_frame(y);
        }
        y
    }

    /// Clear all filter memories.
    pub fn reset(&mut self) {
        if let Some(hp) = &mut self.high_pass {
            hp.reset();
        }
        self.low_shelf.reset();
        self.peak.reset();
        self.high_shelf.reset();
        if let Some(lp) = &mut self.low_pass {
            lp.reset();
        }
    }
}

impl_audio_effect!(ParametricEq);

// ---------------------------------------------------------------------------
// Gain
// ---------------------------------------------------------------------------

/// Simple linear gain stage. The gain range is `0.0..=16.0` linear.
#[derive(Clone, Copy, Debug)]
pub struct Gain {
    linear: f32,
}

impl Gain {
    /// Create from a linear gain factor.
    pub fn new_linear(linear: f32) -> Self {
        Self {
            linear: clamp_finite(linear, 0.0, 16.0, 1.0),
        }
    }

    /// Create from a gain in decibels.
    pub fn new_db(db: f32) -> Self {
        let db = clamp_finite(db, -120.0, 24.0, 0.0);
        Self::new_linear(db_to_linear(db))
    }

    /// Set from a linear gain factor.
    pub fn set_linear(&mut self, linear: f32) {
        self.linear = clamp_finite(linear, 0.0, 16.0, 1.0);
    }

    /// Set from decibels.
    pub fn set_db(&mut self, db: f32) {
        let db = clamp_finite(db, -120.0, 24.0, 0.0);
        self.linear = clamp_finite(db_to_linear(db), 0.0, 16.0, 1.0);
    }

    /// Current linear gain.
    pub fn linear(&self) -> f32 {
        self.linear
    }

    /// Current gain in decibels.
    pub fn db(&self) -> f32 {
        linear_to_db(self.linear)
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        frame * self.linear
    }

    /// No state to clear.
    pub fn reset(&mut self) {}
}

impl_audio_effect!(Gain);

// ---------------------------------------------------------------------------
// Delay line and delay effects
// ---------------------------------------------------------------------------

/// Fixed-capacity mono circular delay line.
#[derive(Clone, Debug)]
pub struct DelayLine {
    buffer: Vec<f32>,
    write: usize,
}

impl DelayLine {
    /// Allocate a line that can delay by up to `max_delay_frames`.
    pub fn new(max_delay_frames: usize) -> Self {
        let len = max_delay_frames.max(1) + 1;
        Self {
            buffer: vec![0.0; len],
            write: 0,
        }
    }

    /// Maximum delay supported, in frames.
    pub fn capacity(&self) -> usize {
        self.buffer.len() - 1
    }

    /// Push one frame into the history.
    pub fn push(&mut self, frame: f32) {
        self.buffer[self.write] = frame;
        self.write += 1;
        if self.write == self.buffer.len() {
            self.write = 0;
        }
    }

    /// Read the frame `delay_frames` frames in the past. `0` is not yet
    /// written and returns `0.0`; offsets beyond capacity clamp to capacity.
    pub fn read(&self, delay_frames: usize) -> f32 {
        if delay_frames == 0 {
            return 0.0;
        }
        let len = self.buffer.len();
        let delay = delay_frames.min(len - 1);
        let idx = (self.write + len - delay) % len;
        self.buffer[idx]
    }

    /// Read with fractional delay (linear interpolation). Delays below one
    /// sample clamp to one sample.
    pub fn read_linear(&self, delay_frames: f32) -> f32 {
        let max_delay = (self.buffer.len() - 1) as f32;
        let delay = if delay_frames.is_finite() {
            delay_frames.clamp(1.0, max_delay)
        } else {
            1.0
        };
        let base = delay.floor() as usize;
        let frac = delay - base as f32;
        let a = self.read(base);
        let b = self.read(base + 1);
        a + (b - a) * frac
    }

    /// Process one frame with an integer delay: read the delayed frame, then
    /// push `frame`. A zero delay is a bypass.
    pub fn process(&mut self, frame: f32, delay_frames: usize) -> f32 {
        if delay_frames == 0 {
            self.push(frame);
            return frame;
        }
        let out = self.read(delay_frames);
        self.push(frame);
        out
    }

    /// Clear history and reset the write position.
    pub fn clear(&mut self) {
        self.buffer.fill(0.0);
        self.write = 0;
    }
}

/// Parameters for a simple wet/dry delay with no feedback.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DelayParams {
    /// Delay time in milliseconds (`0..=2000`).
    pub delay_ms: f32,
    /// Wet mix (`0` dry only, `1` wet only).
    pub mix: f32,
}

impl Default for DelayParams {
    fn default() -> Self {
        Self {
            delay_ms: 250.0,
            mix: 0.35,
        }
    }
}

impl DelayParams {
    fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            delay_ms: clamp_finite(self.delay_ms, 0.0, MAX_DELAY_MS, defaults.delay_ms),
            mix: clamp_finite(self.mix, 0.0, 1.0, defaults.mix),
        }
    }
}

/// Simple single-tap delay with dry/wet mix and no feedback.
#[derive(Clone, Debug)]
pub struct Delay {
    params: DelayParams,
    line: DelayLine,
    delay_frames: usize,
}

impl Delay {
    /// Create a delay effect.
    pub fn new(params: DelayParams) -> Self {
        let params = params.sanitized();
        let mut delay = Self {
            params,
            line: DelayLine::new(ms_to_frames(MAX_DELAY_MS)),
            delay_frames: 0,
        };
        delay.delay_frames = ms_to_frames(params.delay_ms);
        delay
    }

    /// Current sanitized parameters.
    pub fn params(&self) -> DelayParams {
        self.params
    }

    /// Replace parameters.
    pub fn set_params(&mut self, params: DelayParams) {
        self.params = params.sanitized();
        self.delay_frames = ms_to_frames(self.params.delay_ms);
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        let delayed = self.line.process(frame, self.delay_frames);
        let mix = self.params.mix;
        frame * (1.0 - mix) + delayed * mix
    }

    /// Clear delay history.
    pub fn reset(&mut self) {
        self.line.clear();
    }
}

impl_audio_effect!(Delay);

/// Parameters for a feedback echo.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EchoParams {
    /// Delay time in milliseconds (`1..=2000`).
    pub delay_ms: f32,
    /// Feedback amount (`0..=0.95`).
    pub feedback: f32,
    /// Wet mix (`0..=1`).
    pub mix: f32,
}

impl Default for EchoParams {
    fn default() -> Self {
        Self {
            delay_ms: 250.0,
            feedback: 0.35,
            mix: 0.35,
        }
    }
}

impl EchoParams {
    fn sanitized(self, max_delay_ms: f32) -> Self {
        let defaults = Self::default();
        Self {
            delay_ms: clamp_finite(
                self.delay_ms,
                1.0,
                max_delay_ms,
                defaults.delay_ms.min(max_delay_ms),
            ),
            feedback: clamp_finite(self.feedback, 0.0, 0.95, defaults.feedback),
            mix: clamp_finite(self.mix, 0.0, 1.0, defaults.mix),
        }
    }
}

/// Feedback echo / delay effect with repeated decaying taps.
#[derive(Clone, Debug)]
pub struct Echo {
    params: EchoParams,
    line: DelayLine,
    delay_frames: usize,
    max_delay_ms: f32,
}

impl Echo {
    /// Create an echo effect with the full 2 second maximum delay.
    pub fn new(params: EchoParams) -> Self {
        Self::with_max_delay(params, MAX_DELAY_MS)
    }

    fn with_max_delay(params: EchoParams, max_delay_ms: f32) -> Self {
        let max_delay_ms = clamp_finite(max_delay_ms, 1.0, MAX_DELAY_MS, MAX_DELAY_MS);
        let params = params.sanitized(max_delay_ms);
        let delay_frames = ms_to_frames(params.delay_ms);
        Self {
            params,
            line: DelayLine::new(ms_to_frames(max_delay_ms)),
            delay_frames,
            max_delay_ms,
        }
    }

    /// Current sanitized parameters.
    pub fn params(&self) -> EchoParams {
        self.params
    }

    /// Replace parameters.
    pub fn set_params(&mut self, params: EchoParams) {
        self.params = params.sanitized(self.max_delay_ms);
        self.delay_frames = ms_to_frames(self.params.delay_ms);
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        let delay_frames = self.delay_frames.max(1);
        let delayed = self.line.read(delay_frames);
        self.line.push(frame + delayed * self.params.feedback);
        let mix = self.params.mix;
        frame * (1.0 - mix) + delayed * mix
    }

    /// Clear echo history.
    pub fn reset(&mut self) {
        self.line.clear();
    }
}

impl_audio_effect!(Echo);

/// Parameters for a slapback echo (short single-tap style echo).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlapbackParams {
    /// Delay time in milliseconds (`20..=250`).
    pub delay_ms: f32,
    /// Feedback amount (`0..=0.5`).
    pub feedback: f32,
    /// Wet mix (`0..=1`).
    pub mix: f32,
}

impl Default for SlapbackParams {
    fn default() -> Self {
        Self {
            delay_ms: 90.0,
            feedback: 0.0,
            mix: 0.25,
        }
    }
}

impl SlapbackParams {
    /// Build slapback parameters from a named preset.
    pub fn from_preset(preset: SlapbackPreset) -> Self {
        preset.params()
    }

    fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            delay_ms: clamp_finite(self.delay_ms, 20.0, 250.0, defaults.delay_ms),
            feedback: clamp_finite(self.feedback, 0.0, 0.5, defaults.feedback),
            mix: clamp_finite(self.mix, 0.0, 1.0, defaults.mix),
        }
    }
}

/// Named slapback presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlapbackPreset {
    Classic,
    Tight,
    Long,
}

impl SlapbackPreset {
    /// Parameters for this preset.
    pub fn params(self) -> SlapbackParams {
        match self {
            SlapbackPreset::Classic => SlapbackParams {
                delay_ms: 90.0,
                feedback: 0.0,
                mix: 0.25,
            },
            SlapbackPreset::Tight => SlapbackParams {
                delay_ms: 60.0,
                feedback: 0.0,
                mix: 0.2,
            },
            SlapbackPreset::Long => SlapbackParams {
                delay_ms: 140.0,
                feedback: 0.0,
                mix: 0.3,
            },
        }
    }
}

/// Short, early-reflection style echo for a thicker voice.
#[derive(Clone, Debug)]
pub struct Slapback {
    params: SlapbackParams,
    inner: Echo,
}

impl Slapback {
    /// Create a slapback effect.
    pub fn new(params: SlapbackParams) -> Self {
        let params = params.sanitized();
        let inner = Echo::with_max_delay(
            EchoParams {
                delay_ms: params.delay_ms,
                feedback: params.feedback,
                mix: params.mix,
            },
            250.0,
        );
        Self { params, inner }
    }

    /// Create from a named preset.
    pub fn from_preset(preset: SlapbackPreset) -> Self {
        Self::new(preset.params())
    }

    /// Current sanitized parameters.
    pub fn params(&self) -> SlapbackParams {
        self.params
    }

    /// Replace parameters.
    pub fn set_params(&mut self, params: SlapbackParams) {
        self.params = params.sanitized();
        self.inner.set_params(EchoParams {
            delay_ms: self.params.delay_ms,
            feedback: self.params.feedback,
            mix: self.params.mix,
        });
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        self.inner.process_frame(frame)
    }

    /// Clear echo history.
    pub fn reset(&mut self) {
        self.inner.reset();
    }
}

impl_audio_effect!(Slapback);

// ---------------------------------------------------------------------------
// Reverb
// ---------------------------------------------------------------------------

const REVERB_COMB_BASE: [usize; 4] = [1_687, 1_752, 1_615, 1_541];
const REVERB_ALLPASS_BASE: [usize; 2] = [605, 480];
const REVERB_MAX_ROOM_SCALE: f32 = 1.5;
const REVERB_INPUT_GAIN: f32 = 0.25;

/// Parameters for the Schroeder/Freeverb-style mono reverb.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReverbParams {
    /// Room size (`0..=1`): scales comb lengths and decay time.
    pub room_size: f32,
    /// High-frequency damping in the feedback path (`0..=1`).
    pub damping: f32,
    /// Wet mix (`0..=1`).
    pub mix: f32,
}

impl Default for ReverbParams {
    fn default() -> Self {
        Self {
            room_size: 0.5,
            damping: 0.5,
            mix: 0.25,
        }
    }
}

impl ReverbParams {
    /// Build reverb parameters from a named preset.
    pub fn from_preset(preset: ReverbPreset) -> Self {
        preset.params()
    }

    fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            room_size: clamp_finite(self.room_size, 0.0, 1.0, defaults.room_size),
            damping: clamp_finite(self.damping, 0.0, 1.0, defaults.damping),
            mix: clamp_finite(self.mix, 0.0, 1.0, defaults.mix),
        }
    }
}

/// Named reverb presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReverbPreset {
    Room,
    Hall,
    Plate,
}

impl ReverbPreset {
    /// Parameters for this preset.
    pub fn params(self) -> ReverbParams {
        match self {
            ReverbPreset::Room => ReverbParams {
                room_size: 0.35,
                damping: 0.6,
                mix: 0.22,
            },
            ReverbPreset::Hall => ReverbParams {
                room_size: 0.85,
                damping: 0.4,
                mix: 0.32,
            },
            ReverbPreset::Plate => ReverbParams {
                room_size: 0.55,
                damping: 0.2,
                mix: 0.3,
            },
        }
    }
}

#[derive(Clone, Debug)]
struct Comb {
    line: DelayLine,
    filter: f32,
}

impl Comb {
    fn new(max_delay_frames: usize) -> Self {
        Self {
            line: DelayLine::new(max_delay_frames),
            filter: 0.0,
        }
    }

    fn process(&mut self, input: f32, delay_frames: usize, feedback: f32, damp: f32) -> f32 {
        let delayed = self.line.read(delay_frames);
        self.filter = delayed * (1.0 - damp) + self.filter * damp;
        self.line.push(input + self.filter * feedback);
        delayed
    }

    fn reset(&mut self) {
        self.line.clear();
        self.filter = 0.0;
    }
}

#[derive(Clone, Debug)]
struct Allpass {
    line: DelayLine,
    delay_frames: usize,
}

impl Allpass {
    fn new(delay_frames: usize) -> Self {
        Self {
            line: DelayLine::new(delay_frames),
            delay_frames,
        }
    }

    fn process(&mut self, input: f32) -> f32 {
        let delayed = self.line.read(self.delay_frames);
        self.line.push(input + delayed * 0.5);
        delayed - input
    }

    fn reset(&mut self) {
        self.line.clear();
    }
}

/// Mono reverb using four parallel comb filters feeding two series allpass
/// filters (a compact Schroeder/Freeverb topology).
#[derive(Clone, Debug)]
pub struct Reverb {
    params: ReverbParams,
    combs: [Comb; 4],
    allpasses: [Allpass; 2],
    comb_delays: [usize; 4],
    feedback: f32,
    damp: f32,
}

impl Reverb {
    /// Create a reverb.
    pub fn new(params: ReverbParams) -> Self {
        let combs: [Comb; 4] = std::array::from_fn(|i| {
            let max_len = (REVERB_COMB_BASE[i] as f32 * REVERB_MAX_ROOM_SCALE).ceil() as usize;
            Comb::new(max_len)
        });
        let allpasses: [Allpass; 2] = std::array::from_fn(|i| Allpass::new(REVERB_ALLPASS_BASE[i]));
        let mut reverb = Self {
            params: ReverbParams::default(),
            combs,
            allpasses,
            comb_delays: [1; 4],
            feedback: 0.7,
            damp: 0.0,
        };
        reverb.set_params(params);
        reverb
    }

    /// Create from a named preset.
    pub fn from_preset(preset: ReverbPreset) -> Self {
        Self::new(preset.params())
    }

    /// Current sanitized parameters.
    pub fn params(&self) -> ReverbParams {
        self.params
    }

    /// Replace parameters. Delay lengths and feedback change immediately;
    /// existing tail state is kept.
    pub fn set_params(&mut self, params: ReverbParams) {
        let params = params.sanitized();
        self.params = params;
        let scale = 0.5 + params.room_size;
        for (slot, &base) in self.comb_delays.iter_mut().zip(REVERB_COMB_BASE.iter()) {
            let max_len = (base as f32 * REVERB_MAX_ROOM_SCALE).ceil() as usize;
            *slot = ((base as f32 * scale).round() as usize).clamp(1, max_len);
        }
        self.feedback = 0.70 + 0.22 * params.room_size;
        self.damp = params.damping * 0.9;
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        let input = frame * REVERB_INPUT_GAIN;
        let mut wet = 0.0;
        for (comb, &delay) in self.combs.iter_mut().zip(self.comb_delays.iter()) {
            wet += comb.process(input, delay, self.feedback, self.damp);
        }
        for allpass in &mut self.allpasses {
            wet = allpass.process(wet);
        }
        let mix = self.params.mix;
        frame * (1.0 - mix) + wet * mix
    }

    /// Clear all comb and allpass delay lines.
    pub fn reset(&mut self) {
        for comb in &mut self.combs {
            comb.reset();
        }
        for allpass in &mut self.allpasses {
            allpass.reset();
        }
    }
}

impl_audio_effect!(Reverb);

// ---------------------------------------------------------------------------
// Chorus
// ---------------------------------------------------------------------------

const CHORUS_MAX_DELAY_MS: f32 = 40.0;

/// Parameters for a mono chorus effect.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChorusParams {
    /// LFO rate in Hz (`0.01..=10`).
    pub rate_hz: f32,
    /// Center delay in milliseconds (`1..=38`).
    pub delay_ms: f32,
    /// Delay modulation depth in milliseconds.
    pub depth_ms: f32,
    /// Wet mix (`0..=1`).
    pub mix: f32,
}

impl Default for ChorusParams {
    fn default() -> Self {
        Self {
            rate_hz: 0.6,
            delay_ms: 12.0,
            depth_ms: 3.0,
            mix: 0.35,
        }
    }
}

impl ChorusParams {
    /// Build chorus parameters from a named preset.
    pub fn from_preset(preset: ChorusPreset) -> Self {
        preset.params()
    }

    fn sanitized(self) -> Self {
        let defaults = Self::default();
        let rate_hz = clamp_finite(self.rate_hz, 0.01, 10.0, defaults.rate_hz);
        let delay_ms = clamp_finite(
            self.delay_ms,
            1.0,
            CHORUS_MAX_DELAY_MS - 2.0,
            defaults.delay_ms,
        );
        let max_depth = (delay_ms - 0.1).min(CHORUS_MAX_DELAY_MS - delay_ms);
        let depth_ms = clamp_finite(self.depth_ms, 0.0, max_depth.max(0.0), defaults.depth_ms);
        let mix = clamp_finite(self.mix, 0.0, 1.0, defaults.mix);
        Self {
            rate_hz,
            delay_ms,
            depth_ms,
            mix,
        }
    }
}

/// Named chorus presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChorusPreset {
    Subtle,
    Classic,
    Deep,
}

impl ChorusPreset {
    /// Parameters for this preset.
    pub fn params(self) -> ChorusParams {
        match self {
            ChorusPreset::Subtle => ChorusParams {
                rate_hz: 0.4,
                delay_ms: 9.0,
                depth_ms: 2.0,
                mix: 0.25,
            },
            ChorusPreset::Classic => ChorusParams::default(),
            ChorusPreset::Deep => ChorusParams {
                rate_hz: 0.8,
                delay_ms: 16.0,
                depth_ms: 5.0,
                mix: 0.45,
            },
        }
    }
}

/// Mono chorus: a sine-modulated fractional delay mixed with the dry signal.
#[derive(Clone, Debug)]
pub struct Chorus {
    params: ChorusParams,
    line: DelayLine,
    phase: f32,
}

impl Chorus {
    /// Create a chorus effect.
    pub fn new(params: ChorusParams) -> Self {
        let params = params.sanitized();
        Self {
            params,
            line: DelayLine::new(ms_to_frames(CHORUS_MAX_DELAY_MS).max(1)),
            phase: 0.0,
        }
    }

    /// Create from a named preset.
    pub fn from_preset(preset: ChorusPreset) -> Self {
        Self::new(preset.params())
    }

    /// Current sanitized parameters.
    pub fn params(&self) -> ChorusParams {
        self.params
    }

    /// Replace parameters. LFO phase and delay contents are preserved.
    pub fn set_params(&mut self, params: ChorusParams) {
        self.params = params.sanitized();
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        let lfo = (TAU * self.phase).sin();
        let delay_ms = (self.params.delay_ms + self.params.depth_ms * lfo)
            .max(0.1)
            .min(CHORUS_MAX_DELAY_MS);
        let delay_frames = (delay_ms * SAMPLE_RATE_F32 / 1000.0).max(1.0);
        let wet = self.line.read_linear(delay_frames);
        self.line.push(frame);

        self.phase += self.params.rate_hz / SAMPLE_RATE_F32;
        if self.phase >= 1.0 {
            self.phase -= self.phase.floor();
        }

        let mix = self.params.mix;
        frame * (1.0 - mix) + wet * mix
    }

    /// Clear delay contents and reset LFO phase.
    pub fn reset(&mut self) {
        self.line.clear();
        self.phase = 0.0;
    }
}

impl_audio_effect!(Chorus);

// ---------------------------------------------------------------------------
// Distortion
// ---------------------------------------------------------------------------

/// Waveshaping curve used by [`Distortion`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DistortionMode {
    /// `tanh` soft clipping.
    #[default]
    Soft,
    /// Hard clipping at the rails.
    Hard,
}

/// Parameters for [`Distortion`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DistortionParams {
    /// Input drive in decibels (`0..=48`).
    pub drive_db: f32,
    /// Post-shaping output trim in decibels (`-48..=24`).
    pub output_db: f32,
    /// Wet mix (`0..=1`).
    pub mix: f32,
    pub mode: DistortionMode,
}

impl Default for DistortionParams {
    fn default() -> Self {
        Self {
            drive_db: 12.0,
            output_db: 0.0,
            mix: 1.0,
            mode: DistortionMode::Soft,
        }
    }
}

impl DistortionParams {
    /// Build distortion parameters from a named preset.
    pub fn from_preset(preset: DistortionPreset) -> Self {
        preset.params()
    }

    fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            drive_db: clamp_finite(self.drive_db, 0.0, 48.0, defaults.drive_db),
            output_db: clamp_finite(self.output_db, -48.0, 24.0, defaults.output_db),
            mix: clamp_finite(self.mix, 0.0, 1.0, defaults.mix),
            mode: self.mode,
        }
    }
}

/// Named distortion presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistortionPreset {
    Warm,
    Crunch,
    Fuzz,
}

impl DistortionPreset {
    /// Parameters for this preset.
    pub fn params(self) -> DistortionParams {
        match self {
            DistortionPreset::Warm => DistortionParams {
                drive_db: 8.0,
                output_db: -2.0,
                mix: 0.7,
                mode: DistortionMode::Soft,
            },
            DistortionPreset::Crunch => DistortionParams {
                drive_db: 18.0,
                output_db: -6.0,
                mix: 1.0,
                mode: DistortionMode::Soft,
            },
            DistortionPreset::Fuzz => DistortionParams {
                drive_db: 32.0,
                output_db: -10.0,
                mix: 1.0,
                mode: DistortionMode::Hard,
            },
        }
    }
}

/// Simple soft/hard clipping distortion with dry/wet mix.
#[derive(Clone, Copy, Debug)]
pub struct Distortion {
    params: DistortionParams,
    drive: f32,
    output: f32,
}

impl Distortion {
    /// Create a distortion effect.
    pub fn new(params: DistortionParams) -> Self {
        let params = params.sanitized();
        Self {
            params,
            drive: db_to_linear(params.drive_db),
            output: db_to_linear(params.output_db),
        }
    }

    /// Create from a named preset.
    pub fn from_preset(preset: DistortionPreset) -> Self {
        Self::new(preset.params())
    }

    /// Current sanitized parameters.
    pub fn params(&self) -> DistortionParams {
        self.params
    }

    /// Replace parameters.
    pub fn set_params(&mut self, params: DistortionParams) {
        let params = params.sanitized();
        self.params = params;
        self.drive = db_to_linear(params.drive_db);
        self.output = db_to_linear(params.output_db);
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        let driven = frame * self.drive;
        let shaped = match self.params.mode {
            DistortionMode::Soft => driven.tanh(),
            DistortionMode::Hard => driven.clamp(-1.0, 1.0),
        };
        let wet = shaped * self.output;
        frame * (1.0 - self.params.mix) + wet * self.params.mix
    }

    /// No state to clear.
    pub fn reset(&mut self) {}
}

impl_audio_effect!(Distortion);

// ---------------------------------------------------------------------------
// Compressor and limiter
// ---------------------------------------------------------------------------

/// Parameters for a feed-forward peak compressor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompressorParams {
    /// Threshold in dBFS (`-80..=0`).
    pub threshold_db: f32,
    /// Compression ratio (`1..=30`).
    pub ratio: f32,
    /// Envelope attack time in milliseconds.
    pub attack_ms: f32,
    /// Envelope release time in milliseconds.
    pub release_ms: f32,
    /// Soft-knee width in dB (`0` = hard knee).
    pub knee_db: f32,
    /// Makeup gain in dB.
    pub makeup_db: f32,
}

impl Default for CompressorParams {
    fn default() -> Self {
        Self {
            threshold_db: -18.0,
            ratio: 4.0,
            attack_ms: 5.0,
            release_ms: 80.0,
            knee_db: 6.0,
            makeup_db: 0.0,
        }
    }
}

impl CompressorParams {
    /// Build compressor parameters from a named preset.
    pub fn from_preset(preset: CompressorPreset) -> Self {
        preset.params()
    }

    fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            threshold_db: clamp_finite(self.threshold_db, -80.0, 0.0, defaults.threshold_db),
            ratio: clamp_finite(self.ratio, 1.0, 30.0, defaults.ratio),
            attack_ms: clamp_finite(self.attack_ms, 0.05, 1_000.0, defaults.attack_ms),
            release_ms: clamp_finite(self.release_ms, 1.0, 5_000.0, defaults.release_ms),
            knee_db: clamp_finite(self.knee_db, 0.0, 24.0, defaults.knee_db),
            makeup_db: clamp_finite(self.makeup_db, -24.0, 24.0, defaults.makeup_db),
        }
    }
}

/// Named compressor presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressorPreset {
    Voice,
    Music,
    Broadcast,
}

impl CompressorPreset {
    /// Parameters for this preset.
    pub fn params(self) -> CompressorParams {
        match self {
            CompressorPreset::Voice => CompressorParams {
                threshold_db: -20.0,
                ratio: 3.0,
                attack_ms: 3.0,
                release_ms: 100.0,
                knee_db: 6.0,
                makeup_db: 4.0,
            },
            CompressorPreset::Music => CompressorParams {
                threshold_db: -16.0,
                ratio: 2.0,
                attack_ms: 10.0,
                release_ms: 150.0,
                knee_db: 8.0,
                makeup_db: 2.0,
            },
            CompressorPreset::Broadcast => CompressorParams {
                threshold_db: -24.0,
                ratio: 5.0,
                attack_ms: 2.0,
                release_ms: 80.0,
                knee_db: 4.0,
                makeup_db: 8.0,
            },
        }
    }
}

/// Simple peak-detector compressor with soft knee, makeup gain and metering.
#[derive(Clone, Debug)]
pub struct Compressor {
    params: CompressorParams,
    attack_coeff: f32,
    release_coeff: f32,
    envelope: f32,
    gain_reduction_db: f32,
}

impl Compressor {
    /// Create a compressor.
    pub fn new(params: CompressorParams) -> Self {
        let params = params.sanitized();
        let mut compressor = Self {
            params,
            attack_coeff: 0.0,
            release_coeff: 0.0,
            envelope: 0.0,
            gain_reduction_db: 0.0,
        };
        compressor.update_coeffs();
        compressor
    }

    /// Create from a named preset.
    pub fn from_preset(preset: CompressorPreset) -> Self {
        Self::new(preset.params())
    }

    fn update_coeffs(&mut self) {
        self.attack_coeff = smoothing_coeff(self.params.attack_ms, 5.0);
        self.release_coeff = smoothing_coeff(self.params.release_ms, 80.0);
    }

    /// Current sanitized parameters.
    pub fn params(&self) -> CompressorParams {
        self.params
    }

    /// Replace parameters. Envelope state is kept, meter resets next frame.
    pub fn set_params(&mut self, params: CompressorParams) {
        self.params = params.sanitized();
        self.update_coeffs();
    }

    /// Last frame's gain reduction in dB (non-negative; `0` = no reduction).
    pub fn gain_reduction_db(&self) -> f32 {
        self.gain_reduction_db
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        let peak = frame.abs();
        let coeff = if peak > self.envelope {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        self.envelope = coeff * self.envelope + (1.0 - coeff) * peak;

        let input_db = linear_to_db(self.envelope);
        let over = input_db - self.params.threshold_db;
        let slope = 1.0 - 1.0 / self.params.ratio;
        let reduction_db = if self.params.knee_db > 0.0 {
            let half_knee = self.params.knee_db * 0.5;
            if over <= -half_knee {
                0.0
            } else if over >= half_knee {
                over * slope
            } else {
                let t = over + half_knee;
                slope * t * t / (2.0 * self.params.knee_db)
            }
        } else if over > 0.0 {
            over * slope
        } else {
            0.0
        };

        self.gain_reduction_db = reduction_db;
        let gain_db = self.params.makeup_db - reduction_db;
        frame * db_to_linear(gain_db)
    }

    /// Clear envelope and meter state.
    pub fn reset(&mut self) {
        self.envelope = 0.0;
        self.gain_reduction_db = 0.0;
    }
}

impl_audio_effect!(Compressor);

/// Parameters for a simple zero-latency peak limiter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LimiterParams {
    /// Output ceiling in dBFS (`-60..=0`). The output is clamped to this.
    pub ceiling_db: f32,
    /// Release time in milliseconds (`1..=2000`).
    pub release_ms: f32,
}

impl Default for LimiterParams {
    fn default() -> Self {
        Self {
            ceiling_db: -1.0,
            release_ms: 80.0,
        }
    }
}

impl LimiterParams {
    fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            ceiling_db: clamp_finite(self.ceiling_db, -60.0, 0.0, defaults.ceiling_db),
            release_ms: clamp_finite(self.release_ms, 1.0, 2_000.0, defaults.release_ms),
        }
    }
}

/// Instant-attack, exponential-release peak limiter. Guarantees that no output
/// frame exceeds the configured ceiling.
#[derive(Clone, Debug)]
pub struct Limiter {
    params: LimiterParams,
    ceiling: f32,
    release_coeff: f32,
    envelope: f32,
    gain_reduction_db: f32,
}

impl Limiter {
    /// Create a limiter.
    pub fn new(params: LimiterParams) -> Self {
        let mut limiter = Self {
            params: LimiterParams::default(),
            ceiling: 1.0,
            release_coeff: 0.0,
            envelope: 0.0,
            gain_reduction_db: 0.0,
        };
        limiter.set_params(params);
        limiter
    }

    /// Current sanitized parameters.
    pub fn params(&self) -> LimiterParams {
        self.params
    }

    /// Replace parameters. Envelope state is kept.
    pub fn set_params(&mut self, params: LimiterParams) {
        self.params = params.sanitized();
        self.ceiling = db_to_linear(self.params.ceiling_db);
        self.release_coeff = smoothing_coeff(self.params.release_ms, 80.0);
    }

    /// Current linear output ceiling.
    pub fn ceiling(&self) -> f32 {
        self.ceiling
    }

    /// Last frame's gain reduction in dB (non-negative; `0` = no reduction).
    pub fn gain_reduction_db(&self) -> f32 {
        self.gain_reduction_db
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        let peak = frame.abs();
        if peak > self.envelope {
            self.envelope = peak;
        } else {
            self.envelope = self.release_coeff * self.envelope + (1.0 - self.release_coeff) * peak;
        }

        let gain = if self.envelope > self.ceiling {
            self.ceiling / self.envelope
        } else {
            1.0
        };
        self.gain_reduction_db = if gain < 1.0 { -linear_to_db(gain) } else { 0.0 };
        (frame * gain).clamp(-self.ceiling, self.ceiling)
    }

    /// Clear envelope and meter state.
    pub fn reset(&mut self) {
        self.envelope = 0.0;
        self.gain_reduction_db = 0.0;
    }
}

impl_audio_effect!(Limiter);

// ---------------------------------------------------------------------------
// Noise gate and noise floor
// ---------------------------------------------------------------------------

/// Parameters for the downward noise gate / floor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoiseGateParams {
    /// Open threshold in dBFS (`-100..=0`).
    pub threshold_db: f32,
    /// Gain opening time in milliseconds.
    pub attack_ms: f32,
    /// Envelope and gain closing time in milliseconds.
    pub release_ms: f32,
    /// Time to stay open after the signal falls below threshold.
    pub hold_ms: f32,
    /// Gain applied while closed, in dB relative to open (`-120..=0`).
    /// `0` makes the gate a no-op.
    pub floor_db: f32,
}

impl Default for NoiseGateParams {
    fn default() -> Self {
        Self {
            threshold_db: -45.0,
            attack_ms: 1.0,
            release_ms: 80.0,
            hold_ms: 40.0,
            floor_db: -60.0,
        }
    }
}

impl NoiseGateParams {
    /// Build gate parameters from a named preset.
    pub fn from_preset(preset: NoiseGatePreset) -> Self {
        preset.params()
    }

    fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            threshold_db: clamp_finite(self.threshold_db, -100.0, 0.0, defaults.threshold_db),
            attack_ms: clamp_finite(self.attack_ms, 0.1, 200.0, defaults.attack_ms),
            release_ms: clamp_finite(self.release_ms, 1.0, 5_000.0, defaults.release_ms),
            hold_ms: clamp_finite(self.hold_ms, 0.0, 2_000.0, defaults.hold_ms),
            floor_db: clamp_finite(self.floor_db, -120.0, 0.0, defaults.floor_db),
        }
    }
}

/// Named noise gate presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoiseGatePreset {
    Light,
    Standard,
    Aggressive,
}

impl NoiseGatePreset {
    /// Parameters for this preset.
    pub fn params(self) -> NoiseGateParams {
        match self {
            NoiseGatePreset::Light => NoiseGateParams {
                threshold_db: -55.0,
                attack_ms: 2.0,
                release_ms: 120.0,
                hold_ms: 60.0,
                floor_db: -30.0,
            },
            NoiseGatePreset::Standard => NoiseGateParams::default(),
            NoiseGatePreset::Aggressive => NoiseGateParams {
                threshold_db: -35.0,
                attack_ms: 0.5,
                release_ms: 50.0,
                hold_ms: 20.0,
                floor_db: -80.0,
            },
        }
    }
}

/// Envelope-following noise gate with hold and configurable closed floor.
#[derive(Clone, Debug)]
pub struct NoiseGate {
    params: NoiseGateParams,
    attack_coeff: f32,
    release_coeff: f32,
    threshold_linear: f32,
    floor_linear: f32,
    hold_frames: usize,
    hold_remaining: usize,
    envelope: f32,
    gain: f32,
    open: bool,
}

impl NoiseGate {
    /// Create a noise gate.
    pub fn new(params: NoiseGateParams) -> Self {
        let params = params.sanitized();
        let floor_linear = db_to_linear(params.floor_db);
        let mut gate = Self {
            params,
            attack_coeff: 0.0,
            release_coeff: 0.0,
            threshold_linear: 0.0,
            floor_linear,
            hold_frames: 0,
            hold_remaining: 0,
            envelope: 0.0,
            gain: floor_linear,
            open: false,
        };
        gate.update_derived();
        gate
    }

    /// Create from a named preset.
    pub fn from_preset(preset: NoiseGatePreset) -> Self {
        Self::new(preset.params())
    }

    fn update_derived(&mut self) {
        self.attack_coeff = smoothing_coeff(self.params.attack_ms, 1.0);
        self.release_coeff = smoothing_coeff(self.params.release_ms, 80.0);
        self.threshold_linear = db_to_linear(self.params.threshold_db);
        self.floor_linear = db_to_linear(self.params.floor_db);
        self.hold_frames = ms_to_frames(self.params.hold_ms);
    }

    /// Current sanitized parameters.
    pub fn params(&self) -> NoiseGateParams {
        self.params
    }

    /// Replace parameters. Envelope/hold state is kept.
    pub fn set_params(&mut self, params: NoiseGateParams) {
        self.params = params.sanitized();
        self.update_derived();
    }

    /// Whether the gate is currently open.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Current smoothed gate gain (`floor` while closed, `1.0` while open).
    pub fn current_gain(&self) -> f32 {
        self.gain
    }

    /// Process one frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        let peak = frame.abs();
        let det_coeff = if peak > self.envelope {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        self.envelope = det_coeff * self.envelope + (1.0 - det_coeff) * peak;

        if self.envelope >= self.threshold_linear {
            self.open = true;
            self.hold_remaining = self.hold_frames;
        } else if self.open {
            if self.hold_remaining > 0 {
                self.hold_remaining -= 1;
            } else {
                self.open = false;
            }
        }

        let target = if self.open { 1.0 } else { self.floor_linear };
        let gain_coeff = if target > self.gain {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        self.gain = gain_coeff * self.gain + (1.0 - gain_coeff) * target;
        frame * self.gain
    }

    /// Clear envelope, hold and gain state to the closed position.
    pub fn reset(&mut self) {
        self.envelope = 0.0;
        self.hold_remaining = 0;
        self.gain = self.floor_linear;
        self.open = false;
    }
}

impl_audio_effect!(NoiseGate);

/// Deterministic additive white-noise floor. Uses xorshift32 so output is
/// reproducible across platforms/runs and needs no external RNG dependency.
#[derive(Clone, Debug)]
pub struct NoiseFloor {
    level_db: f32,
    amplitude: f32,
    seed: u32,
    state: u32,
}

impl Default for NoiseFloor {
    fn default() -> Self {
        Self::new(-60.0)
    }
}

impl NoiseFloor {
    /// Create a noise floor with the given peak level in dBFS and the default
    /// seed.
    pub fn new(level_db: f32) -> Self {
        Self::with_seed(level_db, DEFAULT_NOISE_SEED)
    }

    /// Create a noise floor with an explicit deterministic seed. A zero seed
    /// is replaced with [`DEFAULT_NOISE_SEED`].
    pub fn with_seed(level_db: f32, seed: u32) -> Self {
        let seed = if seed == 0 { DEFAULT_NOISE_SEED } else { seed };
        let mut noise = Self {
            level_db: 0.0,
            amplitude: 0.0,
            seed,
            state: seed,
        };
        noise.set_level_db(level_db);
        noise
    }

    /// Current peak level in dBFS.
    pub fn level_db(&self) -> f32 {
        self.level_db
    }

    /// Set the peak level in dBFS (`-120..=0`).
    pub fn set_level_db(&mut self, level_db: f32) {
        self.level_db = clamp_finite(level_db, -120.0, 0.0, -60.0);
        self.amplitude = db_to_linear(self.level_db);
    }

    /// Next independent noise frame (uniform white noise in
    /// `[-amplitude, +amplitude]`).
    pub fn next_frame(&mut self) -> f32 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.state = x;
        let unit = (x as f32) / (u32::MAX as f32) * 2.0 - 1.0;
        unit * self.amplitude
    }

    /// Add the next noise frame to the input frame.
    pub fn process_frame(&mut self, frame: f32) -> f32 {
        frame + self.next_frame()
    }

    /// Restore the initial PRNG state (level is preserved).
    pub fn reset(&mut self) {
        self.state = self.seed;
    }
}

impl_audio_effect!(NoiseFloor);

// ---------------------------------------------------------------------------
// Effect chain
// ---------------------------------------------------------------------------

/// Ordered chain of boxed effects, processed in insertion order.
pub struct EffectChain {
    effects: Vec<Box<dyn AudioEffect>>,
}

impl Default for EffectChain {
    fn default() -> Self {
        Self::new()
    }
}

impl EffectChain {
    /// Create an empty chain.
    pub fn new() -> Self {
        Self {
            effects: Vec::new(),
        }
    }

    /// Append an effect to the end of the chain.
    pub fn push<E: AudioEffect + 'static>(&mut self, effect: E) -> &mut Self {
        self.effects.push(Box::new(effect));
        self
    }

    /// Append an already-boxed effect.
    pub fn push_boxed(&mut self, effect: Box<dyn AudioEffect>) -> &mut Self {
        self.effects.push(effect);
        self
    }

    /// Number of effects in the chain.
    pub fn len(&self) -> usize {
        self.effects.len()
    }

    /// Whether the chain has no effects.
    pub fn is_empty(&self) -> bool {
        self.effects.is_empty()
    }

    /// Remove all effects.
    pub fn clear(&mut self) {
        self.effects.clear();
    }

    /// Process one frame through every effect in order.
    pub fn process_frame(&mut self, mut frame: f32) -> f32 {
        for effect in &mut self.effects {
            frame = effect.process_frame(frame);
        }
        frame
    }

    /// Reset all effects.
    pub fn reset(&mut self) {
        for effect in &mut self.effects {
            effect.reset();
        }
    }
}

impl_audio_effect!(EffectChain);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq_hz: f32, amplitude: f32, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|n| (TAU * freq_hz * n as f32 / SAMPLE_RATE_F32).sin() * amplitude)
            .collect()
    }

    fn rms(frames: &[f32]) -> f32 {
        if frames.is_empty() {
            return 0.0;
        }
        let sum: f32 = frames.iter().map(|x| x * x).sum();
        (sum / frames.len() as f32).sqrt()
    }

    fn assert_finite(frames: &[f32]) {
        assert!(
            frames.iter().all(|x| x.is_finite()),
            "non-finite sample produced"
        );
    }

    #[test]
    fn decibel_helpers() {
        assert!((db_to_linear(0.0) - 1.0).abs() < 1e-6);
        assert!((db_to_linear(6.020_6) - 2.0).abs() < 1e-4);
        assert_eq!(db_to_linear(f32::NEG_INFINITY), 0.0);
        assert!((linear_to_db(1.0)).abs() < 1e-6);
        assert!((linear_to_db(0.5) + 6.020_6).abs() < 1e-3);
        assert_eq!(linear_to_db(0.0), f32::NEG_INFINITY);
    }

    #[test]
    fn peaking_biquad_gain_at_center_frequency() {
        let frames = 4_800;
        let input = sine(1_000.0, 0.1, frames);
        let mut filtered = input.clone();
        let mut eq = Biquad::peaking(1_000.0, 2.0, 6.0);
        eq.process(&mut filtered);

        let in_rms = rms(&input[2_400..]);
        let out_rms = rms(&filtered[2_400..]);
        let ratio = out_rms / in_rms;
        // +6 dB is ~1.995 linearly.
        assert!((ratio - 1.995).abs() < 0.08, "ratio was {ratio}");
    }

    #[test]
    fn lowpass_and_highpass_biquads_shape_spectrum() {
        let frames = 4_800;
        let low = sine(100.0, 0.1, frames);
        let high = sine(10_000.0, 0.1, frames);

        let mut low_lp = low.clone();
        let mut high_lp = high.clone();
        let mut lp = Biquad::low_pass(1_500.0, 0.707);
        lp.process(&mut low_lp);
        lp.reset();
        lp.process(&mut high_lp);
        assert!(rms(&low_lp[2_400..]) > 0.06);
        assert!(rms(&high_lp[2_400..]) < 0.01);

        let mut low_hp = low.clone();
        let mut high_hp = high.clone();
        let mut hp = Biquad::high_pass(1_500.0, 0.707);
        hp.process(&mut low_hp);
        hp.reset();
        hp.process(&mut high_hp);
        assert!(rms(&low_hp[2_400..]) < 0.01);
        assert!(rms(&high_hp[2_400..]) > 0.06);

        // Reset drops filter memory so a fresh impulse starts from zero.
        hp.reset();
        assert_eq!(hp.process_frame(0.0), 0.0);
    }

    #[test]
    fn shelving_biquads_boost_their_ends() {
        let frames = 4_800;
        let low = sine(80.0, 0.05, frames);
        let high = sine(10_000.0, 0.05, frames);

        let mut low_boost = low.clone();
        let mut high_boost = high.clone();
        let mut shelf = Biquad::low_shelf(300.0, 6.0);
        shelf.process(&mut low_boost);
        shelf.reset();
        shelf.process(&mut high_boost);
        assert!(rms(&low_boost[2_400..]) / rms(&low[2_400..]) > 1.7);
        assert!(rms(&high_boost[2_400..]) / rms(&high[2_400..]) < 1.15);

        let mut low_hboost = low.clone();
        let mut high_hboost = high.clone();
        let mut hshelf = Biquad::high_shelf(3_000.0, 6.0);
        hshelf.process(&mut low_hboost);
        hshelf.reset();
        hshelf.process(&mut high_hboost);
        assert!(rms(&low_hboost[2_400..]) / rms(&low[2_400..]) < 1.15);
        assert!(rms(&high_hboost[2_400..]) / rms(&high[2_400..]) > 1.7);
    }

    #[test]
    fn eq_presets_and_stage_reset() {
        assert_eq!(EqPreset::Flat.params(), EqParams::default());

        let frames = 4_800;
        let voice = sine(1_000.0, 0.1, frames);
        let mut flat = ParametricEq::from_preset(EqPreset::Flat);
        let mut flat_out = voice.clone();
        flat.process(&mut flat_out);
        for (a, b) in voice[2_400..].iter().zip(flat_out[2_400..].iter()) {
            assert!((a - b).abs() < 2e-3, "flat EQ should be transparent");
        }

        let low = sine(100.0, 0.1, frames);
        let high = sine(10_000.0, 0.1, frames);
        let mut telephone = ParametricEq::from_preset(EqPreset::Telephone);
        let mut low_out = low.clone();
        let mut high_out = high.clone();
        telephone.process(&mut low_out);
        telephone.reset();
        telephone.process(&mut high_out);
        assert!(rms(&low_out[2_400..]) < rms(&low[2_400..]) * 0.2);
        assert!(rms(&high_out[2_400..]) < rms(&high[2_400..]) * 0.2);

        let mut eq = ParametricEq::new(EqPreset::BassBoost.params());
        assert_eq!(eq.params(), EqPreset::BassBoost.params());
        eq.set_params(EqPreset::Warm.params());
        assert_eq!(eq.params(), EqPreset::Warm.params());
        let all = [
            EqPreset::Flat,
            EqPreset::Voice,
            EqPreset::Podcast,
            EqPreset::BassBoost,
            EqPreset::TrebleBoost,
            EqPreset::Warm,
            EqPreset::Bright,
            EqPreset::Telephone,
        ];
        for preset in all {
            let params = preset.params();
            assert_eq!(params, params.sanitized());
        }
    }

    #[test]
    fn gain_scales_and_clamps() {
        let mut gain = Gain::new_db(6.020_6);
        assert!((gain.linear() - 2.0).abs() < 1e-3);
        assert!((gain.process_frame(0.25) - 0.5).abs() < 1e-3);

        gain.set_linear(-4.0);
        assert_eq!(gain.linear(), 0.0);
        assert_eq!(gain.process_frame(0.5), 0.0);

        gain.set_db(0.0);
        let mut frames = [0.1, -0.2, 0.3];
        gain.process(&mut frames);
        assert_eq!(frames, [0.1, -0.2, 0.3]);
        assert!((Gain::new_linear(100.0).linear() - 16.0).abs() < 1e-6);
    }

    #[test]
    fn delay_line_reads_history_and_interpolates() {
        let mut line = DelayLine::new(8);
        assert_eq!(line.capacity(), 8);
        assert_eq!(line.read(1), 0.0);
        for v in [1.0, 2.0, 3.0, 4.0] {
            line.push(v);
        }
        assert_eq!(line.read(1), 4.0);
        assert_eq!(line.read(2), 3.0);
        assert_eq!(line.read(3), 2.0);
        assert_eq!(line.read(4), 1.0);
        assert_eq!(line.read(0), 0.0);
        assert!((line.read_linear(1.5) - 3.5).abs() < 1e-6);
        assert_eq!(line.process(5.0, 2), 3.0);
        assert_eq!(line.read(1), 5.0);
        // Larger-than-capacity offsets clamp rather than panic.
        assert!(line.read(1_000).is_finite());
        line.clear();
        assert_eq!(line.read(1), 0.0);
    }

    #[test]
    fn simple_delay_mixes_one_tap() {
        let params = DelayParams {
            delay_ms: 10.0,
            mix: 0.5,
        };
        let mut delay = Delay::new(params);
        let delay_frames = ms_to_frames(10.0);
        assert_eq!(delay_frames, 480);

        let mut frames = vec![0.0; delay_frames * 2 + 10];
        frames[0] = 1.0;
        delay.process(&mut frames);
        assert!((frames[0] - 0.5).abs() < 1e-6);
        assert!((frames[delay_frames] - 0.5).abs() < 1e-6);
        assert!(frames[1..delay_frames].iter().all(|&x| x == 0.0));
        assert!(frames[delay_frames + 1..].iter().all(|&x| x == 0.0));
    }

    #[test]
    fn echo_repeats_with_feedback() {
        let params = EchoParams {
            delay_ms: 10.0,
            feedback: 0.5,
            mix: 0.5,
        };
        let mut echo = Echo::new(params);
        let d = ms_to_frames(10.0);
        let mut frames = vec![0.0; d * 4 + 10];
        frames[0] = 1.0;
        echo.process(&mut frames);

        assert!((frames[0] - 0.5).abs() < 1e-6);
        assert!((frames[d] - 0.5).abs() < 1e-6);
        assert!((frames[2 * d] - 0.25).abs() < 1e-6);
        assert!((frames[3 * d] - 0.125).abs() < 1e-6);
        assert!((frames[4 * d] - 0.0625).abs() < 1e-6);
        assert!(frames[4 * d + 1..].iter().all(|&x| x.abs() < 1e-6));

        echo.reset();
        let mut silence = vec![0.0; d];
        echo.process(&mut silence);
        assert!(silence.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn slapback_is_a_short_single_tap() {
        let mut slap = Slapback::from_preset(SlapbackPreset::Classic);
        assert_eq!(slap.params(), SlapbackParams::default());
        let d = ms_to_frames(90.0);
        let mut frames = vec![0.0; d * 2 + 10];
        frames[0] = 1.0;
        slap.process(&mut frames);
        assert!((frames[0] - 0.75).abs() < 1e-6);
        assert!((frames[d] - 0.25).abs() < 1e-6);
        assert!(frames[1..d].iter().all(|&x| x == 0.0));
        assert!(frames[d + 1..].iter().all(|&x| x == 0.0));

        // Preset and clamp checks.
        assert_eq!(
            SlapbackPreset::Tight.params(),
            SlapbackParams::from_preset(SlapbackPreset::Tight)
        );
        assert!(SlapbackPreset::Tight.params().delay_ms < SlapbackPreset::Long.params().delay_ms);
        let clamped = Slapback::new(SlapbackParams {
            delay_ms: 9_000.0,
            feedback: 2.0,
            mix: 2.0,
        });
        assert_eq!(clamped.params().delay_ms, 250.0);
        assert_eq!(clamped.params().feedback, 0.5);
        assert_eq!(clamped.params().mix, 1.0);
    }

    #[test]
    fn reverb_creates_decaying_tail_and_resets() {
        let mut reverb = Reverb::from_preset(ReverbPreset::Hall);
        let frames = 48_000 * 2;
        let mut buffer = vec![0.0; frames];
        buffer[0] = 1.0;
        reverb.process(&mut buffer);
        assert_finite(&buffer);
        let dry = 1.0 - ReverbPreset::Hall.params().mix;
        assert!((buffer[0] - dry).abs() < 1e-4);

        // The tail becomes audible and then decays.
        let early = rms(&buffer[2_000..12_000]);
        let late = rms(&buffer[60_000..90_000]);
        assert!(early > 1e-3, "expected audible reverb tail, got {early}");
        assert!(late > 0.0, "expected long hall tail, got {late}");
        assert!(late < early, "tail should decay: early={early} late={late}");

        reverb.reset();
        let mut silence = vec![0.0; 4_800];
        reverb.process(&mut silence);
        assert!(silence.iter().all(|&x| x == 0.0));

        for preset in [ReverbPreset::Room, ReverbPreset::Hall, ReverbPreset::Plate] {
            let mut r = Reverb::from_preset(preset);
            let mut tone = sine(440.0, 0.2, 24_000);
            r.process(&mut tone);
            assert_finite(&tone);
            let peak = tone.iter().fold(0.0_f32, |m, x| m.max(x.abs()));
            assert!(peak < 8.0, "reverb should stay bounded, peak={peak}");
        }
    }

    #[test]
    fn chorus_is_deterministic_and_modulated() {
        let params = ChorusPreset::Classic.params();
        let mut a = Chorus::new(params);
        let mut b = Chorus::new(params);
        let input = sine(440.0, 0.2, 24_000);
        let mut out_a = input.clone();
        let mut out_b = input.clone();
        a.process(&mut out_a);
        b.process(&mut out_b);
        assert_eq!(out_a, out_b);
        assert_finite(&out_a);
        assert!(
            out_a
                .iter()
                .zip(input.iter())
                .any(|(a, b)| (a - b).abs() > 1e-3)
        );

        let mut silence = vec![0.0; 4_800];
        a.reset();
        a.process(&mut silence);
        assert!(silence.iter().all(|&x| x == 0.0));

        let deep = Chorus::from_preset(ChorusPreset::Deep);
        assert_eq!(deep.params(), ChorusPreset::Deep.params());
        let subtle = ChorusPreset::Subtle.params();
        assert!(subtle.depth_ms < params.depth_ms);
    }

    #[test]
    fn distortion_shapes_and_respects_mix() {
        let mut soft = Distortion::from_preset(DistortionPreset::Warm);
        assert_eq!(soft.params(), DistortionPreset::Warm.params());
        let mut frames = vec![0.0, 0.1, 0.5, -0.5, 1.0, -1.0];
        soft.process(&mut frames);
        assert_finite(&frames);
        assert!(frames.iter().all(|x| x.abs() <= 1.2));

        let mut hard = Distortion::new(DistortionParams {
            drive_db: 24.0,
            output_db: 0.0,
            mix: 1.0,
            mode: DistortionMode::Hard,
        });
        assert!((hard.process_frame(10.0) - 1.0).abs() < 1e-6);
        assert!((hard.process_frame(-10.0) + 1.0).abs() < 1e-6);
        assert!((hard.process_frame(0.0)).abs() < 1e-6);

        let mut bypass = Distortion::new(DistortionParams {
            output_db: 0.0,
            mix: 0.0,
            ..DistortionParams::default()
        });
        assert_eq!(bypass.process_frame(0.42), 0.42);
        bypass.set_params(DistortionParams {
            mix: 1.0,
            ..DistortionParams::default()
        });
        assert!(bypass.process_frame(0.42).is_finite());
        assert_eq!(
            DistortionPreset::Crunch.params(),
            DistortionParams::from_preset(DistortionPreset::Crunch)
        );
        assert_eq!(DistortionPreset::Fuzz.params().mode, DistortionMode::Hard);
        assert_eq!(DistortionPreset::Warm.params().mode, DistortionMode::Soft);
    }

    #[test]
    fn compressor_reduces_above_threshold_and_boosts_with_makeup() {
        let params = CompressorParams {
            threshold_db: -20.0,
            ratio: 4.0,
            attack_ms: 1.0,
            release_ms: 50.0,
            knee_db: 0.0,
            makeup_db: 0.0,
        };
        let mut comp = Compressor::new(params);
        let input = sine(1_000.0, 0.5, 24_000);
        let mut output = input.clone();
        comp.process(&mut output);
        let ratio = rms(&output[12_000..]) / rms(&input[12_000..]);
        // Peak -6 dB over -20 dB threshold by 14 dB, 4:1 => ~10.5 dB reduction.
        assert!(ratio > 0.25 && ratio < 0.36, "gain ratio was {ratio}");
        assert!(comp.gain_reduction_db() > 8.0);

        // Quiet signal below threshold passes at unity.
        comp.reset();
        let quiet = sine(1_000.0, 0.05, 12_000);
        let mut quiet_out = quiet.clone();
        comp.process(&mut quiet_out);
        assert!(comp.gain_reduction_db() <= 0.01);
        assert!((rms(&quiet_out[6_000..]) / rms(&quiet[6_000..]) - 1.0).abs() < 0.02);

        // Makeup gain applies when no reduction occurs.
        comp.set_params(CompressorParams {
            makeup_db: 6.020_6,
            ..params
        });
        comp.reset();
        let mut quiet_boost = quiet.clone();
        comp.process(&mut quiet_boost);
        assert!((rms(&quiet_boost[6_000..]) / rms(&quiet[6_000..]) - 2.0).abs() < 0.05);

        let voice = Compressor::from_preset(CompressorPreset::Voice);
        assert_eq!(voice.params(), CompressorPreset::Voice.params());
        let _ = CompressorPreset::Music.params();
        let _ = CompressorPreset::Broadcast.params();
        assert_eq!(CompressorPreset::Voice.params().ratio, 3.0);
    }

    #[test]
    fn limiter_never_exceeds_ceiling() {
        let params = LimiterParams {
            ceiling_db: -6.020_6,
            release_ms: 20.0,
        };
        let mut limiter = Limiter::new(params);
        let ceiling = limiter.ceiling();
        assert!((ceiling - 0.5).abs() < 1e-3);

        let input = sine(1_000.0, 1.0, 24_000);
        let mut output = input.clone();
        limiter.process(&mut output);
        assert_finite(&output);
        assert!(output.iter().all(|&x| x.abs() <= ceiling + 1e-6));
        assert!(limiter.gain_reduction_db() > 1.0);
        assert!(rms(&output[12_000..]) > 0.3);

        limiter.reset();
        let mut quiet = sine(1_000.0, 0.1, 2_400);
        let expected = quiet.clone();
        limiter.process(&mut quiet);
        for (a, b) in quiet.iter().zip(expected.iter()) {
            assert!((a - b).abs() < 1e-6);
        }
        assert_eq!(limiter.gain_reduction_db(), 0.0);
    }

    #[test]
    fn noise_gate_opens_for_signal_and_closes_to_floor() {
        let params = NoiseGateParams {
            threshold_db: -40.0,
            attack_ms: 1.0,
            release_ms: 30.0,
            hold_ms: 30.0,
            floor_db: -60.0,
        };
        let mut gate = NoiseGate::new(params);

        let loud = sine(1_000.0, 0.5, 12_000);
        let mut loud_out = loud.clone();
        gate.process(&mut loud_out);
        assert!(gate.is_open());
        assert!((rms(&loud_out[6_000..]) / rms(&loud[6_000..]) - 1.0).abs() < 0.05);

        // Quiet noise sits well below threshold; let hold/env/gain settle.
        let quiet = sine(440.0, 0.005, 48_000);
        let mut quiet_out = quiet.clone();
        gate.process(&mut quiet_out);
        assert!(
            !gate.is_open(),
            "gate should close for sub-threshold signal"
        );
        assert!((gate.current_gain() - db_to_linear(-60.0)).abs() < 1e-4);
        let attenuation = rms(&quiet_out[36_000..]) / rms(&quiet[36_000..]);
        assert!(attenuation < 0.003, "quiet attenuation was {attenuation}");

        gate.reset();
        assert!(!gate.is_open());
        assert_eq!(gate.current_gain(), db_to_linear(-60.0));

        let standard = NoiseGate::from_preset(NoiseGatePreset::Standard);
        assert_eq!(standard.params(), NoiseGateParams::default());
        let _ = NoiseGatePreset::Light.params();
        let _ = NoiseGatePreset::Aggressive.params();

        // floor_db = 0 disables attenuation even while closed.
        let mut noop = NoiseGate::new(NoiseGateParams {
            floor_db: 0.0,
            ..params
        });
        let low = sine(1_000.0, 0.001, 4_800);
        let mut low_out = low.clone();
        noop.process(&mut low_out);
        assert!(!noop.is_open());
        assert!(((rms(&low_out) / rms(&low)).abs() - 1.0).abs() < 1e-4);
    }

    #[test]
    fn noise_floor_is_deterministic_and_bounded() {
        let mut a = NoiseFloor::with_seed(-20.0, 12345);
        let mut b = NoiseFloor::with_seed(-20.0, 12345);
        let mut c = NoiseFloor::with_seed(-20.0, 54321);
        let seq_a: Vec<f32> = (0..4_800).map(|_| a.next_frame()).collect();
        let seq_b: Vec<f32> = (0..4_800).map(|_| b.next_frame()).collect();
        let seq_c: Vec<f32> = (0..4_800).map(|_| c.next_frame()).collect();
        assert_eq!(seq_a, seq_b);
        assert_ne!(seq_a, seq_c);
        let amplitude = db_to_linear(-20.0);
        assert!(seq_a.iter().all(|x| x.abs() <= amplitude + 1e-6));
        assert!(seq_a.iter().any(|x| x.abs() > 0.01));

        a.reset();
        let first_after_reset = a.next_frame();
        assert_eq!(first_after_reset, seq_a[0]);

        let mut floor = NoiseFloor::new(-60.0);
        let mixed = floor.process_frame(0.25);
        assert!((mixed - 0.25).abs() <= db_to_linear(-60.0));
        assert_eq!(
            NoiseFloor::with_seed(-20.0, 0).next_frame(),
            NoiseFloor::new(-20.0).next_frame()
        );
    }

    #[test]
    fn effect_chain_processes_in_order_and_resets() {
        let mut chain = EffectChain::new();
        assert!(chain.is_empty());
        chain.push(Gain::new_linear(2.0));
        chain.push(Distortion::new(DistortionParams {
            drive_db: 0.0,
            output_db: 0.0,
            mix: 0.0,
            mode: DistortionMode::Soft,
        }));
        chain.push(Limiter::new(LimiterParams {
            ceiling_db: -6.020_6,
            release_ms: 10.0,
        }));
        assert_eq!(chain.len(), 3);

        let mut frames = vec![0.8, -0.8, 0.2, 0.0];
        chain.process(&mut frames);
        assert_finite(&frames);
        assert!(frames.iter().all(|x| x.abs() <= 0.5 + 1e-6));

        chain.reset();
        assert!((chain.process_frame(0.2) - 0.4).abs() < 1e-5);
        assert_eq!(chain.process_frame(0.0), 0.0);
        chain.clear();
        assert!(chain.is_empty());
        assert_eq!(chain.process_frame(0.5), 0.5);

        let boxed: Box<dyn AudioEffect> = Box::new(Gain::new_db(0.0));
        let mut chain = EffectChain::default();
        chain.push_boxed(boxed);
        assert!((chain.process_frame(0.3) - 0.3).abs() < 1e-6);
    }

    #[test]
    fn bad_parameters_fall_back_and_stay_finite() {
        let nan = f32::NAN;
        let mut eq = ParametricEq::new(EqParams {
            high_pass_hz: Some(nan),
            low_shelf_hz: f32::INFINITY,
            low_shelf_db: nan,
            peak_hz: -100.0,
            peak_q: nan,
            peak_db: 1_000.0,
            high_shelf_hz: nan,
            high_shelf_db: nan,
            low_pass_hz: Some(nan),
        });
        let mut frames = sine(440.0, 0.1, 480);
        eq.process(&mut frames);
        assert_finite(&frames);

        let mut delay = Delay::new(DelayParams {
            delay_ms: nan,
            mix: f32::NAN,
        });
        let mut frames = vec![0.1; 480];
        delay.process(&mut frames);
        assert_finite(&frames);

        let mut echo = Echo::new(EchoParams {
            delay_ms: -50.0,
            feedback: 100.0,
            mix: nan,
        });
        assert_eq!(echo.params().delay_ms, 1.0);
        assert_eq!(echo.params().feedback, 0.95);
        let mut frames = vec![0.1; 480];
        echo.process(&mut frames);
        assert_finite(&frames);

        let mut reverb = Reverb::new(ReverbParams {
            room_size: nan,
            damping: f32::INFINITY,
            mix: -5.0,
        });
        let mut frames = vec![0.1; 2_400];
        reverb.process(&mut frames);
        assert_finite(&frames);

        let mut chorus = Chorus::new(ChorusParams {
            rate_hz: nan,
            delay_ms: 100.0,
            depth_ms: f32::INFINITY,
            mix: nan,
        });
        assert!(chorus.params().delay_ms <= CHORUS_MAX_DELAY_MS - 2.0);
        assert!(chorus.params().depth_ms.is_finite());
        let mut frames = vec![0.1; 2_400];
        chorus.process(&mut frames);
        assert_finite(&frames);

        let mut dist = Distortion::new(DistortionParams {
            drive_db: f32::INFINITY,
            output_db: nan,
            mix: -2.0,
            mode: DistortionMode::Soft,
        });
        assert_eq!(dist.params().mix, 0.0);
        assert_eq!(dist.process_frame(0.25), 0.25);

        let mut comp = Compressor::new(CompressorParams {
            threshold_db: nan,
            ratio: f32::NAN,
            attack_ms: -5.0,
            release_ms: f32::INFINITY,
            knee_db: nan,
            makeup_db: 1_000.0,
        });
        let mut frames = vec![0.25; 480];
        comp.process(&mut frames);
        assert_finite(&frames);

        let mut lim = Limiter::new(LimiterParams {
            ceiling_db: nan,
            release_ms: nan,
        });
        assert!((lim.ceiling() - db_to_linear(-1.0)).abs() < 1e-6);
        let mut frames = vec![0.9; 480];
        lim.process(&mut frames);
        assert_finite(&frames);

        let mut gate = NoiseGate::new(NoiseGateParams {
            threshold_db: nan,
            attack_ms: nan,
            release_ms: nan,
            hold_ms: nan,
            floor_db: nan,
        });
        let mut frames = vec![0.25; 480];
        gate.process(&mut frames);
        assert_finite(&frames);

        let mut floor = NoiseFloor::new(nan);
        assert_eq!(floor.level_db(), -60.0);
        assert!(floor.next_frame().is_finite());

        let mut slap = Slapback::new(SlapbackParams {
            delay_ms: nan,
            feedback: f32::NEG_INFINITY,
            mix: nan,
        });
        assert_eq!(slap.params(), SlapbackParams::default());
        let mut frames = vec![0.1; 480];
        slap.process(&mut frames);
        assert_finite(&frames);
    }
}
