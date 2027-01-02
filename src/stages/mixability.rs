//! The mixability stage: how clean a track's opening and closing are to mix on, in the card's
//! `extras["mixability"]` (docs/rust-engine.md#intro-and-outro-mixability).
//!
//! It reads the mono signal only, so it needs no other stage. Everything is f64, summed in a fixed order, with
//! the maths functions from `libm`, so the native and WebAssembly builds give the same numbers.

use super::Ctx;
use crate::card::Card;
use crate::json::Json;
use crate::np;
use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlannerScalar};
use std::ops::Range;
use std::sync::Arc;

/// The stretch at each end that is read for a beat and for a fade, in seconds.
const EDGE_S: f64 = 16.0;

const KICK_FFT: usize = 2048;
const KICK_HOP: usize = 256;
const KICK_LO_HZ: f64 = 35.0;
const KICK_HI_HZ: f64 = 150.0;
const BPM_MIN: f64 = 80.0;
const BPM_MAX: f64 = 150.0;

const SILENCE_DB: f64 = -50.0;
const SILENCE_FRAME_S: f64 = 0.05;
/// Silence before the music longer than this is flagged.
const LEADING_SILENCE_S: f64 = 2.0;

const FADE_DROP_DB: f64 = 10.0;
const FADE_MIN_S: f64 = 4.0;
const FADE_SLOPE_DB_S: f64 = 0.75;
const FADE_R2: f64 = 0.72;
const FADE_MONOTONIC: f64 = 0.75;
const FADE_HALF_SHARE: f64 = 0.18;
const FADE_FLOOR_DB: f64 = -60.0;

const WIN_S: f64 = 1.0;
const WIN_HOP_S: f64 = 0.5;
const WIN_FFT: usize = 4096;
const HIGH_HZ: f64 = 4000.0;
/// The smoothing of the window series, in windows (about 5 s, odd so it stays centred).
const SMOOTH: usize = 11;
/// Shortest full stretch, shortest quiet stretch before a drop, and shortest full one after it, in windows.
const FULL_RUN: usize = 16;
const LOW_RUN: usize = 12;
const DROP_RUN: usize = 8;

/// The largest the raw score can be: both beats, the length and the quality term at their best.
const MAX_RAW_SCORE: f64 = 9.3;

/// What the stage measures. Times are seconds from the start.
#[derive(Clone, Debug, PartialEq)]
pub struct Mixability {
    /// How well the track suits mixing, 0 to 1, from the other fields and the length.
    pub score: f64,
    /// How steady a kick the first and the last 16 s have, 0 to 1.
    pub intro_beat: f64,
    pub outro_beat: f64,
    pub fade_in: bool,
    pub fade_out: bool,
    pub leading_silence_s: f64,
    /// The silence before the music is longer than 2 s.
    pub leading_silence: bool,
    /// Both ends start and stop at full level, as in a track cut out of a continuous mix.
    pub mixed_cut: bool,
    /// Where the track first is full, and where it last stops being so. None when no stretch of 8 s is.
    pub intro_end_s: Option<f64>,
    pub outro_start_s: Option<f64>,
    /// The first jump from at least 6 s of a thin sound into a full one.
    pub drop_s: Option<f64>,
}

