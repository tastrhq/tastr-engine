//! Loudness and mix measurements from the decoded audio at its own rate and channels, before it is mixed to mono
//! and resampled: integrated loudness, loudness range and true peak (ITU-R BS.1770-4, EBU R128 and EBU Tech
//! 3342), peak to loudness ratio, the long-term spectrum in third octaves over the loud parts, and stereo width
//! per band. Written from the standards (docs/audio-terms.md, "Loudness and mix").
//!
//! `Meter` takes the audio in pieces as the decoder hands them over and keeps only small per-block numbers, so
//! measuring doesn't hold the whole stereo file in memory. Every sum runs in a fixed order and the maths comes
//! from `libm`, so the native and WebAssembly builds agree.

use rustfft::num_complex::Complex;
use rustfft::FftPlannerScalar;

use crate::json::Json;
use crate::np::{polyfit1, round_dec};

/// The K-weighting's two filters (BS.1770-4 Annex 1) as analogue prototypes, so they can be made for any rate:
/// at 48 kHz these give the coefficients printed in the standard (tested below).
const SHELF_HZ: f64 = 1681.974450955533;
const SHELF_GAIN_DB: f64 = 3.999843853973347;
const SHELF_Q: f64 = 0.7071752369554196;
const HIGHPASS_HZ: f64 = 38.13547087602444;
const HIGHPASS_Q: f64 = 0.5003270373238773;

/// Gating blocks are built from 100 ms sub-blocks: 4 for the 400 ms momentary block, 30 for the 3 s short-term.
const SUB_SECONDS: f64 = 0.1;
const MOMENTARY_SUBS: usize = 4;
const SHORT_TERM_SUBS: usize = 30;
const ABSOLUTE_GATE: f64 = -70.0;
/// BS.1770's relative gate for integrated loudness, and EBU Tech 3342's for loudness range, in LU.
const RELATIVE_GATE: f64 = -10.0;
const LRA_RELATIVE_GATE: f64 = -20.0;

/// True peak: oversample to at least 192 kHz (4x at 44.1 or 48 kHz) with a windowed-sinc interpolator of this
/// many taps per phase, as BS.1770-4 Annex 2 suggests (12 taps per phase at 4x).
const TP_TAPS: usize = 12;
const TP_TARGET_HZ: f64 = 176_400.0;

/// Spectrum frames: about 0.19 s long (8192 samples at 44.1 kHz), half overlapping, Hann window.
const FRAME_SECONDS: f64 = 0.186;

/// Third-octave bands, IEC 61260 base-ten centres 10^(k/10) kHz for k in BAND_K (25 Hz to 16 kHz).
const BAND_K: std::ops::RangeInclusive<i32> = -16..=12;
pub const N_BANDS: usize = 29;

/// The reference the tonal balance is read against: third-octave levels falling this much per octave. The median
/// tilt of 430 finished masters from a dance-leaning library (docs/engine-report.md, "Mix: reference tilt").
pub const REFERENCE_TILT_DB_PER_OCTAVE: f64 = -1.7;
/// The tilt is fitted over the bands from 63 Hz to 10 kHz, where most mixes have their energy.
const TILT_FROM_HZ: f64 = 60.0;
const TILT_TO_HZ: f64 = 10_500.0;

/// The four regions the balance and the width are reported for, by band centre: (name, from Hz, below Hz).
pub const REGIONS: [(&str, f64, f64); 4] =
    [("low", 0.0, 150.0), ("low_mid", 150.0, 1500.0), ("high_mid", 1500.0, 6000.0), ("high", 6000.0, f64::MAX)];

/// Notes: a region this far above or below the reference (dB) is "heavy" or "light".
const BALANCE_NOTE_DB: f64 = 2.0;
/// Peak to loudness below this (dB) reads as heavily limited, above PLR_OPEN as open dynamics.
const PLR_SQUASHED: f64 = 8.0;
const PLR_OPEN: f64 = 14.0;
/// True peak above this (dBTP) may clip once encoded (EBU R128's -1 dBTP ceiling).
const TRUE_PEAK_CEILING: f64 = -1.0;
/// Side share of the lows above this reads as "lows are wide".
const WIDE_LOWS: f64 = 0.2;

/// A biquad in direct form I, f64 throughout.
#[derive(Clone, Copy, Debug)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    x: [f64; 2],
    y: [f64; 2],
}