impl Mixability {
    /// Measures mono audio at `sr` Hz (the engine's own rate, 22,050 Hz). None without any audio.
    pub fn measure(y: &[f32], sr: f64) -> Option<Mixability> {
        if y.is_empty() {
            return None;
        }
        let duration = y.len() as f64 / sr;
        let edge = samples(EDGE_S, sr).min(y.len());
        let intro_beat = beat_strength(&y[..edge], sr);
        let outro_beat = beat_strength(&y[y.len() - edge..], sr);
        let leading_silence_s = leading_silence(y, sr);
        let win = Windows::new(y, sr);
        let full = Fullness::new(&win, duration);
        let (fade_in, fade_out) = fades(&win.rms, full.body_rms, duration);
        let mixed_cut = cut_mid_blend(y, sr, &full, leading_silence_s, duration);
        let leading_silence = leading_silence_s > LEADING_SILENCE_S;
        let flag = |on: bool, cost: f64| if on { cost } else { 0.0 };
        // The quality term (0.8 at best) is halfway: the engine doesn't judge the file's quality.
        let raw = 3.0 * intro_beat + 3.0 * outro_beat + 2.5 * duration.min(360.0) / 360.0 + 0.8 * 0.5
            - flag(fade_out, 1.5)
            - flag(fade_in, 1.0)
            - flag(mixed_cut, 3.0)
            - flag(leading_silence, 0.3);
        Some(Mixability {
            score: np::round_dec(raw.clamp(0.0, MAX_RAW_SCORE) / MAX_RAW_SCORE, 3),
            intro_beat,
            outro_beat,
            fade_in,
            fade_out,
            leading_silence_s,
            leading_silence,
            mixed_cut,
            intro_end_s: full.intro_end_s,
            outro_start_s: full.outro_start_s,
            drop_s: full.drop_s,
        })
    }

    /// The card's `extras["mixability"]`.
    pub fn to_json(&self) -> Json {
        Json::obj()
            .with("score", self.score)
            .with("intro_beat", self.intro_beat)
            .with("outro_beat", self.outro_beat)
            .with("fade_in", self.fade_in)
            .with("fade_out", self.fade_out)
            .with("leading_silence", self.leading_silence)
            .with("leading_silence_s", self.leading_silence_s)
            .with("mixed_cut", self.mixed_cut)
            .with("intro_end_s", self.intro_end_s)
            .with("outro_start_s", self.outro_start_s)
            .with("drop_s", self.drop_s)
    }
}

pub fn run(ctx: &mut Ctx, card: &mut Card) -> Result<(), String> {
    let m = Mixability::measure(&ctx.y, ctx.sr).ok_or("no audio to measure")?;
    card.extras.set("mixability", m.to_json());
    Ok(())
}

fn samples(seconds: f64, sr: f64) -> usize {
    (np::round_half_even(seconds * sr) as usize).max(1)
}

fn rms(y: &[f32]) -> f64 {
    libm::sqrt(y.iter().map(|&v| v as f64 * v as f64).sum::<f64>() / y.len().max(1) as f64)
}

fn db(level: f64) -> f64 {
    20.0 * libm::log10(level.max(1e-10))
}

/// Power spectra of real frames under a symmetric Hann window.
struct Power {
    win: Vec<f64>,
    fft: Arc<dyn Fft<f64>>,
    buf: Vec<Complex<f64>>,
    scratch: Vec<Complex<f64>>,
}

impl Power {
    fn new(n: usize) -> Power {
        let step = 2.0 * core::f64::consts::PI / (n - 1) as f64;
        let fft = FftPlannerScalar::<f64>::new().plan_fft_forward(n);
        Power {
            win: (0..n).map(|k| 0.5 - 0.5 * libm::cos(step * k as f64)).collect(),
            buf: vec![Complex::new(0.0, 0.0); n],
            scratch: vec![Complex::new(0.0, 0.0); fft.get_inplace_scratch_len()],
            fft,
        }
    }

    /// (power in `band`, power in all bins) of one frame, which is as long as the window.
    fn of(&mut self, frame: &[f32], band: Range<usize>) -> (f64, f64) {
        for ((c, &v), w) in self.buf.iter_mut().zip(frame).zip(&self.win) {
            *c = Complex::new(v as f64 * w, 0.0);
        }
        self.fft.process_with_scratch(&mut self.buf, &mut self.scratch);
        let bins = &self.buf[..self.win.len() / 2 + 1];
        let sum = |b: &[Complex<f64>]| b.iter().map(|c| c.re * c.re + c.im * c.im).sum::<f64>();
        (sum(&bins[band]), sum(bins))
    }
}

/// How steady a kick the stretch has, 0 to 1: the best autocorrelation of the kick band's attacks over the lags
/// of 80 to 150 BPM, held back when the band is weak or the kick covers only part of the stretch.
fn beat_strength(y: &[f32], sr: f64) -> f64 {
    if y.len() < (3.0 * sr) as usize || rms(y) < 1e-4 {
        return 0.0;
    }
    let bin_hz = sr / KICK_FFT as f64;
    let band = libm::ceil(KICK_LO_HZ / bin_hz) as usize..libm::floor(KICK_HI_HZ / bin_hz) as usize + 1;
    let mut power = Power::new(KICK_FFT);
    let (mut kick, mut all) = (0.0, 0.0);
    let env: Vec<f64> = y
        .windows(KICK_FFT)
        .step_by(KICK_HOP)
        .map(|frame| {
            let (k, t) = power.of(frame, band.clone());
            kick += k;
            all += t;
            libm::sqrt(k)
        })
        .collect();
    if env.len() < 17 || all <= 1e-12 {
        return 0.0;
    }
    // Hi-hats or noise alone are no kick.
    let presence = (kick / all / 0.08).min(1.0);
    if presence <= 0.05 {
        return 0.0;
    }
    // Nor is a steady low drone.
    let level = np::mean(&env);
    if level <= 1e-9 || np::std(&env) / level < 0.08 {
        return 0.0;
    }
    let onset: Vec<f64> = env.windows(2).map(|w| (w[1] - w[0]).max(0.0)).collect();
    if onset.iter().cloned().fold(0.0, f64::max) <= 1e-9 {
        return 0.0;
    }
    let mean = np::mean(&onset);
    let x: Vec<f64> = onset.iter().map(|v| v - mean).collect();
    let at_lag = |lag: usize| x[lag..].iter().zip(&x).map(|(a, b)| a * b).sum::<f64>();
    let energy = at_lag(0);
    if energy <= 1e-12 {
        return 0.0;
    }
    let fps = sr / KICK_HOP as f64;
    let first = libm::floor(fps * 60.0 / BPM_MAX) as usize;
    let last = (libm::ceil(fps * 60.0 / BPM_MIN) as usize).min(x.len() - 1);
    let peak = (first..=last).map(at_lag).fold(f64::NEG_INFINITY, f64::max) / energy;
    // The share of seconds with attacks, so a few seconds of kick in a beatless stretch don't count as a beat.
    let seconds: Vec<f64> =
        onset.chunks_exact(np::round_half_even(fps) as usize).map(|s| s.iter().sum::<f64>()).collect();
    let coverage = if seconds.len() >= 2 {
        let strong = np::percentile(&seconds, 90.0);
        if strong > 1e-9 {
            seconds.iter().filter(|&&s| s >= 0.15 * strong).count() as f64 / seconds.len() as f64
        } else {
            0.0
        }
    } else {
        1.0
    };
    np::round_dec((peak * presence * coverage).clamp(0.0, 1.0), 3)
}

/// Seconds before the first 50 ms louder than -50 dBFS; the whole length when there is none.
fn leading_silence(y: &[f32], sr: f64) -> f64 {
    let frame = samples(SILENCE_FRAME_S, sr);
    // A file shorter than a frame is one short frame; otherwise the odd samples at the end don't count.
    let first = if y.len() < frame {
        (db(rms(y)) >= SILENCE_DB).then_some(0)
    } else {
        y.chunks_exact(frame).position(|f| db(rms(f)) >= SILENCE_DB)
    };
    np::round_dec(first.map_or(y.len(), |f| f * frame) as f64 / sr, 2)
}

/// One-second windows, every half second: each one's level and the share of its power above 4 kHz.
struct Windows {
    hop_s: f64,
    rms: Vec<f64>,
    high: Vec<f64>,
}