impl Biquad {
    fn new(b: [f64; 3], a: [f64; 2]) -> Biquad {
        Biquad { b, a, x: [0.0; 2], y: [0.0; 2] }
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// The K-weighting at `sr` Hz: the high shelf (stage 1) then the high-pass (stage 2), as (b, a) pairs with a0 = 1.
fn k_weighting(sr: f64) -> [([f64; 3], [f64; 2]); 2] {
    let k = libm::tan(core::f64::consts::PI * SHELF_HZ / sr);
    let vh = libm::pow(10.0, SHELF_GAIN_DB / 20.0);
    let vb = libm::pow(vh, 0.4996667741545416);
    let a0 = 1.0 + k / SHELF_Q + k * k;
    let shelf = (
        [(vh + vb * k / SHELF_Q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / SHELF_Q + k * k) / a0],
        [2.0 * (k * k - 1.0) / a0, (1.0 - k / SHELF_Q + k * k) / a0],
    );
    let k = libm::tan(core::f64::consts::PI * HIGHPASS_HZ / sr);
    let a0 = 1.0 + k / HIGHPASS_Q + k * k;
    let highpass = ([1.0, -2.0, 1.0], [2.0 * (k * k - 1.0) / a0, (1.0 - k / HIGHPASS_Q + k * k) / a0]);
    [shelf, highpass]
}

/// The channel counts the meter takes: mono, stereo and 5.1. Other counts (5.0, quad, 7.1...) don't say which
/// channel is which without the layout, so they are left unmeasured rather than weighted wrongly.
const CHANNEL_COUNTS: [usize; 3] = [1, 2, 6];

/// BS.1770's channel weights by position, 5.1 in the usual decoded order L R C LFE Ls Rs: 1 for the front
/// channels, 0 for the LFE, 1.41 for the surrounds.
fn channel_weight(ch: usize, channels: usize) -> f64 {
    match (channels, ch) {
        (6, 3) => 0.0,
        (6, 4 | 5) => 1.41,
        _ => 1.0,
    }
}

/// The interpolator's phases for `factor`x oversampling: phase p holds the taps that make the value p/factor of a
/// sample after the newest-but-TP_TAPS/2 input sample. Hann-windowed sinc, each phase scaled to sum to 1.
fn tp_phases(factor: usize) -> Vec<[f64; TP_TAPS]> {
    let len = TP_TAPS * factor;
    let centre = (len as f64 - 1.0) / 2.0;
    let h: Vec<f64> = (0..len)
        .map(|i| {
            let t = (i as f64 - centre) / factor as f64;
            let sinc = if t == 0.0 { 1.0 } else { libm::sin(core::f64::consts::PI * t) / (core::f64::consts::PI * t) };
            let w = 0.5 - 0.5 * libm::cos(2.0 * core::f64::consts::PI * (i as f64 + 0.5) / len as f64);
            sinc * w
        })
        .collect();
    (0..factor)
        .map(|p| {
            let mut taps = [0.0; TP_TAPS];
            for (j, t) in taps.iter_mut().enumerate() {
                *t = h[j * factor + p];
            }
            let s: f64 = taps.iter().sum();
            taps.iter_mut().for_each(|t| *t /= s);
            taps
        })
        .collect()
}

/// One spectrum frame: its K-weighted mean square (for the gate) and the mid and side power per band.
struct Frame {
    k_ms: f64,
    mid: [f64; N_BANDS],
    side: [f64; N_BANDS],
}

/// Measures audio pushed to it in interleaved pieces; `finish` gives the result.
pub struct Meter {
    sr: f64,
    channels: usize,
    weights: Vec<f64>,
    filters: Vec<[Biquad; 2]>,
    // gating
    sub_len: usize,
    sub_acc: f64,
    sub_n: usize,
    subs: Vec<f64>,
    // peaks
    factor: usize,
    phases: Vec<[f64; TP_TAPS]>,
    tp_gain: f64,
    history: Vec<[f64; TP_TAPS]>,
    true_peak: f64,
    sample_peak: f64,
    // spectrum
    frame_len: usize,
    window: Vec<f64>,
    band_of_bin: Vec<Option<usize>>,
    mid: Vec<f64>,
    side: Vec<f64>,
    half_k: Vec<f64>,
    half_acc: f64,
    frames: Vec<Frame>,
    fft: std::sync::Arc<dyn rustfft::Fft<f64>>,
    buf: Vec<Complex<f64>>,
    samples: u64,
}

impl Meter {
    /// A meter for `channels`-channel audio at `sr` Hz; None for a channel count other than 1, 2 or 6, or a rate
    /// outside 1 kHz to 768 kHz.
    pub fn new(sr: u32, channels: usize) -> Option<Meter> {
        if !CHANNEL_COUNTS.contains(&channels) || crate::resample::check_rate(sr).is_err() {
            return None;
        }
        let srf = sr as f64;
        let [shelf, hp] = k_weighting(srf);
        let filters = vec![[Biquad::new(shelf.0, shelf.1), Biquad::new(hp.0, hp.1)]; channels];
        let factor = ((TP_TARGET_HZ / srf).ceil() as usize).clamp(1, 16);
        let frame_len = ((srf * FRAME_SECONDS) as usize).next_power_of_two().max(64);
        let band_of_bin = (0..frame_len / 2 + 1)
            .map(|b| {
                let f = b as f64 * srf / frame_len as f64;
                BAND_K.enumerate().find_map(|(i, k)| {
                    let fc = band_centre(k);
                    let (lo, hi) = (fc * libm::pow(10.0, -0.05), fc * libm::pow(10.0, 0.05));
                    (f >= lo && f < hi && hi <= srf / 2.0).then_some(i)
                })
            })
            .collect();
        Some(Meter {
            sr: srf,
            channels,
            weights: (0..channels).map(|c| channel_weight(c, channels)).collect(),
            filters,
            sub_len: ((srf * SUB_SECONDS).round() as usize).max(1),
            sub_acc: 0.0,
            sub_n: 0,
            subs: Vec::new(),
            factor,
            tp_gain: tp_phases(factor).iter().map(|t| t.iter().map(|x| x.abs()).sum::<f64>()).fold(0.0, f64::max),
            phases: tp_phases(factor),
            history: vec![[0.0; TP_TAPS]; channels],
            true_peak: 0.0,
            sample_peak: 0.0,
            frame_len,
            window: crate::spectral::hann(frame_len),
            band_of_bin,
            mid: Vec::with_capacity(frame_len),
            side: Vec::with_capacity(frame_len),
            half_k: Vec::new(),
            half_acc: 0.0,
            frames: Vec::new(),
            fft: FftPlannerScalar::<f64>::new().plan_fft_forward(frame_len),
            buf: Vec::with_capacity(frame_len),
            samples: 0,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sr as u32
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Whole frames of interleaved samples; a trailing part frame is ignored.
    pub fn push(&mut self, interleaved: &[f32]) {
        let half = self.frame_len / 2;
        for frame in interleaved.chunks_exact(self.channels) {
            let mut k_sum = 0.0;
            for (c, &s) in frame.iter().enumerate() {
                let x = s as f64;
                let a = x.abs();
                if a > self.sample_peak {
                    self.sample_peak = a;
                }
                self.peak_step(c, x);
                let [s1, s2] = &mut self.filters[c];
                let k = s2.run(s1.run(x));
                k_sum += self.weights[c] * k * k;
            }
            self.sub_acc += k_sum;
            self.sub_n += 1;
            if self.sub_n == self.sub_len {
                self.subs.push(self.sub_acc / self.sub_len as f64);
                self.sub_acc = 0.0;
                self.sub_n = 0;
            }
            let (l, r) = if self.channels >= 2 {
                (frame[0] as f64, frame[1] as f64)
            } else {
                (frame[0] as f64, frame[0] as f64)
            };
            self.mid.push((l + r) / 2.0);
            self.side.push((l - r) / 2.0);
            self.half_acc += k_sum;
            if self.mid.len().is_multiple_of(half) {
                self.half_k.push(self.half_acc);
                self.half_acc = 0.0;
            }
            if self.mid.len() == self.frame_len {
                self.spectrum_frame();
                self.mid.drain(..half);
                self.side.drain(..half);
            }
            self.samples += 1;
        }
    }

    fn spectrum_frame(&mut self) {
        let n = self.frame_len;
        let k_ms = self.half_k.iter().rev().take(2).sum::<f64>() / n as f64;
        if self.half_k.len() > 2 {
            self.half_k.drain(..self.half_k.len() - 2);
        }
        let mut out = Frame { k_ms, mid: [0.0; N_BANDS], side: [0.0; N_BANDS] };
        // One complex FFT for both: mid as the real part, side as the imaginary, split by symmetry.
        let buf = &mut self.buf;
        buf.clear();
        buf.extend(self.mid.iter().zip(&self.side).zip(&self.window).map(|((m, s), w)| Complex::new(m * w, s * w)));
        self.fft.process(buf);
        for b in 0..=n / 2 {
            let Some(i) = self.band_of_bin[b] else { continue };
            let z = buf[b];
            let zc = buf[(n - b) % n].conj();
            out.mid[i] += ((z + zc) * 0.5).norm_sqr();
            out.side[i] += ((z - zc) * 0.5).norm_sqr();
        }
        self.frames.push(out);
    }

    /// One sample of channel `c` through the true-peak interpolator.
    fn peak_step(&mut self, c: usize, x: f64) {
        let h = &mut self.history[c];
        h.copy_within(1.., 0);
        h[TP_TAPS - 1] = x;
        // Interpolate only where it could beat the peak so far: no phase can exceed the history's largest
        // sample times the phases' largest sum of absolute taps.
        if self.factor > 1 && h.iter().fold(0.0f64, |m, v| m.max(v.abs())) * self.tp_gain > self.true_peak {
            for taps in &self.phases {
                let mut v = 0.0;
                for (t, hx) in taps.iter().zip(h.iter()) {
                    v += t * hx;
                }
                if v.abs() > self.true_peak {
                    self.true_peak = v.abs();
                }
            }
        } else if x.abs() > self.true_peak {
            self.true_peak = x.abs();
        }
    }

    /// The measurements of everything pushed so far.
    pub fn finish(mut self) -> Mix {
        // Flush the interpolator with silence so a peak in the last few samples is still found; the padding
        // touches nothing else.
        for c in 0..self.channels {
            for _ in 0..TP_TAPS {
                self.peak_step(c, 0.0);
            }
        }
        let lk = |ms: f64| -0.691 + 10.0 * libm::log10(ms);
        let blocks = windows(&self.subs, MOMENTARY_SUBS);
        let integrated = gated_mean(&blocks, RELATIVE_GATE).map(lk);
        let short = windows(&self.subs, SHORT_TERM_SUBS);
        let lra = loudness_range(&short);
        let max_of = |v: &[f64]| v.iter().cloned().fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
        let db = |a: f64| if a > 0.0 { Some(20.0 * libm::log10(a)) } else { None };
        let true_peak = db(self.true_peak.max(self.sample_peak));
        let gate = integrated.map(|l| (l + RELATIVE_GATE).max(ABSOLUTE_GATE)).unwrap_or(ABSOLUTE_GATE);
        let (mut mid, mut side, mut kept) = ([0.0; N_BANDS], [0.0; N_BANDS], 0usize);
        for f in &self.frames {
            if f.k_ms > 0.0 && lk(f.k_ms) >= gate {
                for i in 0..N_BANDS {
                    mid[i] += f.mid[i];
                    side[i] += f.side[i];
                }
                kept += 1;
            }
        }
        let present: Vec<bool> = (0..N_BANDS).map(|i| self.band_of_bin.contains(&Some(i))).collect();
        Mix {
            sample_rate: self.sr as u32,
            channels: self.channels,
            seconds: self.samples as f64 / self.sr,
            integrated,
            lra,
            max_momentary: max_of(&blocks).filter(|&m| m > 0.0).map(lk),
            max_short_term: max_of(&short).filter(|&m| m > 0.0).map(lk),
            true_peak,
            sample_peak: db(self.sample_peak),
            frames_kept: kept,
            mid: mid.to_vec(),
            side: side.to_vec(),
            present,
        }
    }
}

fn band_centre(k: i32) -> f64 {
    1000.0 * libm::pow(10.0, k as f64 / 10.0)
}

/// The third-octave band centres, rounded to the nominal-ish values shown on cards (25, 31.5, 40 ... 16000 Hz).
pub fn band_centres() -> Vec<f64> {
    BAND_K.map(|k| round_dec(band_centre(k), if band_centre(k) < 100.0 { 1 } else { 0 })).collect()
}

/// Means of every `n` consecutive sub-blocks, one per sub-block step (75% overlap for the 400 ms block, as
/// BS.1770 has it; 10 per second for the short-term, as Tech 3342 has it).
fn windows(subs: &[f64], n: usize) -> Vec<f64> {
    if subs.len() < n {
        return Vec::new();
    }
    (0..=subs.len() - n).map(|j| subs[j..j + n].iter().sum::<f64>() / n as f64).collect()
}

/// The mean square of the blocks that pass the absolute gate and then the relative gate `rel` LU below the
/// absolute-gated loudness; None if no block passes.
fn gated_mean(blocks: &[f64], rel: f64) -> Option<f64> {
    let abs_ms = from_lufs(ABSOLUTE_GATE);
    let above: Vec<f64> = blocks.iter().cloned().filter(|&z| z > abs_ms).collect();
    if above.is_empty() {
        return None;
    }
    let rel_ms = above.iter().sum::<f64>() / above.len() as f64 * libm::pow(10.0, rel / 10.0);
    let kept: Vec<f64> = above.into_iter().filter(|&z| z > rel_ms).collect();
    (!kept.is_empty()).then(|| kept.iter().sum::<f64>() / kept.len() as f64)
}

fn from_lufs(l: f64) -> f64 {
    libm::pow(10.0, (l + 0.691) / 10.0)
}

/// EBU Tech 3342: the short-term loudnesses past the absolute gate and the -20 LU relative gate, 95th minus 10th
/// percentile; None with no 3 s window above the gates.
fn loudness_range(short: &[f64]) -> Option<f64> {
    let abs_ms = from_lufs(ABSOLUTE_GATE);
    let above: Vec<f64> = short.iter().cloned().filter(|&z| z > abs_ms).collect();
    if above.is_empty() {
        return None;
    }
    let rel_ms = above.iter().sum::<f64>() / above.len() as f64 * libm::pow(10.0, LRA_RELATIVE_GATE / 10.0);
    let mut l: Vec<f64> = above.into_iter().filter(|&z| z > rel_ms).map(|z| -0.691 + 10.0 * libm::log10(z)).collect();
    if l.is_empty() {
        return None;
    }
    l.sort_by(|a, b| a.total_cmp(b));
    Some(crate::np::percentile(&l, 95.0) - crate::np::percentile(&l, 10.0))
}

/// What `Meter::finish` measured. Levels are dB (LUFS for loudness, dBTP and dBFS for peaks).
#[derive(Clone, Debug)]
pub struct Mix {
    pub sample_rate: u32,
    pub channels: usize,
    pub seconds: f64,
    pub integrated: Option<f64>,
    pub lra: Option<f64>,
    pub max_momentary: Option<f64>,
    pub max_short_term: Option<f64>,
    pub true_peak: Option<f64>,
    pub sample_peak: Option<f64>,
    /// How many spectrum frames passed the gate.
    pub frames_kept: usize,
    /// Mid ((L+R)/2) and side ((L-R)/2) power per third-octave band, summed over the kept frames.
    pub mid: Vec<f64>,
    pub side: Vec<f64>,
    /// Which bands lie below the Nyquist frequency.
    pub present: Vec<bool>,
}

/// One of the mix notes, with what it is about (`Mix::note_items`).
#[derive(Clone, Debug, PartialEq)]
pub struct MixNote {
    pub kind: &'static str,
    pub region: Option<&'static str>,
    pub text: String,
}

impl MixNote {
    fn into_json(self) -> Json {
        Json::obj().with("kind", self.kind).with("region", self.region).with("text", self.text)
    }
}

impl Mix {
    /// Measure mono or interleaved audio in one go.
    pub fn measure(interleaved: &[f32], sr: u32, channels: usize) -> Option<Mix> {
        let mut m = Meter::new(sr, channels)?;
        m.push(interleaved);
        Some(m.finish())
    }

    /// Peak to loudness ratio (true peak minus integrated loudness), how much the master's peaks stand above its
    /// loudness: low for a heavily limited master.
    pub fn plr(&self) -> Option<f64> {
        Some(self.true_peak? - self.integrated?)
    }

    /// Each present band's level in dB relative to the total over the present bands (None for bands above Nyquist
    /// or with no energy).
    pub fn band_levels(&self) -> Vec<Option<f64>> {
        let total: f64 = (0..N_BANDS).filter(|&i| self.present[i]).map(|i| self.mid[i] + self.side[i]).sum();
        (0..N_BANDS)
            .map(|i| {
                let p = self.mid[i] + self.side[i];
                (self.present[i] && p > 0.0 && total > 0.0).then(|| 10.0 * libm::log10(p / total))
            })
            .collect()
    }

    /// The slope of the band levels against octaves (dB per octave), fitted from 63 Hz to 10 kHz.
    pub fn tilt(&self) -> Option<f64> {
        let (x, y) = self.fit_points();
        (x.len() >= 3).then(|| polyfit1(&x, &y).0)
    }

    fn fit_points(&self) -> (Vec<f64>, Vec<f64>) {
        let levels = self.band_levels();
        let mut x = Vec::new();
        let mut y = Vec::new();
        for (k, l) in BAND_K.zip(levels) {
            let fc = band_centre(k);
            if let (Some(l), true) = (l, (TILT_FROM_HZ..TILT_TO_HZ).contains(&fc)) {
                x.push(libm::log2(fc / 1000.0));
                y.push(l);
            }
        }
        (x, y)
    }

    /// Each region's mean level against the reference tilt, in dB: positive is more than the reference (bass
    /// heavy, bright), negative less. The reference line is placed so the fitted bands average zero against it.
    pub fn balance(&self) -> Vec<(&'static str, Option<f64>)> {
        let (x, y) = self.fit_points();
        if x.len() < 3 {
            return REGIONS.iter().map(|r| (r.0, None)).collect();
        }
        let dev: Vec<f64> = x.iter().zip(&y).map(|(x, y)| y - REFERENCE_TILT_DB_PER_OCTAVE * x).collect();
        let offset = dev.iter().sum::<f64>() / dev.len() as f64;
        let levels = self.band_levels();
        REGIONS
            .iter()
            .map(|&(name, lo, hi)| {
                let d: Vec<f64> = BAND_K
                    .zip(&levels)
                    .filter_map(|(k, l)| {
                        let fc = band_centre(k);
                        let l = (*l)?;
                        (fc >= lo && fc < hi && (TILT_FROM_HZ / 2.0..TILT_TO_HZ * 1.6).contains(&fc))
                            .then(|| l - REFERENCE_TILT_DB_PER_OCTAVE * libm::log2(fc / 1000.0) - offset)
                    })
                    .collect();
                (name, (!d.is_empty()).then(|| d.iter().sum::<f64>() / d.len() as f64))
            })
            .collect()
    }

    /// The side's share of each region's power, 0 (mono) to 1 (all side, out of phase); about 0.5 for unrelated
    /// left and right. None for mono audio.
    pub fn width(&self) -> Option<Vec<(&'static str, Option<f64>)>> {
        if self.channels < 2 {
            return None;
        }
        Some(
            REGIONS
                .iter()
                .map(|&(name, lo, hi)| {
                    let (mut m, mut s) = (0.0, 0.0);
                    for (i, k) in BAND_K.enumerate() {
                        let fc = band_centre(k);
                        if self.present[i] && fc >= lo && fc < hi {
                            m += self.mid[i];
                            s += self.side[i];
                        }
                    }
                    (name, (m + s > 0.0).then_some(s / (m + s)))
                })
                .collect(),
        )
    }

    /// Left-right correlation over the kept frames, (mid - side) / (mid + side): 1 for mono, 0 for unrelated
    /// channels, negative for out of phase. None for mono audio.
    pub fn correlation(&self) -> Option<f64> {
        if self.channels < 2 {
            return None;
        }
        let m: f64 = self.mid.iter().sum();
        let s: f64 = self.side.iter().sum();
        (m + s > 0.0).then_some((m - s) / (m + s))
    }

    /// Plain-language notes from the measurements, for the card.
    pub fn notes(&self) -> Vec<String> {
        self.note_items().into_iter().map(|n| n.text).collect()
    }

    /// The notes with what each is about: `kind` is "loudness" (loudness and true peak), "balance" or "width"
    /// (width and phase), and `region` the balance or width region a note is about, if one.
    pub fn note_items(&self) -> Vec<MixNote> {
        let mut out = Vec::new();
        let mut push =
            |kind: &'static str, region: Option<&'static str>, text: String| out.push(MixNote { kind, region, text });
        if let (Some(l), Some(plr)) = (self.integrated, self.plr()) {
            if plr < PLR_SQUASHED {
                push(
                    "loudness",
                    None,
                    format!("Heavily limited master: {l:.1} LUFS with peaks only {plr:.1} dB above it"),
                );
            } else if plr > PLR_OPEN {
                push("loudness", None, format!("Open dynamics: {l:.1} LUFS with peaks {plr:.1} dB above it"));
            }
        }
        if let Some(tp) = self.true_peak {
            if tp > TRUE_PEAK_CEILING {
                push(
                    "loudness",
                    None,
                    format!("True peak {tp:.1} dBTP, above -1: may clip once encoded to MP3 or AAC"),
                );
            }
        }
        let words = [
            ("low", "Bass heavy", "Light in the bass"),
            ("low_mid", "Thick low mids", "Thin low mids"),
            ("high_mid", "Forward upper mids", "Recessed upper mids"),
            ("high", "Bright top", "Dark top"),
        ];
        for (name, d) in self.balance() {
            let Some(d) = d else { continue };
            if d.abs() >= BALANCE_NOTE_DB {
                let (heavy, light) = words.iter().find(|w| w.0 == name).map(|w| (w.1, w.2)).unwrap_or(("", ""));
                push(
                    "balance",
                    Some(name),
                    format!("{} by {:.1} dB against the reference tilt", if d > 0.0 { heavy } else { light }, d.abs()),
                );
            }
        }
        if let Some(w) = self.width() {
            if let Some((_, Some(low))) = w.first() {
                if *low > WIDE_LOWS {
                    push(
                        "width",
                        Some("low"),
                        format!("Lows are wide ({:.0}% side): they may thin out in mono", low * 100.0),
                    );
                }
            }
        }
        if let Some(c) = self.correlation() {
            if c < 0.0 {
                push("width", None, format!("Left and right are partly out of phase (correlation {c:.2})"));
            }
        }
        out
    }

    /// The card's `extras["mix"]`.
    pub fn to_json(&self) -> Json {
        let r = |v: Option<f64>, nd: usize| v.map(|v| round_dec(v, nd));
        let regions = |v: Vec<(&'static str, Option<f64>)>, nd: usize| {
            v.into_iter().fold(Json::obj(), |o, (k, x)| o.with(k, r(x, nd)))
        };
        let levels: Vec<Option<f64>> = self.band_levels().into_iter().map(|l| r(l, 1)).collect();
        Json::obj()
            .with("lufs", r(self.integrated, 1))
            .with("lra", r(self.lra, 1))
            .with("true_peak_dbtp", r(self.true_peak, 1))
            .with("sample_peak_dbfs", r(self.sample_peak, 1))
            .with("plr_db", r(self.plr(), 1))
            .with("max_momentary_lufs", r(self.max_momentary, 1))
            .with("max_short_term_lufs", r(self.max_short_term, 1))
            .with("tilt_db_per_octave", r(self.tilt(), 2))
            .with("balance_db", regions(self.balance(), 1))
            .with("width", self.width().map(|w| regions(w, 2)))
            .with("correlation", r(self.correlation(), 2))
            .with("bands_hz", band_centres())
            .with("bands_db", levels)
            .with("notes", self.notes())
            .with("note_items", self.note_items().into_iter().map(MixNote::into_json).collect::<Vec<_>>())
            .with("channels", self.channels)
            .with("sample_rate", self.sample_rate as i64)
            .with("reference_tilt_db_per_octave", REFERENCE_TILT_DB_PER_OCTAVE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, sr: u32, secs: f64, amp: f64, phase: f64) -> Vec<f32> {
        let n = (sr as f64 * secs) as usize;
        (0..n)
            .map(|i| (amp * libm::sin(2.0 * core::f64::consts::PI * freq * i as f64 / sr as f64 + phase)) as f32)
            .collect()
    }

    fn stereo(l: &[f32], r: &[f32]) -> Vec<f32> {
        l.iter().zip(r).flat_map(|(a, b)| [*a, *b]).collect()
    }

    #[test]
    fn k_weighting_matches_the_standard_at_48k() {
        // BS.1770-4 Annex 1, tables 1 and 2.
        let [(b, a), (b2, a2)] = k_weighting(48000.0);
        let close = |x: f64, y: f64| (x - y).abs() < 1e-8;
        assert!(close(b[0], 1.53512485958697) && close(b[1], -2.69169618940638) && close(b[2], 1.19839281085285));
        assert!(close(a[0], -1.69065929318241) && close(a[1], 0.73248077421585));
        assert_eq!(b2, [1.0, -2.0, 1.0]);
        assert!(close(a2[0], -1.99004745483398) && close(a2[1], 0.99007225036621));
    }

    #[test]
    fn a_1k_sine_at_minus_20_dbfs_in_both_channels_reads_minus_20_lufs() {
        // Tech 3341's first test: 1 kHz at -20 dBFS in both stereo channels is -20 LUFS (to within 0.1 LU).
        for sr in [44100, 48000] {
            let s = sine(1000.0, sr, 20.0, 0.1, 0.0);
            let m = Mix::measure(&stereo(&s, &s), sr, 2).unwrap();
            let l = m.integrated.unwrap();
            assert!((l + 20.0).abs() < 0.1, "{sr}: {l}");
            // Its peak is -20 dBTP too: a sine has no headroom above its loudness.
            assert!(m.plr().unwrap().abs() < 0.2, "{:?}", m.plr());
            assert!(m.width().unwrap().iter().all(|(_, w)| w.unwrap_or(0.0) < 1e-6));
            assert!((m.correlation().unwrap() - 1.0).abs() < 1e-9);
        }
    }

    #[test]
    fn the_gates_ignore_silence_and_quiet_parts() {
        // Tech 3341 test 3 in spirit: 10 s at -36, 60 s at -23, 10 s at -36 dBFS reads -23 LUFS.
        let sr = 48000;
        let mut s = sine(1000.0, sr, 10.0, libm::pow(10.0, -36.0 / 20.0), 0.0);
        s.extend(sine(1000.0, sr, 60.0, libm::pow(10.0, -23.0 / 20.0), 0.0));
        s.extend(sine(1000.0, sr, 10.0, libm::pow(10.0, -36.0 / 20.0), 0.0));
        s.extend(vec![0.0; sr as usize * 5]);
        let m = Mix::measure(&stereo(&s, &s), sr, 2).unwrap();
        // Two channels add 3 dB on top of the sine's -3 dB RMS: a sine at -23 dBFS peak is -23 LUFS.
        assert!((m.integrated.unwrap() + 23.0).abs() < 0.1, "{:?}", m.integrated);
        assert!(Mix::measure(&vec![0.0; 48000 * 2], 48000, 1).unwrap().integrated.is_none());
    }

    #[test]
    fn loudness_range_of_a_step_is_the_step() {
        // Tech 3342 test 1 in spirit: 20 s at -20 then 20 s at -30 LUFS gives LRA 10 LU (to within 1 LU).
        let sr = 48000;
        let mut s = sine(1000.0, sr, 20.0, libm::pow(10.0, -20.0 / 20.0), 0.0);
        s.extend(sine(1000.0, sr, 20.0, libm::pow(10.0, -30.0 / 20.0), 0.0));
        let m = Mix::measure(&stereo(&s, &s), sr, 2).unwrap();
        let lra = m.lra.unwrap();
        assert!((lra - 10.0).abs() < 1.0, "{lra}");
    }

    #[test]
    fn true_peak_finds_the_peak_between_samples() {
        // A sine at a quarter of the rate, sampled 45 degrees off its peaks: samples reach 0.707, the wave 1.0.
        let sr = 48000;
        let s = sine(12000.0, sr, 1.0, 1.0, core::f64::consts::PI / 4.0);
        let m = Mix::measure(&s, sr, 1).unwrap();
        assert!((m.sample_peak.unwrap() + 3.01).abs() < 0.05, "{:?}", m.sample_peak);
        assert!(m.true_peak.unwrap().abs() < 0.6, "{:?}", m.true_peak);
    }

    #[test]
    fn width_and_balance_follow_the_signal() {
        let sr = 44100;
        // Uncorrelated left and right noise: width about 0.5 everywhere, correlation near 0.
        let mut seed = 12345u64;
        let mut noise = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as f64 / (1u64 << 31) as f64 - 1.0) as f32 * 0.2
        };
        let l: Vec<f32> = (0..sr as usize * 10).map(|_| noise()).collect();
        let r: Vec<f32> = (0..sr as usize * 10).map(|_| noise()).collect();
        let m = Mix::measure(&stereo(&l, &r), sr, 2).unwrap();
        for (_, w) in m.width().unwrap() {
            assert!((w.unwrap() - 0.5).abs() < 0.05);
        }
        assert!(m.correlation().unwrap().abs() < 0.05);
        // White noise rises 3 dB per octave in third-octave bands, so the top reads bright and the bass light.
        let tilt = m.tilt().unwrap();
        assert!((tilt - 3.0).abs() < 0.3, "{tilt}");
        let b = m.balance();
        assert!(b[0].1.unwrap() < -2.0 && b[3].1.unwrap() > 2.0, "{b:?}");
        assert!(m.notes().iter().any(|n| n.starts_with("Bright top")));
        // Each note says what it is about, in the same order as the plain list.
        let items = m.note_items();
        assert_eq!(items.iter().map(|n| n.text.clone()).collect::<Vec<_>>(), m.notes());
        let find = |start: &str| items.iter().find(|n| n.text.starts_with(start)).unwrap();
        assert_eq!((find("Bright top").kind, find("Bright top").region), ("balance", Some("high")));
        assert_eq!((find("Light in the bass").kind, find("Light in the bass").region), ("balance", Some("low")));
        assert_eq!((find("Lows are wide").kind, find("Lows are wide").region), ("width", Some("low")));
        let json = m.to_json();
        let Some(Json::Arr(list)) = json.get("note_items") else { panic!("{json:?}") };
        assert_eq!(list.len(), items.len());
        assert_eq!(
            list[0].get("text"),
            json.get("notes").and_then(|n| if let Json::Arr(a) = n { a.first() } else { None })
        );
    }

    #[test]
    fn loudness_and_phase_notes_have_their_kinds() {
        // A full-scale sine in antiphase: peaks above -1 dBTP and left and right out of phase.
        let sr = 48000;
        let s = sine(1000.0, sr, 5.0, 1.0, 0.0);
        let inv: Vec<f32> = s.iter().map(|x| -x).collect();
        let m = Mix::measure(&stereo(&s, &inv), sr, 2).unwrap();
        let items = m.note_items();
        let tp = items.iter().find(|n| n.text.starts_with("True peak")).unwrap();
        assert_eq!((tp.kind, tp.region), ("loudness", None));
        let phase = items.iter().find(|n| n.text.starts_with("Left and right")).unwrap();
        assert_eq!((phase.kind, phase.region), ("width", None));
        assert!(items.iter().all(|n| ["loudness", "balance", "width"].contains(&n.kind)));
    }

    #[test]
    fn pieces_measure_the_same_as_the_whole() {
        let sr = 44100;
        let s = sine(440.0, sr, 3.0, 0.3, 0.0);
        let whole = Mix::measure(&s, sr, 1).unwrap();
        let mut m = Meter::new(sr, 1).unwrap();
        for c in s.chunks(1152) {
            m.push(c);
        }
        let parts = m.finish();
        assert_eq!(whole.to_json(), parts.to_json());
    }

    #[test]
    fn bands_above_nyquist_are_left_out() {
        let s = sine(1000.0, 22050, 2.0, 0.3, 0.0);
        let m = Mix::measure(&s, 22050, 1).unwrap();
        let levels = m.band_levels();
        assert!(levels[N_BANDS - 1].is_none());
        assert!(m.width().is_none());
        assert!(Meter::new(500, 2).is_none() && Meter::new(44100, 0).is_none());
        // 5.0 and quad would need their layout to weight the surrounds; they are left unmeasured.
        assert!(Meter::new(48000, 5).is_none() && Meter::new(48000, 4).is_none() && Meter::new(48000, 6).is_some());
    }

    #[test]
    fn a_peak_in_the_last_samples_is_still_found() {
        // Silence, then six samples of a full-scale 12 kHz sine 45 degrees off its peaks: samples reach 0.707,
        // the wave about 1.0 between them.
        let mut s = vec![0.0f32; 4800];
        s.extend(sine(12000.0, 48000, 6.0 / 48000.0, 1.0, core::f64::consts::PI / 4.0));
        let m = Mix::measure(&s, 48000, 1).unwrap();
        assert!(m.true_peak.unwrap() > m.sample_peak.unwrap() + 1.0, "{:?} {:?}", m.true_peak, m.sample_peak);
    }
}