impl Windows {
    fn new(y: &[f32], sr: f64) -> Windows {
        let (size, hop) = (samples(WIN_S, sr), samples(WIN_HOP_S, sr));
        let padded: Vec<f32>;
        let y = if y.len() < size {
            padded = y.iter().cloned().chain(std::iter::repeat(0.0)).take(size).collect();
            &padded
        } else {
            y
        };
        // The spectrum comes from the middle of the window.
        let skip = (size - WIN_FFT) / 2;
        let band = libm::ceil(HIGH_HZ * WIN_FFT as f64 / sr) as usize..WIN_FFT / 2 + 1;
        let mut power = Power::new(WIN_FFT);
        let (mut levels, mut high) = (Vec::new(), Vec::new());
        for w in y.windows(size).step_by(hop) {
            levels.push(rms(w));
            let (h, all) = power.of(&w[skip..skip + WIN_FFT], band.clone());
            high.push(h / all.max(1e-12));
        }
        Windows { hop_s: hop as f64 / sr, rms: levels, high }
    }
}

/// A centred moving average, the ends held.
fn smooth(x: &[f64]) -> Vec<f64> {
    let width = SMOOTH.min(x.len());
    let left = (width / 2) as isize;
    let last = x.len() as isize - 1;
    (0..x.len() as isize)
        .map(|i| (0..width as isize).map(|k| x[(i - left + k).clamp(0, last) as usize]).sum::<f64>() / width as f64)
        .collect()
}

/// Where the track is full: loud enough against its middle half and, when the middle has any treble, bright
/// enough too.
struct Fullness {
    intro_end_s: Option<f64>,
    outro_start_s: Option<f64>,
    drop_s: Option<f64>,
    /// The middle half's level.
    body_rms: f64,
}

impl Fullness {
    fn new(win: &Windows, duration: f64) -> Fullness {
        let n = win.rms.len();
        let mut out = Fullness { intro_end_s: None, outro_start_s: None, drop_s: None, body_rms: 0.0 };
        if n < 4 {
            out.body_rms = np::median(&win.rms);
            return out;
        }
        let (level, high) = (smooth(&win.rms), smooth(&win.high));
        let body = n / 4..3 * n / 4;
        let (body_rms, body_high) = (np::median(&level[body.clone()]), np::median(&high[body]));
        if body_rms <= 1e-6 {
            return out;
        }
        out.body_rms = body_rms;
        let use_high = body_high >= 0.01;
        let full: Vec<bool> =
            (0..n).map(|i| level[i] >= 0.40 * body_rms && (!use_high || high[i] >= 0.60 * body_high)).collect();
        // Stretches of equal fullness, in order.
        let mut runs: Vec<(bool, Range<usize>)> = Vec::new();
        for (i, &f) in full.iter().enumerate() {
            match runs.last_mut() {
                Some((was, r)) if *was == f => r.end = i + 1,
                _ => runs.push((f, i..i + 1)),
            }
        }
        let long = || runs.iter().filter(|(f, r)| *f && r.len() >= FULL_RUN).map(|(_, r)| r);
        let (Some(first), Some(last)) = (long().next(), long().next_back()) else { return out };
        let at = |i: usize| i as f64 * win.hop_s;
        out.intro_end_s = Some(np::round_dec(at(first.start), 1));
        let end = if last.end < n { at(last.end - 1) + WIN_S } else { duration };
        out.outro_start_s = Some(np::round_dec(end.min(duration), 1));
        out.drop_s = runs.windows(2).find_map(|pair| {
            let ((thin_full, thin), (_, loud)) = (&pair[0], &pair[1]);
            if *thin_full || thin.len() < LOW_RUN || loud.len() < DROP_RUN {
                return None;
            }
            // The 2 s before against the 2 s after.
            let jumps = |x: &[f64]| {
                let (before, after) =
                    (np::median(&x[thin.end - 4..thin.end]), np::median(&x[loud.start..loud.start + 4]));
                before <= 1e-6 || after >= 1.35 * before
            };
            (jumps(&level) || use_high && jumps(&high)).then(|| np::round_dec(at(loud.start), 1))
        });
        out
    }
}

/// (fade in, fade out): a steady ramp of at least 10 dB over at least 4 s at that end of the track.
fn fades(levels: &[f64], body_rms: f64, duration: f64) -> (bool, bool) {
    if duration < 12.0 || levels.len() < 10 {
        return (false, false);
    }
    let body = if body_rms > 0.0 { db(body_rms) } else { -100.0 };
    let n = levels.len().min(np::round_half_even(EDGE_S.min(duration * 0.4) / WIN_HOP_S) as usize + 1);
    // Both are read from the edge inwards, so a fade-out is a rise too.
    let head: Vec<f64> = levels[..n].iter().map(|&v| db(v)).collect();
    let tail: Vec<f64> = levels[levels.len() - n..].iter().rev().map(|&v| db(v)).collect();
    (rises(&head, body), rises(&tail, body))
}

/// Whether the levels (dB, from the edge inwards) start well under the track's body and rise steadily from there.
fn rises(edge: &[f64], body: f64) -> bool {
    let audible = |v: &f64| *v > FADE_FLOOR_DB;
    if edge.iter().filter(|v| audible(v)).count() < 5 {
        return false;
    }
    let start = edge.iter().position(audible).unwrap_or(0);
    let x: Vec<f64> = edge[start..].iter().map(|v| v.max(FADE_FLOOR_DB)).collect();
    let shortest = libm::ceil(FADE_MIN_S / WIN_HOP_S) as usize + 1;
    x[0] <= body - FADE_DROP_DB && (shortest..=x.len()).any(|k| is_ramp(&x[..k]))
}

fn is_ramp(x: &[f64]) -> bool {
    let n = x.len();
    let (mid, rise) = (x[n / 2], x[n - 1] - x[0]);
    // Both halves must move, or a flat stretch with one cliff would pass.
    if rise < FADE_DROP_DB || mid - x[0] < FADE_HALF_SHARE * rise || x[n - 1] - mid < FADE_HALF_SHARE * rise {
        return false;
    }
    let up = x.windows(2).filter(|w| w[1] - w[0] >= -0.5).count();
    if (up as f64) < FADE_MONOTONIC * (n - 1) as f64 {
        return false;
    }
    // A line fitted through the ramp: steep enough, and the levels close to it.
    let (mean_t, mean_x) = ((n - 1) as f64 / 2.0 * WIN_HOP_S, np::mean(x));
    let (mut tt, mut tx, mut xx) = (0.0, 0.0, 0.0);
    for (i, v) in x.iter().enumerate() {
        let (t, d) = (i as f64 * WIN_HOP_S - mean_t, v - mean_x);
        tt += t * t;
        tx += t * d;
        xx += d * d;
    }
    // For a least-squares line, 1 - residuals / total is this.
    tx / tt >= FADE_SLOPE_DB_S && tx * tx / (tt * xx) >= FADE_R2
}

/// Whether the audio starts and stops at full level at both ends, with no intro or outro.
fn cut_mid_blend(y: &[f32], sr: f64, full: &Fullness, silence_s: f64, duration: f64) -> bool {
    if duration < 20.0 || full.body_rms <= 1e-5 || silence_s > 0.02 {
        return false;
    }
    // The outer 100 ms near the body's level, and the outer 20 ms not far under it.
    let loud = |seconds: f64, share: f64| {
        let n = samples(seconds, sr);
        rms(&y[..n]) >= share * full.body_rms && rms(&y[y.len() - n..]) >= share * full.body_rms
    };
    loud(0.1, 0.70)
        && loud(0.02, 0.50)
        && full.intro_end_s.is_some_and(|t| t <= 1.0)
        && full.outro_start_s.is_some_and(|t| t >= duration - 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = crate::SR as f64;

    fn n(seconds: f64) -> usize {
        (seconds * SR) as usize
    }

    /// A kick on every beat: a 50 Hz burst that starts higher, gone after 140 ms.
    fn kick(seconds: f64, bpm: f64) -> Vec<f32> {
        let mut y = vec![0.0f32; n(seconds)];
        let beat = (SR * 60.0 / bpm) as usize;
        for start in (0..y.len()).step_by(beat) {
            let mut phase = 0.0;
            for (i, v) in y[start..].iter_mut().take(n(0.14)).enumerate() {
                let t = i as f64 / SR;
                phase += 2.0 * core::f64::consts::PI * (50.0 + 70.0 * libm::exp(-t / 0.025)) / SR;
                *v = (0.7 * libm::sin(phase) * libm::exp(-t / 0.045) * (t / 0.003).min(1.0)) as f32;
            }
        }
        y
    }

    fn tones(seconds: f64, parts: &[(f64, f64)]) -> Vec<f32> {
        let tone = |t: f64, &(hz, amp): &(f64, f64)| amp * libm::sin(2.0 * core::f64::consts::PI * hz * t);
        (0..n(seconds)).map(|i| parts.iter().map(|p| tone(i as f64 / SR, p)).sum::<f64>() as f32).collect()
    }

    fn add(mut a: Vec<f32>, b: &[f32], at: f64) -> Vec<f32> {
        for (v, w) in a[n(at)..].iter_mut().zip(b) {
            *v += w;
        }
        a
    }

    const BRIGHT: [(f64, f64); 2] = [(440.0, 0.125), (5500.0, 0.2)];
    const PAD: [(f64, f64); 2] = [(220.0, 0.05), (330.0, 0.03)];

    /// Kick alone for 16 s at each end, kick and a bright part between.
    fn club_track() -> Vec<f32> {
        ramp_down(add(kick(64.0, 128.0), &tones(32.0, &BRIGHT), 16.0), 0.25)
    }

    fn full_track(seconds: f64) -> Vec<f32> {
        add(kick(seconds, 124.0), &tones(seconds, &BRIGHT), 0.0)
    }

    fn ramp_down(mut y: Vec<f32>, seconds: f64) -> Vec<f32> {
        let k = n(seconds);
        for (i, v) in y.iter_mut().rev().take(k).enumerate() {
            *v *= i as f32 / k as f32;
        }
        y
    }

    fn reversed(mut y: Vec<f32>) -> Vec<f32> {
        y.reverse();
        y
    }

    fn silence(seconds: f64) -> Vec<f32> {
        vec![0.0; n(seconds)]
    }

    fn measure(y: &[f32]) -> Mixability {
        Mixability::measure(y, SR).unwrap()
    }

    #[test]
    fn a_kick_intro_and_outro_are_clean() {
        let m = measure(&club_track());
        assert!(m.intro_beat >= 0.7 && m.outro_beat >= 0.7, "{m:?}");
        assert!(!m.fade_in && !m.fade_out && !m.leading_silence && !m.mixed_cut, "{m:?}");
        assert!((12.0..=20.0).contains(&m.intro_end_s.unwrap()), "{m:?}");
        assert!((44.0..=52.0).contains(&m.outro_start_s.unwrap()), "{m:?}");
        assert!(m.score >= 0.55, "{m:?}");
    }

    #[test]
    fn fades_are_found_at_the_right_end() {
        let out = ramp_down(full_track(60.0), 10.0);
        let m = measure(&out);
        assert!(m.fade_out && !m.fade_in, "{m:?}");
        // Silence after the fade changes nothing.
        assert!(measure(&[out.clone(), silence(2.0)].concat()).fade_out);

        let fade_in = ramp_down(reversed(out), 0.25);
        let m = measure(&fade_in);
        assert!(m.fade_in && !m.fade_out, "{m:?}");
        let m = measure(&[silence(2.5), fade_in].concat());
        assert!(m.fade_in && m.leading_silence, "{m:?}");

        // A quick stop is no fade.
        assert!(!measure(&ramp_down(full_track(60.0), 1.0)).fade_out);
    }

    #[test]
    fn silence_before_the_music_counts_from_two_seconds() {
        let long = measure(&[silence(3.0), club_track()].concat());
        assert!(long.leading_silence && (2.8..=3.2).contains(&long.leading_silence_s), "{long:?}");
        let short = measure(&[silence(0.8), club_track()].concat());
        assert!(!short.leading_silence && short.leading_silence_s < 1.0, "{short:?}");
    }

    #[test]
    fn a_track_cut_out_of_a_mix_is_flagged() {
        let cut = add(full_track(48.0), &tones(48.0, &[(220.0, 0.35), (330.0, 0.21)]), 0.0);
        let m = measure(&cut);
        assert!(m.mixed_cut, "{m:?}");
        assert!(m.score < measure(&club_track()).score);
        assert!(!measure(&ramp_down(cut, 0.25)).mixed_cut);
    }

    #[test]
    fn the_drop_follows_the_breakdown() {
        let full = full_track(16.0);
        let y = [tones(16.0, &PAD), full.clone(), tones(10.0, &PAD), full, tones(12.0, &PAD)].concat();
        let m = measure(&ramp_down(y, 0.25));
        assert!(m.intro_beat < 0.5 && m.outro_beat < 0.5, "{m:?}");
        assert!((12.0..=20.0).contains(&m.intro_end_s.unwrap()), "{m:?}");
        assert!((54.0..=62.0).contains(&m.outro_start_s.unwrap()), "{m:?}");
        assert!(m.drop_s.is_some(), "{m:?}");

        // Without any treble the level alone decides.
        let y = [tones(14.0, &[(220.0, 0.03)]), kick(32.0, 124.0), tones(14.0, &[(220.0, 0.03)])].concat();
        let m = measure(&y);
        assert!((10.0..=18.0).contains(&m.intro_end_s.unwrap()), "{m:?}");
        assert!((42.0..=50.0).contains(&m.outro_start_s.unwrap()), "{m:?}");
    }

    #[test]
    fn a_drone_or_a_short_kick_is_no_beat() {
        assert!(beat_strength(&tones(16.0, &[(60.0, 0.5)]), SR) < 0.1);
        assert!(beat_strength(&tones(16.0, &[(5500.0, 0.5)]), SR) < 0.1);
        let steady = beat_strength(&kick(16.0, 128.0), SR);
        let brief = beat_strength(&[silence(12.0), kick(4.0, 128.0)].concat(), SR);
        assert!(steady >= 0.7 && brief < 0.5, "{steady} {brief}");
    }

    #[test]
    fn silent_and_tiny_audio_is_measured_without_a_panic() {
        assert!(Mixability::measure(&[], SR).is_none());
        let m = measure(&silence(10.0));
        assert_eq!((m.intro_beat, m.outro_beat, m.leading_silence_s), (0.0, 0.0, 10.0));
        assert!(m.leading_silence && m.intro_end_s.is_none() && !m.fade_in && !m.fade_out && !m.mixed_cut);
        for len in [1, 2, 440, 1102, 2048, 22_049, 22_050, 33_075, 44_100, 66_150, 88_200] {
            measure(&vec![0.5; len]);
            measure(&vec![f32::NAN; len]);
        }
    }

    /// For the check that the native and WebAssembly builds agree (docs/ci.md): silence, a fade-in, a drop and a
    /// fade-out, so that every measurement has something to find.
    #[test]
    #[ignore]
    fn write_mixability_fixture() {
        let y = [silence(2.5), reversed(ramp_down(full_track(20.0), 8.0)), tones(10.0, &PAD), full_track(30.0)];
        crate::testaudio::write_wav_fixture("mixability.wav", &ramp_down(y.concat(), 8.0));
    }
}
