//! Tempo stability, constant-grid drift and tempo-change profiling.
//!
//! Measures how steadily a track holds one tempo across its duration:
//!
//! - **Local tempo curve**: sampled every 3 s from 12 s Hann-windowed stretches of the onset envelope
//!   (falling back to local beat spacing when no onset envelope is given), strictly clamped to
//!   `0.78..=1.28` times the global BPM so half/double-time, 3:2 and 4:3 pulses are never mistaken
//!   for tempo changes.
//! - **Constant-grid drift**: fits one steady grid at the global BPM and measures the median signed
//!   phase error of tracked beats in 16 s windows (4 s step), folded into `[-period/2, +period/2]`.
//!   Tracks `max_drift_ms` (above ~60 ms a single constant beat grid drifts out of sync on a CDJ) and
//!   `steady_share` (fraction of windows within 35 ms).
//! - **Classification**: `"steady"`, `"switch"` (one sustained jump between two steady plateaus),
//!   `"ramp"` (gradual monotonic acceleration or deceleration), `"live"` (drifting performance without
//!   discrete steady plateaus or a monotonic ramp) or `"set"` (two or more sustained tempo switches).

use rustfft::num_complex::Complex;
use rustfft::FftPlannerScalar;

use crate::json::Json;
use crate::np::{median, percentile, polyfit1, round_dec, round_half_even, std, std_f32};

/// Minimum track length (seconds) for tempo-change classification; shorter clips read as steady.
const MIN_DURATION_S: f64 = 20.0;
/// Local tempo estimation window length and step, seconds.
const TEMPO_WIN_S: f64 = 12.0;
const TEMPO_STEP_S: f64 = 3.0;
/// Strict multiplier bounds around the global BPM; excludes 1/2, 2/3, 3/4, 4/3, 3/2 and 2x.
const CLAMP_LO: f64 = 0.78;
const CLAMP_HI: f64 = 1.28;
/// Zero-padded FFT length for 12 s onset windows (~0.63 BPM per bin at 43.07 fps before parabolic fit).
const FFT_N: usize = 4096;
/// Minimum onset standard deviation in a 12 s window (as a fraction of the track's) to estimate tempo.
const MIN_WINDOW_STD_RATIO: f64 = 0.05;

/// Constant-grid drift window length and step, seconds.
const DRIFT_WIN_S: f64 = 16.0;
const DRIFT_STEP_S: f64 = 4.0;
/// Minimum beats inside a drift window to score it.
const MIN_DRIFT_BEATS: usize = 8;
/// Drift threshold (ms) for a window to count as steady.
const STEADY_WINDOW_MS: f64 = 35.0;
/// Constant-grid drift threshold (ms) above which a single steady grid loses sync.
const MAX_STEADY_DRIFT_MS: f64 = 60.0;
/// Circular resultant length below which wrapped phase errors indicate tempo mismatch / spread.
const MIN_PHASE_CONCENTRATION: f64 = 0.85;

/// Minimum samples per sustained plateau (4 x 3 s = 12 s).
const MIN_PLATEAU_SAMPLES: usize = 4;
/// Maximum plateaus searched by piecewise-constant DP.
const MAX_PLATEAUS: usize = 8;
/// Minimum tempo jump for a switch: >= 2.5 BPM or >= 2.5%.
const MIN_SWITCH_BPM: f64 = 2.5;
const MIN_SWITCH_PCT: f64 = 0.025;
/// Penalty (in BPM^2) per extra plateau in 1D piecewise-constant DP.
const SWITCH_PENALTY: f64 = 8.0;
/// Maximum internal standard deviation (BPM) of a steady plateau's interior samples.
const MAX_PLATEAU_STD_BPM: f64 = 1.2;
/// Maximum median and 90th-percentile absolute beat phase error (ms) against a plateau's own constant grid.
const MAX_PLATEAU_BEAT_ERR_MS: f64 = 25.0;
const MAX_PLATEAU_BEAT_P90_MS: f64 = 45.0;
/// Maximum duration (seconds) a sharp switch may spend in the middle 20%..80% of its jump.
const MAX_SWITCH_TRANSITION_S: f64 = 15.0;
/// Minimum fraction of a plateau jump covered by a 1-step or 2-step jump right at the cut (rejects smooth waves/ramps).
const MIN_SWITCH_STEP1_SHARE: f64 = 0.30;
const MIN_SWITCH_STEP2_SHARE: f64 = 0.60;
/// Minimum fraction of all curve samples sitting close to their assigned plateau BPM.
const MIN_PLATEAU_INLIER_SHARE: f64 = 0.80;

/// One in this many of a plateau's samples may be odd (a fill, a window over the track's silent tail).
const ODD_SAMPLE_EVERY: usize = 8;
/// Most unsteady samples between two plateaus that count as the change (5 x 3 s), and the fewest samples a plateau
/// needs on either side of one.
const MAX_TRANSITION_SAMPLES: usize = 5;
const MIN_TRANSITION_SIDE: usize = 6;
/// Steadiness (`Envelope::steadiness`) below which a plateau's attacks wander off an even beat, as live playing does.
const MIN_PLATEAU_STEADINESS: f64 = 0.6;
/// Two parts are one tempo when either's fits the other's music at least this well next to the other's own. Tempos that
/// really differ reach about 0.35, and one read two ways at least 0.9.
const SHARED_TEMPO: f64 = 0.6;
/// How far from a plateau's curve tempo `Envelope::line` looks for the tempo that fits its attacks best.
const LINE_SPAN: f64 = 0.01;
/// How much stronger the kick must be on the beat than half a beat away to say which is which.
const KICK_LEAD: f64 = 1.25;

/// Ramp thresholds: gradual monotonic shift >= 3 BPM over >= 20 s without a sharp step.
const MIN_RAMP_S: f64 = 20.0;
const MIN_RAMP_BPM: f64 = 3.0;
const MIN_RAMP_R2: f64 = 0.78;
const MAX_RAMP_RMSE_BPM: f64 = 1.2;
const MIN_RAMP_MONOTONIC: f64 = 0.72;
const MAX_RAMP_SINGLE_STEP_SHARE: f64 = 0.55;

/// One detected tempo transition (a sharp plateau switch or the start of a gradual ramp).
#[derive(Clone, Debug, PartialEq)]
pub struct TempoChange {
    /// Time of the transition in seconds, rounded to 0.1 s.
    pub at_s: f64,
    /// Tempo before the transition in BPM, rounded to 0.1 BPM.
    pub from_bpm: f64,
    /// Tempo after the transition in BPM, rounded to 0.1 BPM.
    pub to_bpm: f64,
    /// `"switch"` for a discrete tempo change, `"ramp"` for a gradual acceleration or deceleration.
    pub kind: &'static str,
}

/// One sustained steady-tempo stretch.
#[derive(Clone, Debug, PartialEq)]
pub struct TempoPlateau {
    /// Stretch start time in seconds, rounded to 0.1 s.
    pub start_s: f64,
    /// Stretch end time in seconds, rounded to 0.1 s.
    pub end_s: f64,
    /// Stretch tempo in BPM, rounded to 0.1 BPM.
    pub bpm: f64,
}

/// Tempo stability, constant-grid drift and tempo-change profile for a track.
#[derive(Clone, Debug, PartialEq)]
pub struct TempoProfile {
    /// Classification: `"steady"`, `"switch"`, `"ramp"`, `"live"` or `"set"`.
    pub kind: &'static str,
    /// Maximum absolute phase drift across 16 s windows against the best constant grid at the global BPM,
    /// in milliseconds (rounded to 0.1 ms).
    pub max_drift_ms: f64,
    /// Fraction of 16 s windows whose constant-grid drift stays within 35 ms (0 to 1, rounded to 3 decimals).
    pub steady_share: f64,
    /// Minimum local tempo across 12 s windows (clamped to `0.78..=1.28` x global BPM), rounded to 0.1 BPM.
    pub min_bpm: f64,
    /// Maximum local tempo across 12 s windows (clamped to `0.78..=1.28` x global BPM), rounded to 0.1 BPM.
    pub max_bpm: f64,
    /// Detected tempo changes in time order (empty for `"steady"` and `"live"`).
    pub changes: Vec<TempoChange>,
    /// Sustained steady plateaus (one for `"steady"`, two for `"switch"`, three or more for `"set"`, empty
    /// for `"ramp"` and `"live"`).
    pub plateaus: Vec<TempoPlateau>,
    /// Local tempo curve every 3 s from 12 s windows: `(time_s, bpm)` pairs rounded to 0.1.
    pub curve: Vec<(f64, f64)>,
}

impl TempoProfile {
    /// Serialises the profile to the JSON shape stored in `card.extras["core.tempo_profile"]` and
    /// `DjResult.to_json()["tempo_profile"]`.
    pub fn to_json(&self) -> Json {
        let changes: Vec<Json> = self
            .changes
            .iter()
            .map(|c| {
                Json::obj()
                    .with("at_s", c.at_s)
                    .with("from_bpm", c.from_bpm)
                    .with("to_bpm", c.to_bpm)
                    .with("kind", c.kind)
            })
            .collect();
        let plateaus: Vec<Json> = self
            .plateaus
            .iter()
            .map(|p| Json::obj().with("start_s", p.start_s).with("end_s", p.end_s).with("bpm", p.bpm))
            .collect();
        let curve: Vec<Json> = self.curve.iter().map(|&(t, b)| Json::Arr(vec![Json::Num(t), Json::Num(b)])).collect();
        Json::obj()
            .with("kind", self.kind)
            .with("max_drift_ms", self.max_drift_ms)
            .with("steady_share", self.steady_share)
            .with("min_bpm", self.min_bpm)
            .with("max_bpm", self.max_bpm)
            .with("changes", Json::Arr(changes))
            .with("plateaus", Json::Arr(plateaus))
            .with("curve", Json::Arr(curve))
    }
}

impl TempoProfile {
    /// Takes the changes' times and tempos from the grid fitted to them, so the two never disagree. `anchors`: (time,
    /// BPM), one per plateau; anything else leaves the profile alone.
    pub(crate) fn follow_grid(&mut self, anchors: &[(f64, f64)]) {
        if anchors.len() != self.plateaus.len() || self.changes.len() + 1 != anchors.len() {
            return;
        }
        for (i, &(time, bpm)) in anchors.iter().enumerate() {
            let (time, bpm) = (round_dec(time, 1), round_dec(bpm, 1));
            self.plateaus[i].bpm = bpm;
            if i > 0 {
                self.plateaus[i].start_s = time;
                self.plateaus[i - 1].end_s = time;
                self.changes[i - 1].at_s = time;
                self.changes[i - 1].to_bpm = bpm;
            }
            if let Some(c) = self.changes.get_mut(i) {
                c.from_bpm = bpm;
            }
        }
    }
}

/// Computes the tempo profile from tracked beat times (seconds), the onset envelope at `sr / hop` fps,
/// the global BPM and the track duration (seconds).
///
/// When `onset` is empty (for beat-only callers and unit tests), the local tempo curve is estimated from
/// the beat times directly.
pub fn analyze(beats: &[f64], onset: &[f32], sr: f64, hop: usize, global_bpm: f64, duration: f64) -> TempoProfile {
    let bpm_r = round_dec(global_bpm.max(0.0), 1);
    let dur_r = round_dec(duration.max(0.0), 1);
    if !(global_bpm.is_finite() && global_bpm > 0.0 && duration.is_finite() && duration > 0.0) {
        return TempoProfile {
            kind: "steady",
            max_drift_ms: 0.0,
            steady_share: 1.0,
            min_bpm: bpm_r,
            max_bpm: bpm_r,
            changes: Vec::new(),
            plateaus: Vec::new(),
            curve: Vec::new(),
        };
    }

    let (max_drift_ms, steady_share) = constant_grid_drift(beats, global_bpm, duration);

    if duration < MIN_DURATION_S || beats.len() < MIN_DRIFT_BEATS {
        return TempoProfile {
            kind: "steady",
            max_drift_ms: round_dec(max_drift_ms, 1),
            steady_share: round_dec(steady_share, 3),
            min_bpm: bpm_r,
            max_bpm: bpm_r,
            changes: Vec::new(),
            plateaus: vec![TempoPlateau { start_s: 0.0, end_s: dur_r, bpm: bpm_r }],
            curve: Vec::new(),
        };
    }

    let raw_curve = if !onset.is_empty() && sr > 0.0 && hop > 0 {
        let c = onset_tempo_curve(onset, sr, hop, global_bpm, duration);
        if c.len() >= MIN_PLATEAU_SAMPLES {
            c
        } else {
            beat_tempo_curve(beats, global_bpm, duration)
        }
    } else {
        beat_tempo_curve(beats, global_bpm, duration)
    };

    let curve: Vec<(f64, f64)> = raw_curve.iter().map(|&(t, b)| (round_dec(t, 1), round_dec(b, 1))).collect();
    let smooth = median_filter_3(&raw_curve);
    let (min_bpm, max_bpm) = if smooth.is_empty() {
        (bpm_r, bpm_r)
    } else {
        let lo = smooth.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
        let hi = smooth.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
        (round_dec(lo, 1), round_dec(hi, 1))
    };

    // 1. Check for sustained discrete plateaus (switch / set).
    let env = (!onset.is_empty() && sr > 0.0 && hop > 0).then_some(Envelope { onset, fps: sr / hop as f64 });
    if let Some((plateaus, changes)) = detect_plateaus(&smooth, beats, duration, env) {
        let kind = if changes.len() == 1 { "switch" } else { "set" };
        return TempoProfile {
            kind,
            max_drift_ms: round_dec(max_drift_ms, 1),
            steady_share: round_dec(steady_share, 3),
            min_bpm,
            max_bpm,
            changes,
            plateaus,
            curve,
        };
    }

    // 2. Check for a gradual monotonic ramp.
    if let Some(change) = detect_ramp(&smooth) {
        return TempoProfile {
            kind: "ramp",
            max_drift_ms: round_dec(max_drift_ms, 1),
            steady_share: round_dec(steady_share, 3),
            min_bpm,
            max_bpm,
            changes: vec![change],
            plateaus: Vec::new(),
            curve,
        };
    }

    // 3. Otherwise classify by constant-grid drift: live (> 60 ms) vs steady (<= 60 ms).
    if max_drift_ms > MAX_STEADY_DRIFT_MS {
        TempoProfile {
            kind: "live",
            max_drift_ms: round_dec(max_drift_ms, 1),
            steady_share: round_dec(steady_share, 3),
            min_bpm,
            max_bpm,
            changes: Vec::new(),
            plateaus: Vec::new(),
            curve,
        }
    } else {
        TempoProfile {
            kind: "steady",
            max_drift_ms: round_dec(max_drift_ms, 1),
            steady_share: round_dec(steady_share, 3),
            min_bpm,
            max_bpm,
            changes: Vec::new(),
            plateaus: vec![TempoPlateau { start_s: 0.0, end_s: dur_r, bpm: bpm_r }],
            curve,
        }
    }
}

/// Folds `x` into `[-period/2, +period/2]`.
fn wrap_phase(x: f64, period: f64) -> f64 {
    let mut r = x.rem_euclid(period);
    if r > 0.5 * period {
        r -= period;
    }
    r
}

/// Best constant-grid phase `t0` in `[0, period)` at `period` via circular mean of beat phases.
fn best_grid_phase(beats: &[f64], period: f64) -> f64 {
    if beats.is_empty() || !period.is_finite() || period <= 0.0 {
        return 0.0;
    }
    let tau = 2.0 * core::f64::consts::PI;
    let (mut c, mut s) = (0.0, 0.0);
    for &t in beats {
        let a = tau * t / period;
        c += libm::cos(a);
        s += libm::sin(a);
    }
    (libm::atan2(s, c) / tau * period).rem_euclid(period)
}

/// Circular median signed error and effective absolute drift (ms) for beats in one window against `(t0, period)`.
///
/// When the beats cluster tightly in phase (`R >= MIN_PHASE_CONCENTRATION`), the circular median cancels
/// beat-to-beat jitter cleanly. When the beats smear or wrap around the circle (`R < MIN_PHASE_CONCENTRATION`,
/// as happens when the local tempo differs from the global BPM), the median absolute phase error captures
/// the loss of sync.
fn window_drift_ms(beats: &[f64], t0: f64, period: f64) -> f64 {
    let tau = 2.0 * core::f64::consts::PI;
    let n = beats.len() as f64;
    let errs: Vec<f64> = beats.iter().map(|&t| wrap_phase(t - t0, period)).collect();
    let (mut c, mut s) = (0.0, 0.0);
    for &e in &errs {
        let a = tau * e / period;
        c += libm::cos(a);
        s += libm::sin(a);
    }
    let r = libm::hypot(c, s) / n;
    let center = libm::atan2(s, c) / tau * period;
    let rel: Vec<f64> = errs.iter().map(|&e| wrap_phase(e - center, period)).collect();
    let signed = wrap_phase(center + median(&rel), period);
    let signed_ms = signed.abs() * 1000.0;
    if r >= MIN_PHASE_CONCENTRATION {
        signed_ms
    } else {
        let abs_errs: Vec<f64> = errs.iter().map(|e| e.abs()).collect();
        signed_ms.max(median(&abs_errs) * 1000.0)
    }
}

/// Constant-grid drift across 16 s windows (4 s step) at `global_bpm`: `(max_drift_ms, steady_share)`.
fn constant_grid_drift(beats: &[f64], global_bpm: f64, duration: f64) -> (f64, f64) {
    if beats.len() < MIN_DRIFT_BEATS || !global_bpm.is_finite() || global_bpm <= 0.0 {
        return (0.0, 1.0);
    }
    let period = 60.0 / global_bpm;
    let t0 = best_grid_phase(beats, period);

    if duration < DRIFT_WIN_S {
        let d = window_drift_ms(beats, t0, period);
        return (d, if d <= STEADY_WINDOW_MS { 1.0 } else { 0.0 });
    }

    let mut drifts = Vec::new();
    let mut start = 0.0;
    while start + DRIFT_WIN_S <= duration + 1e-6 {
        let end = start + DRIFT_WIN_S;
        let lo = beats.partition_point(|&t| t < start);
        let hi = beats.partition_point(|&t| t <= end);
        if hi - lo >= MIN_DRIFT_BEATS {
            drifts.push(window_drift_ms(&beats[lo..hi], t0, period));
        }
        start += DRIFT_STEP_S;
    }

    if drifts.is_empty() {
        let d = window_drift_ms(beats, t0, period);
        return (d, if d <= STEADY_WINDOW_MS { 1.0 } else { 0.0 });
    }

    let max_drift = drifts.iter().copied().fold(0.0, f64::max);
    let steady = drifts.iter().filter(|&&d| d <= STEADY_WINDOW_MS).count();
    (max_drift, steady as f64 / drifts.len() as f64)
}

/// Local tempo curve every 3 s from 12 s Hann-windowed stretches of `onset`, clamped strictly to
/// `CLAMP_LO..=CLAMP_HI` times `global_bpm`. Only interior local maxima of the harmonic spectrum
/// `|X(f)| + 0.5 |X(2f)|` are accepted so spectral skirts of 4:3, 3:2 or octave peaks outside the clamp
/// cannot pull the estimate to the boundary.
fn onset_tempo_curve(onset: &[f32], sr: f64, hop: usize, global_bpm: f64, duration: f64) -> Vec<(f64, f64)> {
    let fps = sr / hop as f64;
    let win_len = libm::round(TEMPO_WIN_S * fps) as usize;
    if win_len < 16 || onset.len() < win_len {
        return Vec::new();
    }
    let global_std = std_f32(onset) as f64;
    if global_std <= 1e-6 {
        return Vec::new();
    }

    let lo_bpm = CLAMP_LO * global_bpm;
    let hi_bpm = CLAMP_HI * global_bpm;
    let df = fps / FFT_N as f64; // Hz per FFT bin
    let bpm_per_bin = df * 60.0;
    let k_lo = (libm::floor(lo_bpm / bpm_per_bin) as usize).max(2);
    let k_hi = (libm::ceil(hi_bpm / bpm_per_bin) as usize).min(FFT_N / 4 - 2);
    if k_lo + 2 >= k_hi {
        return Vec::new();
    }

    let hann: Vec<f64> =
        (0..win_len).map(|k| 0.5 - 0.5 * libm::cos(2.0 * core::f64::consts::PI * k as f64 / win_len as f64)).collect();

    let mut planner = FftPlannerScalar::<f64>::new();
    let fft = planner.plan_fft_forward(FFT_N);
    let mut buf = vec![Complex::new(0.0f64, 0.0); FFT_N];
    let mut scratch = vec![Complex::new(0.0f64, 0.0); fft.get_inplace_scratch_len()];
    let mut mag = vec![0.0f64; FFT_N / 2];
    let score_start = k_lo.saturating_sub(2);
    let score_end = (k_hi + 2).min(FFT_N / 4 - 1);
    let mut score = vec![0.0f64; score_end - score_start + 1];

    let mut out = Vec::new();
    let mut t_start = 0.0;
    while t_start + TEMPO_WIN_S <= duration + 1e-6 {
        let a = libm::round(t_start * fps) as usize;
        let b = (a + win_len).min(onset.len());
        if b - a < win_len / 2 {
            break;
        }
        let seg = &onset[a..b];
        if (std_f32(seg) as f64) < MIN_WINDOW_STD_RATIO * global_std {
            t_start += TEMPO_STEP_S;
            continue;
        }
        let mu = seg.iter().map(|&v| v as f64).sum::<f64>() / seg.len() as f64;
        for (i, c) in buf.iter_mut().enumerate() {
            *c = if i < seg.len() { Complex::new((seg[i] as f64 - mu) * hann[i], 0.0) } else { Complex::new(0.0, 0.0) };
        }
        fft.process_with_scratch(&mut buf, &mut scratch);
        for (k, m) in mag.iter_mut().enumerate() {
            *m = libm::hypot(buf[k].re, buf[k].im);
        }
        for (idx, k) in (score_start..=score_end).enumerate() {
            score[idx] = mag[k] + 0.5 * mag[2 * k];
        }

        // Pick the strongest interior local maximum strictly inside [lo_bpm, hi_bpm].
        let mut best: Option<(usize, f64)> = None;
        for idx in 1..score.len() - 1 {
            let k = score_start + idx;
            let b_k = k as f64 * bpm_per_bin;
            if b_k < lo_bpm || b_k > hi_bpm {
                continue;
            }
            if score[idx] > score[idx - 1] && score[idx] >= score[idx + 1] && best.is_none_or(|(_, v)| score[idx] > v) {
                best = Some((idx, score[idx]));
            }
        }
        if let Some((idx, c)) = best {
            let (l, r) = (score[idx - 1], score[idx + 1]);
            let denom = l - 2.0 * c + r;
            let delta = if denom < -1e-12 { (0.5 * (l - r) / denom).clamp(-0.5, 0.5) } else { 0.0 };
            let bpm = (((score_start + idx) as f64 + delta) * bpm_per_bin).clamp(lo_bpm, hi_bpm);
            out.push((t_start + 0.5 * TEMPO_WIN_S, bpm));
        }
        t_start += TEMPO_STEP_S;
    }
    out
}

/// Beat-only local tempo curve every 3 s from 12 s windows (used when no onset envelope is provided).
fn beat_tempo_curve(beats: &[f64], global_bpm: f64, duration: f64) -> Vec<(f64, f64)> {
    let lo_bpm = CLAMP_LO * global_bpm;
    let hi_bpm = CLAMP_HI * global_bpm;
    let lo_p = 60.0 / hi_bpm;
    let hi_p = 60.0 / lo_bpm;

    let mut out = Vec::new();
    let mut t_start = 0.0;
    while t_start + TEMPO_WIN_S <= duration + 1e-6 {
        let t_end = t_start + TEMPO_WIN_S;
        let lo = beats.partition_point(|&t| t < t_start);
        let hi = beats.partition_point(|&t| t <= t_end);
        let win = &beats[lo..hi];
        if win.len() >= 6 {
            let gaps: Vec<f64> = win.windows(2).map(|w| w[1] - w[0]).collect();
            let valid: Vec<f64> = gaps.iter().copied().filter(|&g| g >= lo_p && g <= hi_p).collect();
            if valid.len() >= 4 {
                let med = median(&valid);
                let mut counts = Vec::with_capacity(win.len());
                counts.push(0.0);
                let mut acc = 0.0;
                for &g in &gaps {
                    acc += round_half_even(g / med).max(1.0);
                    counts.push(acc);
                }
                let (slope, _) = polyfit1(&counts, win);
                let period = if slope.is_finite() && slope >= lo_p && slope <= hi_p { slope } else { med };
                out.push((t_start + 0.5 * TEMPO_WIN_S, (60.0 / period).clamp(lo_bpm, hi_bpm)));
            }
        }
        t_start += TEMPO_STEP_S;
    }
    out
}

/// 3-point median filter over BPM values (removes isolated single-window glitches while preserving step edges
/// and ramps exactly).
fn median_filter_3(pts: &[(f64, f64)]) -> Vec<(f64, f64)> {
    if pts.len() < 3 {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity(pts.len());
    out.push(pts[0]);
    for w in pts.windows(3) {
        let mut v = [w[0].1, w[1].1, w[2].1];
        v.sort_by(|a, b| a.total_cmp(b));
        out.push((w[1].0, v[1]));
    }
    out.push(*pts.last().unwrap());
    out
}

/// Whether the jump between two plateau BPMs meets the switch threshold (>= 2.5 BPM or >= 2.5%).
fn is_significant_jump(a: f64, b: f64) -> bool {
    let diff = (a - b).abs();
    let base = a.min(b).max(1.0);
    diff >= MIN_SWITCH_BPM || diff / base >= MIN_SWITCH_PCT
}

/// Interior slice of segment `[a..b)` (trims one boundary sample at each internal cut when long enough).
fn interior(a: usize, b: usize, total: usize) -> (usize, usize) {
    let left = if a > 0 && b - a >= 6 { a + 1 } else { a };
    let right = if b < total && b - a >= 6 { b - 1 } else { b };
    (left, right)
}

/// The interior of segment `[a..b)` without its oddest samples (one in ODD_SAMPLE_EVERY), furthest from the median first.
fn trimmed(y: &[f64], a: usize, b: usize) -> Vec<f64> {
    let (la, rb) = interior(a, b, y.len());
    let mut v = y[la..rb].to_vec();
    let mid = median(&v);
    v.sort_by(|p, q| (p - mid).abs().total_cmp(&(q - mid).abs()));
    v.truncate(v.len() - v.len() / ODD_SAMPLE_EVERY);
    v
}

/// The onset envelope and its frames per second.
#[derive(Clone, Copy)]
pub(crate) struct Envelope<'a> {
    pub onset: &'a [f32],
    pub fps: f64,
}

impl Envelope<'_> {
    /// (time, strength above the mean) of each frame between two times.
    fn hits(&self, from: f64, to: f64) -> Vec<(f64, f64)> {
        let a = (libm::ceil(from * self.fps).max(0.0) as usize).min(self.onset.len());
        let b = (libm::floor(to * self.fps).max(0.0) as usize).clamp(a, self.onset.len());
        let seg = &self.onset[a..b];
        let mean = seg.iter().map(|&v| v as f64).sum::<f64>() / seg.len().max(1) as f64;
        seg.iter()
            .enumerate()
            .map(|(i, &v)| ((a + i) as f64 / self.fps, (v as f64 - mean).max(0.0)))
            .filter(|h| h.1 > 0.0)
            .collect()
    }

    /// The even beat near `bpm` that fits the attacks between two times best: (beats per second, time of one beat).
    pub(crate) fn line(&self, from: f64, to: f64, bpm: f64) -> (f64, f64) {
        let hits = self.hits(from, to);
        let f0 = bpm / 60.0;
        // Steps of an eighth of a beat over the whole stretch.
        let steps = libm::ceil(LINE_SPAN * f0 * 8.0 * (to - from).max(1.0)) as i64;
        let mut best = (f0, 0.0, f64::NEG_INFINITY);
        for k in -steps..=steps {
            let f = f0 * (1.0 + LINE_SPAN * k as f64 / steps as f64);
            let (c, s) = beat_sum(&hits, f);
            let (c2, s2) = beat_sum(&hits, 2.0 * f);
            let fit = libm::hypot(c, s) + 0.5 * libm::hypot(c2, s2);
            if fit > best.2 {
                best = (f, libm::atan2(s, c) / (2.0 * core::f64::consts::PI * f), fit);
            }
        }
        (best.0, best.1)
    }

    /// `beat`, or half a beat after it when the stretch's beats fall there: loud off-beats pull `line` onto themselves.
    /// The kick decides (`low`, the low band's flux on the same frames) when it is clearly stronger on one of the two,
    /// and the beat tracker otherwise.
    pub(crate) fn on_the_beat(&self, from: f64, to: f64, f: f64, beat: f64, low: &[f32]) -> f64 {
        let a = (libm::floor(from.max(0.0) * self.fps) as usize).min(self.onset.len());
        let b = (libm::ceil(to.max(0.0) * self.fps) as usize).clamp(a, self.onset.len());
        let half = 0.5 / f;
        let kick = |shift: f64| {
            let k0 = libm::ceil((from - beat - shift) * f) as i64;
            let frames = (k0..).map(|k| (beat + shift + k as f64 / f) * self.fps).take_while(|&x| x < b as f64);
            let hits: Vec<f64> = frames
                .map(|x| libm::round(x).max(0.0) as usize)
                .map(|k| {
                    low[k.saturating_sub(1).min(low.len())..(k + 2).min(low.len())].iter().fold(0.0, |m, &v| v.max(m))
                })
                .map(|v| v as f64)
                .collect();
            hits.iter().sum::<f64>() / hits.len().max(1) as f64
        };
        let sr = self.fps * crate::spectral::HOP as f64;
        let (_, tracked) = crate::rhythm::beat_track(&self.onset[a..b], sr, crate::spectral::HOP, Some(60.0 * f));
        let far = |shift: f64| -> f64 {
            tracked.iter().map(|&k| wrap_phase((a + k) as f64 / self.fps - beat - shift, 1.0 / f).abs()).sum()
        };
        // Halves first: the nearer of a beat and its half to the tracker's, moved a quarter when that is nearer still.
        let quarter = 0.5 * half;
        let mut shift = 0.0;
        for s in [half, quarter, half + quarter] {
            if far(s) < far(shift) {
                shift = s;
            }
        }
        // The hats between the beats can pull `line` some way off them: the tracker's beats put it back.
        let off: Vec<f64> =
            tracked.iter().map(|&k| wrap_phase((a + k) as f64 / self.fps - beat - shift, 1.0 / f)).collect();
        let near: Vec<f64> = off.into_iter().filter(|x| x.abs() <= quarter).collect();
        if !near.is_empty() {
            shift += median(&near);
        }
        let other = if shift < half { shift + half } else { shift - half };
        if kick(other) > KICK_LEAD * kick(shift) {
            shift = other;
        }
        beat + shift
    }

    /// How much of the attacks' strength falls on `f` beats per second, their halves and their quarters.
    fn comb(&self, from: f64, to: f64, f: f64) -> f64 {
        let hits = self.hits(from, to);
        let on = |n: f64| {
            let (c, s) = beat_sum(&hits, n * f);
            libm::hypot(c, s)
        };
        (on(1.0) + on(2.0) + on(4.0)) / hits.iter().map(|h| h.1).sum::<f64>().max(1e-9)
    }

    /// How well one even beat fits the attacks from `from` to `to`, against even beats fitted to 12 s at a time: near 1
    /// for music made to a click, low when the beat wanders. 1 for a stretch too short to tell.
    fn steadiness(&self, from: f64, to: f64, bpm: f64) -> f64 {
        let fit = |a: f64, b: f64, f: f64| {
            let hits = self.hits(a, b);
            let (c, s) = beat_sum(&hits, f);
            libm::hypot(c, s) / hits.iter().map(|h| h.1).sum::<f64>().max(1e-9)
        };
        let mut local = Vec::new();
        let mut t = from;
        while t + TEMPO_WIN_S <= to {
            local.push(fit(t, t + TEMPO_WIN_S, self.line(t, t + TEMPO_WIN_S, bpm).0));
            t += 0.5 * TEMPO_WIN_S;
        }
        if local.is_empty() {
            return 1.0;
        }
        fit(from, to, self.line(from, to, bpm).0) / crate::np::mean(&local).max(1e-9)
    }

    /// The time of the first beat of the new tempo, to a frame or two: the split where the attacks before it fit the
    /// old tempo's beat best and the ones after it the new tempo's. `cut` is where the tempo curve changes, and
    /// `left`..`right` the two parts.
    fn switch_time(&self, cut: (f64, f64), left: f64, right: f64, left_bpm: f64, right_bpm: f64) -> f64 {
        let (fl, pl) = self.line((cut.0 - 30.0).max(left), (cut.0 - 5.0).max(left + 6.0), left_bpm);
        let (fr, pr) = self.line((cut.1 + 5.0).min(right - 6.0), (cut.1 + 30.0).min(right), right_bpm);
        let hits = self.hits((cut.0 - 8.0).max(left), (cut.1 + 8.0).min(right));
        // 1 on a beat, about 0 on a half beat, less in between.
        let fit = |t: f64, f: f64, beat: f64| {
            let x = 2.0 * core::f64::consts::PI * f * (t - beat);
            0.6 * libm::cos(x) + 0.4 * libm::cos(2.0 * x)
        };
        let mut score: f64 = 0.0;
        let (mut best, mut at) = (0.0, 0);
        for (i, &(t, w)) in hits.iter().enumerate() {
            score += w * (fit(t, fl, pl) - fit(t, fr, pr));
            if score > best {
                (best, at) = (score, i + 1);
            }
        }
        let split = hits.get(at).map_or(cut.1, |h| h.0);
        pr + libm::ceil((split - pr) * fr - 0.25) / fr
    }
}

/// The attacks' sum of phases against `f` beats per second.
fn beat_sum(hits: &[(f64, f64)], f: f64) -> (f64, f64) {
    let w = 2.0 * core::f64::consts::PI * f;
    hits.iter().fold((0.0, 0.0), |(c, s), &(t, a)| (c + a * libm::cos(w * t), s + a * libm::sin(w * t)))
}

/// Optimal piecewise-constant segmentation of `pts` into sustained steady plateaus (switch / set).
/// Returns `(plateaus, changes)` when >= 2 verified steady plateaus exist, or `None` otherwise.
///
/// `env` is the onset envelope, None when only the beats are known.
fn detect_plateaus(
    pts: &[(f64, f64)],
    beats: &[f64],
    duration: f64,
    env: Option<Envelope>,
) -> Option<(Vec<TempoPlateau>, Vec<TempoChange>)> {
    let m = pts.len();
    if m < 2 * MIN_PLATEAU_SAMPLES {
        return None;
    }
    let mut y: Vec<f64> = pts.iter().map(|p| p.1).collect();

    // Prefix sums for O(1) segment SSE.
    let mut sum = vec![0.0; m + 1];
    let mut sum2 = vec![0.0; m + 1];
    for (i, &v) in y.iter().enumerate() {
        sum[i + 1] = sum[i] + v;
        sum2[i + 1] = sum2[i] + v * v;
    }
    let sse = |a: usize, b: usize| -> f64 {
        let n = (b - a) as f64;
        let s = sum[b] - sum[a];
        let s2 = sum2[b] - sum2[a];
        (s2 - s * s / n).max(0.0)
    };

    // Exact DP: dp[k][j] = min SSE splitting y[..j] into k segments of length >= MIN_PLATEAU_SAMPLES.
    let max_k = (m / MIN_PLATEAU_SAMPLES).min(MAX_PLATEAUS);
    let mut dp = vec![vec![f64::INFINITY; m + 1]; max_k + 1];
    let mut back = vec![vec![0usize; m + 1]; max_k + 1];
    dp[0][0] = 0.0;
    for k in 1..=max_k {
        for j in (k * MIN_PLATEAU_SAMPLES)..=m {
            let i_lo = (k - 1) * MIN_PLATEAU_SAMPLES;
            let i_hi = j - MIN_PLATEAU_SAMPLES;
            for i in i_lo..=i_hi {
                if !dp[k - 1][i].is_finite() {
                    continue;
                }
                let c = dp[k - 1][i] + sse(i, j);
                if c < dp[k][j] {
                    dp[k][j] = c;
                    back[k][j] = i;
                }
            }
        }
    }

    // Choose k minimising SSE + (k - 1) * SWITCH_PENALTY.
    let mut best_k = 1usize;
    let mut best_obj = dp[1][m];
    for (k, row) in dp.iter().enumerate().take(max_k + 1).skip(2) {
        let obj = row[m] + (k - 1) as f64 * SWITCH_PENALTY;
        if obj < best_obj {
            best_obj = obj;
            best_k = k;
        }
    }
    if best_k < 2 {
        return None;
    }

    // Reconstruct segment boundaries [a, b).
    let mut segs = Vec::with_capacity(best_k);
    let mut j = m;
    for k in (1..=best_k).rev() {
        let i = back[k][j];
        segs.push((i, j));
        j = i;
    }
    segs.reverse();

    // Merge adjacent segments whose plateau BPMs do not differ significantly.
    loop {
        let bpms: Vec<f64> = segs
            .iter()
            .map(|&(a, b)| {
                let (la, rb) = interior(a, b, m);
                median(&y[la..rb])
            })
            .collect();
        let smallest = bpms
            .windows(2)
            .enumerate()
            .filter(|(_, w)| !is_significant_jump(w[0], w[1]))
            .min_by(|(_, a), (_, b)| (a[0] - a[1]).abs().total_cmp(&(b[0] - b[1]).abs()));
        if let Some((idx, _)) = smallest {
            segs[idx].1 = segs[idx + 1].1;
            segs.remove(idx + 1);
            if segs.len() < 2 {
                return None;
            }
        } else {
            break;
        }
    }

    // Between two steady parts the 12 s windows can hear both tempos, or no beat at all: up to
    // MAX_TRANSITION_SAMPLES unsteady samples there are the change itself, not a plateau of their own.
    // `cuts`: for each change, the times of the last sample before it and the first one after it.
    let mut cuts: Vec<(f64, f64)> = segs.windows(2).map(|w| (pts[w[0].1 - 1].0, pts[w[1].0].0)).collect();
    let mut k = 1;
    while k + 1 < segs.len() {
        let len = |s: (usize, usize)| s.1 - s.0;
        let (a, b) = segs[k];
        if len(segs[k]) <= MAX_TRANSITION_SAMPLES
            && std(&trimmed(&y, a, b)) > MAX_PLATEAU_STD_BPM
            && len(segs[k - 1]) >= MIN_TRANSITION_SIDE
            && len(segs[k + 1]) >= MIN_TRANSITION_SIDE
        {
            cuts[k - 1].1 = cuts[k].1;
            cuts.remove(k);
            segs.remove(k);
        } else {
            k += 1;
        }
    }
    if segs.len() < 2 {
        return None;
    }

    // A rhythm that leans on dotted notes can read at 5/4, 6/5 or 3/2 of its tempo for a while. Where one of two
    // neighbours' tempos fits the music of both, nothing changed: both are that tempo.
    if let Some(env) = env {
        let mut k = 0;
        while k + 1 < segs.len() {
            let bpm = |s: (usize, usize)| median(&trimmed(&y, s.0, s.1));
            let left = (if k == 0 { 0.0 } else { cuts[k - 1].1 }, cuts[k].0);
            let right = (cuts[k].1, cuts.get(k + 1).map_or(duration, |c| c.0));
            let (l, r) = (bpm(segs[k]), bpm(segs[k + 1]));
            let (fl, fr) = (env.line(left.0, left.1, l).0, env.line(right.0, right.1, r).0);
            let on_right = env.comb(right.0, right.1, fl) / env.comb(right.0, right.1, fr).max(1e-9);
            let on_left = env.comb(left.0, left.1, fr) / env.comb(left.0, left.1, fl).max(1e-9);
            if on_right.max(on_left) < SHARED_TEMPO {
                k += 1;
                continue;
            }
            let (keep, drop, at) = if on_right >= on_left { (l, r, segs[k + 1]) } else { (r, l, segs[k]) };
            for v in &mut y[at.0..at.1] {
                *v *= keep / drop;
            }
            for v in &mut y[segs[k].1..segs[k + 1].0] {
                *v = keep;
            }
            segs[k].1 = segs[k + 1].1;
            segs.remove(k + 1);
            cuts.remove(k);
            k = k.saturating_sub(1);
        }
        if segs.len() < 2 {
            return None;
        }
    }

    let bpms: Vec<f64> = segs.iter().map(|&(a, b)| median(&trimmed(&y, a, b))).collect();
    if bpms.windows(2).any(|w| !is_significant_jump(w[0], w[1])) {
        return None;
    }

    // Validate V1: each plateau's interior is flat (not a chopped ramp or oscillating wave).
    for (idx, &(a, b)) in segs.iter().enumerate() {
        let slice = &trimmed(&y, a, b)[..];
        let sd = std(slice);
        let max_sd = MAX_PLATEAU_STD_BPM.max(0.01 * bpms[idx]);
        if sd > max_sd {
            return None;
        }
        let lo = slice.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = slice.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let span = hi - lo;
        let adj_jump = [
            idx.checked_sub(1).map(|p| (bpms[idx] - bpms[p]).abs()),
            (idx + 1 < bpms.len()).then(|| (bpms[idx + 1] - bpms[idx]).abs()),
        ]
        .into_iter()
        .flatten()
        .fold(f64::INFINITY, f64::min);
        if span > 0.6 * adj_jump {
            return None;
        }
    }

    // Validate V3: transitions between adjacent plateaus are sharp steps (not gradual ramps or smooth waves),
    // and most of the track sits cleanly on its plateaus rather than sloping between them.
    let mut min_jump = f64::INFINITY;
    for idx in 0..segs.len() - 1 {
        let cut = segs[idx].1;
        let (b1, b2) = (bpms[idx], bpms[idx + 1]);
        let jump = (b2 - b1).abs();
        min_jump = min_jump.min(jump);
        let lo = b1.min(b2) + 0.2 * jump;
        let hi = b1.max(b2) - 0.2 * jump;
        let mut left = cut;
        while left > segs[idx].0 && y[left - 1] > lo && y[left - 1] < hi {
            left -= 1;
        }
        let mut right = cut;
        while right < segs[idx + 1].1 && y[right] > lo && y[right] < hi {
            right += 1;
        }
        let trans_s = if right > left { pts[right - 1].0 - pts[left].0 + TEMPO_STEP_S } else { 0.0 };
        if trans_s > MAX_SWITCH_TRANSITION_S {
            return None;
        }
        // Check that the curve actually steps sharply near the cut (not a smooth sine wave or ramp). Across a
        // transition that was left out there is no step to look at.
        if cuts[idx].1 - cuts[idx].0 > 1.5 * TEMPO_STEP_S {
            continue;
        }
        let dir = if b2 > b1 { 1.0 } else { -1.0 };
        let mut max_step1 = 0.0f64;
        let mut max_step2 = 0.0f64;
        let c_lo = cut.saturating_sub(2).max(1);
        let c_hi = (cut + 2).min(m - 1);
        for k in c_lo..=c_hi {
            max_step1 = max_step1.max((y[k] - y[k - 1]) * dir);
            if k + 1 < m {
                max_step2 = max_step2.max((y[k + 1] - y[k - 1]) * dir);
            }
        }
        if max_step1 < MIN_SWITCH_STEP1_SHARE * jump && max_step2 < MIN_SWITCH_STEP2_SHARE * jump {
            return None;
        }
    }
    let inlier_tol = (0.20 * min_jump).max(1.0);
    let mut inliers = 0usize;
    for (idx, &(a, b)) in segs.iter().enumerate() {
        for &v in &y[a..b] {
            if (v - bpms[idx]).abs() <= inlier_tol {
                inliers += 1;
            }
        }
    }
    let on_plateaus: usize = segs.iter().map(|&(a, b)| b - a).sum();
    if (inliers as f64 / on_plateaus as f64) < MIN_PLATEAU_INLIER_SHARE {
        return None;
    }

    // Refine each switch timestamp around the curve cut, then verify V2 (beat steadiness). The tracker follows one
    // tempo for the whole track, so the onset envelope decides when there is one.
    let mut cut_times = Vec::with_capacity(segs.len() - 1);
    for idx in 0..segs.len() - 1 {
        let approx_t = 0.5 * (cuts[idx].0 + cuts[idx].1);
        let left_start = if idx == 0 { 0.0 } else { cut_times[idx - 1] };
        let right_end = if idx + 2 < segs.len() { 0.5 * (cuts[idx + 1].0 + cuts[idx + 1].1) } else { duration };
        let refined = match env {
            Some(env) => env.switch_time(cuts[idx], left_start, right_end, bpms[idx], bpms[idx + 1]),
            None => refine_switch_time(beats, approx_t, left_start, right_end, bpms[idx], bpms[idx + 1]),
        };
        cut_times.push(refined);
    }

    // Validate V2: each plateau's beats fit a single constant grid at that plateau's BPM (whenever the beat
    // tracker actually tracked that plateau's tempo).
    let mut starts = vec![0.0];
    starts.extend_from_slice(&cut_times);
    let mut ends = cut_times.clone();
    ends.push(duration);
    for (idx, &bpm) in bpms.iter().enumerate() {
        let t_a = starts[idx] + 2.0;
        let t_b = ends[idx] - 2.0;
        if t_b <= t_a {
            continue;
        }
        if let Some(env) = env {
            if env.steadiness(t_a, t_b, bpm) < MIN_PLATEAU_STEADINESS {
                return None;
            }
            continue;
        }
        let lo = beats.partition_point(|&t| t < t_a);
        let hi = beats.partition_point(|&t| t <= t_b);
        let p_beats = &beats[lo..hi];
        if p_beats.len() < MIN_DRIFT_BEATS {
            continue;
        }
        let period = 60.0 / bpm;
        let gaps: Vec<f64> = p_beats.windows(2).map(|w| w[1] - w[0]).collect();
        let med_gap = median(&gaps);
        // Only check beat phase steadiness if the tracker actually followed this plateau's tempo (within 5%).
        if (med_gap - period).abs() <= 0.05 * period {
            let t0 = best_grid_phase(p_beats, period);
            let abs_errs: Vec<f64> = p_beats.iter().map(|&t| wrap_phase(t - t0, period).abs() * 1000.0).collect();
            if median(&abs_errs) > MAX_PLATEAU_BEAT_ERR_MS || percentile(&abs_errs, 90.0) > MAX_PLATEAU_BEAT_P90_MS {
                return None;
            }
        }
    }

    let plateaus: Vec<TempoPlateau> = (0..bpms.len())
        .map(|i| TempoPlateau {
            start_s: round_dec(starts[i], 1),
            end_s: round_dec(ends[i], 1),
            bpm: round_dec(bpms[i], 1),
        })
        .collect();
    let changes: Vec<TempoChange> = (0..cut_times.len())
        .map(|i| TempoChange {
            at_s: round_dec(cut_times[i], 1),
            from_bpm: round_dec(bpms[i], 1),
            to_bpm: round_dec(bpms[i + 1], 1),
            kind: "switch",
        })
        .collect();

    Some((plateaus, changes))
}

/// Refines a switch timestamp near `approx_t` to the beat where the right plateau's constant grid beats
/// the left plateau's constant grid.
fn refine_switch_time(
    beats: &[f64],
    approx_t: f64,
    left_start: f64,
    right_end: f64,
    left_bpm: f64,
    right_bpm: f64,
) -> f64 {
    let p_l = 60.0 / left_bpm;
    let p_r = 60.0 / right_bpm;
    let l_lo = beats.partition_point(|&t| t < left_start + 1.0);
    let l_hi = beats.partition_point(|&t| t <= (approx_t - 6.0).max(left_start + 1.0));
    let r_lo = beats.partition_point(|&t| t < (approx_t + 6.0).min(right_end - 1.0));
    let r_hi = beats.partition_point(|&t| t <= right_end - 1.0);
    if l_hi.saturating_sub(l_lo) < 6 || r_hi.saturating_sub(r_lo) < 6 {
        return approx_t;
    }
    let t0_l = best_grid_phase(&beats[l_lo..l_hi], p_l);
    let t0_r = best_grid_phase(&beats[r_lo..r_hi], p_r);

    let w_lo = beats.partition_point(|&t| t < (approx_t - 8.0).max(left_start));
    let w_hi = beats.partition_point(|&t| t <= (approx_t + 8.0).min(right_end));
    let win = &beats[w_lo..w_hi];
    if win.len() < 4 {
        return approx_t;
    }

    let err_l: Vec<f64> = win.iter().map(|&t| wrap_phase(t - t0_l, p_l).abs().min(0.25 * p_l)).collect();
    let err_r: Vec<f64> = win.iter().map(|&t| wrap_phase(t - t0_r, p_r).abs().min(0.25 * p_r)).collect();

    // Prefix sum of left errors + suffix sum of right errors -> split minimizing total phase error.
    let n = win.len();
    let mut pref_l = vec![0.0; n + 1];
    for (i, &e) in err_l.iter().enumerate() {
        pref_l[i + 1] = pref_l[i] + e;
    }
    let mut suff_r = vec![0.0; n + 1];
    for i in (0..n).rev() {
        suff_r[i] = suff_r[i + 1] + err_r[i];
    }

    let mut best_i = 0usize;
    let mut best_cost = f64::INFINITY;
    for i in 1..n {
        let cost = pref_l[i] + suff_r[i];
        if cost < best_cost {
            best_cost = cost;
            best_i = i;
        }
    }
    win[best_i]
}

/// Detects a gradual monotonic tempo ramp (>= 20 s, >= 3 BPM total shift, high linearity, no major
/// global reversal, not a sharp step).
fn detect_ramp(pts: &[(f64, f64)]) -> Option<TempoChange> {
    let m = pts.len();
    if m < 7 {
        return None;
    }
    let y: Vec<f64> = pts.iter().map(|p| p.1).collect();
    let t: Vec<f64> = pts.iter().map(|p| p.0).collect();

    // Global non-reversal guard: rejects periodic live wandering (e.g. sinusoidal +-3%) whose
    // half-cycles look locally linear.
    let head = median(&y[..3.min(m)]);
    let tail = median(&y[m.saturating_sub(3)..]);
    let net = tail - head;
    let lo = y.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = y.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let range = hi - lo;
    if net.abs() < MIN_RAMP_BPM || range <= 0.0 || net.abs() < 0.65 * range {
        return None;
    }

    // Check max counter-trend excursion across the whole track.
    let dir = if net > 0.0 { 1.0 } else { -1.0 };
    let mut extreme = y[0];
    let mut max_reversal = 0.0f64;
    for &v in &y[1..] {
        if dir > 0.0 {
            extreme = extreme.max(v);
            max_reversal = max_reversal.max(extreme - v);
        } else {
            extreme = extreme.min(v);
            max_reversal = max_reversal.max(v - extreme);
        }
    }
    if max_reversal > (0.30 * net.abs()).max(1.5) {
        return None;
    }

    // Prefix sums for O(1) linear regression, R^2, RMSE and 2-step directional consistency on any [a..b).
    let (mut st, mut sy, mut stt, mut sty, mut syy) =
        (vec![0.0; m + 1], vec![0.0; m + 1], vec![0.0; m + 1], vec![0.0; m + 1], vec![0.0; m + 1]);
    for i in 0..m {
        st[i + 1] = st[i] + t[i];
        sy[i + 1] = sy[i] + y[i];
        stt[i + 1] = stt[i] + t[i] * t[i];
        sty[i + 1] = sty[i] + t[i] * y[i];
        syy[i + 1] = syy[i] + y[i] * y[i];
    }
    let mut pref_agree = vec![0usize; m];
    let mut pref_active = vec![0usize; m];
    for i in 0..m.saturating_sub(2) {
        let d = y[i + 2] - y[i];
        let act = usize::from(d.abs() >= 0.05);
        let agr = usize::from(act == 1 && d * dir > 0.0);
        pref_active[i + 1] = pref_active[i] + act;
        pref_agree[i + 1] = pref_agree[i] + agr;
    }

    // Find the longest contiguous interval (>= MIN_RAMP_S) that fits a monotonic linear ramp.
    let mut best: Option<(usize, usize, f64, f64)> = None;
    for a in 0..m {
        let mut max_step = 0.0f64;
        for b in (a + 2)..=m {
            max_step = max_step.max((y[b - 1] - y[b - 2]).abs());
            if b - a < 7 {
                continue;
            }
            if best.is_some_and(|(ba, bb, _, _)| (b - a) <= (bb - ba)) {
                continue;
            }
            let span_s = t[b - 1] - t[a];
            if span_s < MIN_RAMP_S {
                continue;
            }
            let n = (b - a) as f64;
            let dt = st[b] - st[a];
            let dy = sy[b] - sy[a];
            let dtt = stt[b] - stt[a];
            let dty = sty[b] - sty[a];
            let dyy = syy[b] - syy[a];
            let sxx = dtt - dt * dt / n;
            let sxy = dty - dt * dy / n;
            let ss_tot = (dyy - dy * dy / n).max(0.0);
            if sxx <= 1e-9 || ss_tot <= 1e-9 {
                continue;
            }
            let slope = sxy / sxx;
            let icpt = (dy - slope * dt) / n;
            let shift = slope * span_s;
            if shift * dir <= 0.0 || shift.abs() < MIN_RAMP_BPM {
                continue;
            }
            let ss_res = (ss_tot - sxy * sxy / sxx).max(0.0);
            let r2 = 1.0 - ss_res / ss_tot;
            let rmse = libm::sqrt(ss_res / n);
            if r2 < MIN_RAMP_R2 || rmse > MAX_RAMP_RMSE_BPM {
                continue;
            }
            // Reject sharp steps disguised as linear fits.
            if max_step > MAX_RAMP_SINGLE_STEP_SHARE * shift.abs() {
                continue;
            }
            let active = pref_active[b - 2] - pref_active[a];
            let agree = pref_agree[b - 2] - pref_agree[a];
            if active == 0 || (agree as f64 / active as f64) < MIN_RAMP_MONOTONIC {
                continue;
            }
            let start_bpm = icpt + slope * t[a];
            let end_bpm = icpt + slope * t[b - 1];
            best = Some((a, b, start_bpm, end_bpm));
        }
    }

    let (a, _b, start_bpm, end_bpm) = best?;
    let at_s = (t[a] - 0.5 * TEMPO_WIN_S).max(0.0);
    Some(TempoChange {
        at_s: round_dec(at_s, 1),
        from_bpm: round_dec(start_bpm, 1),
        to_bpm: round_dec(end_bpm, 1),
        kind: "ramp",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = crate::SR as f64;
    const HOP: usize = crate::spectral::HOP;

    /// Builds a synthetic onset envelope (at SR / HOP fps) with sharp impulses at `times` (seconds).
    fn onset_from_times(times: &[f64], duration: f64, gain: f32) -> Vec<f32> {
        let fps = SR / HOP as f64;
        let n = libm::ceil(duration * fps) as usize;
        let mut env = vec![0.01f32; n];
        for &t in times {
            let f = libm::round(t * fps) as i64;
            for d in -1i64..=1 {
                let idx = f + d;
                if idx >= 0 && (idx as usize) < n {
                    let w = if d == 0 { 1.0 } else { 0.35 };
                    env[idx as usize] += gain * w;
                }
            }
        }
        env
    }

    /// Generates beats at piecewise constant BPMs: `[(bpm, duration_s), ...]`.
    fn piecewise_beats(parts: &[(f64, f64)], offset: f64) -> (Vec<f64>, f64) {
        let mut beats = Vec::new();
        let mut t = offset;
        let mut end = 0.0;
        for &(bpm, len) in parts {
            end += len;
            let p = 60.0 / bpm;
            while t < end {
                beats.push(t);
                t += p;
            }
        }
        (beats, end)
    }

    #[test]
    fn steady_track_is_steady_with_low_drift() {
        let (beats, dur) = piecewise_beats(&[(124.0, 120.0)], 0.25);
        let onset = onset_from_times(&beats, dur, 1.0);
        let p = analyze(&beats, &onset, SR, HOP, 124.0, dur);
        assert_eq!(p.kind, "steady", "{p:?}");
        assert!(p.max_drift_ms < 15.0, "{p:?}");
        assert!((p.steady_share - 1.0).abs() < 1e-6, "{p:?}");
        assert!(p.changes.is_empty(), "{p:?}");
        assert_eq!(p.plateaus.len(), 1);
    }

    #[test]
    fn tempo_switch_detects_transition_and_two_plateaus() {
        let (beats, dur) = piecewise_beats(&[(120.0, 134.0), (126.0, 76.0)], 0.2);
        let onset = onset_from_times(&beats, dur, 1.0);
        let p = analyze(&beats, &onset, SR, HOP, 120.0, dur);
        assert_eq!(p.kind, "switch", "{p:?}");
        assert!(p.max_drift_ms > 60.0, "{p:?}");
        assert_eq!(p.changes.len(), 1, "{p:?}");
        let c = &p.changes[0];
        assert_eq!(c.kind, "switch");
        assert!((c.at_s - 134.0).abs() < 2.0, "{c:?}");
        assert!((c.from_bpm - 120.0).abs() < 0.8, "{c:?}");
        assert!((c.to_bpm - 126.0).abs() < 0.8, "{c:?}");
        assert_eq!(p.plateaus.len(), 2);
    }

    #[test]
    fn gradual_ramp_is_classified_as_ramp() {
        let dur = 90.0;
        let mut beats = Vec::new();
        let mut t = 0.2;
        while t < dur {
            beats.push(t);
            let bpm = 118.0 + 10.0 * (t / dur);
            t += 60.0 / bpm;
        }
        let onset = onset_from_times(&beats, dur, 1.0);
        let p = analyze(&beats, &onset, SR, HOP, 123.0, dur);
        assert_eq!(p.kind, "ramp", "{p:?}");
        assert!(p.max_drift_ms > 60.0, "{p:?}");
        assert_eq!(p.changes.len(), 1, "{p:?}");
        assert_eq!(p.changes[0].kind, "ramp");
        assert!(p.changes[0].to_bpm > p.changes[0].from_bpm + 5.0, "{p:?}");
    }

    #[test]
    fn live_sinusoidal_wander_is_classified_as_live() {
        let dur = 120.0;
        let mut beats = Vec::new();
        let mut t = 0.2;
        while t < dur {
            beats.push(t);
            let bpm = 120.0 * (1.0 + 0.03 * libm::sin(2.0 * core::f64::consts::PI * t / 40.0));
            t += 60.0 / bpm;
        }
        let onset = onset_from_times(&beats, dur, 1.0);
        let p = analyze(&beats, &onset, SR, HOP, 120.0, dur);
        assert_eq!(p.kind, "live", "{p:?}");
        assert!(p.max_drift_ms > 60.0, "{p:?}");
        assert!(p.changes.is_empty(), "{p:?}");
    }

    #[test]
    fn multi_switch_medley_is_classified_as_set() {
        let (beats, dur) = piecewise_beats(&[(120.0, 45.0), (128.0, 45.0), (115.0, 45.0)], 0.2);
        let onset = onset_from_times(&beats, dur, 1.0);
        let p = analyze(&beats, &onset, SR, HOP, 120.0, dur);
        assert_eq!(p.kind, "set", "{p:?}");
        assert!(p.max_drift_ms > 60.0, "{p:?}");
        assert_eq!(p.changes.len(), 2, "{p:?}");
        assert!((p.changes[0].at_s - 45.0).abs() < 2.0, "{:?}", p.changes);
        assert!((p.changes[1].at_s - 90.0).abs() < 2.0, "{:?}", p.changes);
        assert!((p.changes[0].from_bpm - 120.0).abs() < 0.8);
        assert!((p.changes[0].to_bpm - 128.0).abs() < 0.8);
        assert!((p.changes[1].to_bpm - 115.0).abs() < 0.8);
        assert_eq!(p.plateaus.len(), 3);
    }

    #[test]
    fn dotted_eighth_and_triplet_syncopation_stays_steady() {
        // Steady 120 BPM kicks plus strong 4:3 (160 BPM dotted-eighth) and 3:2 (180 BPM triplet) pulses.
        let (beats, dur) = piecewise_beats(&[(120.0, 90.0)], 0.2);
        let mut onset = onset_from_times(&beats, dur, 1.0);
        // Add dotted-eighth pulses in the middle third and triplets in the final third.
        let mut extra = Vec::new();
        let mut t = 30.2;
        while t < 60.0 {
            extra.push(t);
            t += 60.0 / 160.0;
        }
        let mut t = 60.2;
        while t < 90.0 {
            extra.push(t);
            t += 60.0 / 180.0;
        }
        let sync = onset_from_times(&extra, dur, 0.9);
        for (a, b) in onset.iter_mut().zip(&sync) {
            *a += *b;
        }
        let p = analyze(&beats, &onset, SR, HOP, 120.0, dur);
        assert_eq!(p.kind, "steady", "{p:?}");
        assert!(p.max_drift_ms < 15.0, "{p:?}");
        assert!(p.changes.is_empty(), "{p:?}");
    }

    #[test]
    fn short_tracks_and_empty_inputs_are_steady_without_panic() {
        let (beats, dur) = piecewise_beats(&[(124.0, 12.0)], 0.1);
        let onset = onset_from_times(&beats, dur, 1.0);
        let p = analyze(&beats, &onset, SR, HOP, 124.0, dur);
        assert_eq!(p.kind, "steady");
        assert!(p.changes.is_empty());

        let empty = analyze(&[], &[], SR, HOP, 0.0, 0.0);
        assert_eq!(empty.kind, "steady");
        assert_eq!(empty.max_drift_ms, 0.0);
    }

    #[test]
    fn decelerating_ramp_slow_live_wander_and_beat_only_fallback() {
        // Decelerating ramp 128 -> 118 BPM over 90 s (beat-only fallback too).
        let dur = 90.0;
        let mut beats = Vec::new();
        let mut t = 0.2;
        while t < dur {
            beats.push(t);
            let bpm = 128.0 - 10.0 * (t / dur);
            t += 60.0 / bpm;
        }
        let p = analyze(&beats, &[], SR, HOP, 123.0, dur);
        assert_eq!(p.kind, "ramp", "{p:?}");
        assert!(p.changes[0].to_bpm < p.changes[0].from_bpm - 5.0, "{p:?}");

        // Slow live sinusoidal wander (80 s period, +-3%).
        let dur_live = 160.0;
        let mut live = Vec::new();
        let mut t = 0.2;
        while t < dur_live {
            live.push(t);
            let bpm = 120.0 * (1.0 + 0.03 * libm::sin(2.0 * core::f64::consts::PI * t / 80.0));
            t += 60.0 / bpm;
        }
        let onset = onset_from_times(&live, dur_live, 1.0);
        let pl = analyze(&live, &onset, SR, HOP, 120.0, dur_live);
        assert_eq!(pl.kind, "live", "{pl:?}");
        assert!(pl.max_drift_ms > 60.0);

        // Beat-only switch fallback & JSON schema check.
        let (sw_beats, sw_dur) = piecewise_beats(&[(120.0, 60.0), (126.0, 60.0)], 0.2);
        let psw = analyze(&sw_beats, &[], SR, HOP, 120.0, sw_dur);
        assert_eq!(psw.kind, "switch", "{psw:?}");
        let json = psw.to_json().to_string();
        for key in [
            "\"kind\": \"switch\"",
            "\"max_drift_ms\"",
            "\"steady_share\"",
            "\"min_bpm\"",
            "\"max_bpm\"",
            "\"changes\"",
            "\"plateaus\"",
            "\"curve\"",
        ] {
            assert!(json.contains(key), "{key} missing from {json}");
        }
    }

    #[test]
    fn a_part_keeps_its_own_beat_when_the_kick_marks_it() {
        // Loud off-beats and soft beats: the low band has only the beats.
        let beats: Vec<f64> = (0..80).map(|k| 0.3 + 0.5 * k as f64).collect();
        let offs: Vec<f64> = beats.iter().map(|t| t + 0.25).collect();
        let low = onset_from_times(&beats, 41.0, 1.0);
        let onset: Vec<f32> = onset_from_times(&offs, 41.0, 3.0).iter().zip(&low).map(|(a, b)| a + b).collect();
        let env = Envelope { onset: &onset, fps: SR / HOP as f64 };
        let (f, beat) = env.line(0.0, 41.0, 120.0);
        assert!((60.0 * f - 120.0).abs() < 0.1, "{}", 60.0 * f);
        let beat = env.on_the_beat(0.0, 41.0, f, beat, &low);
        assert!(wrap_phase(beat - 0.3, 0.5).abs() < 0.03, "{beat}");
    }

    #[test]
    fn a_few_unsteady_windows_between_two_tempos_are_the_change() {
        let curve = |middle: &[f64]| -> Vec<(f64, f64)> {
            let bpms = [126.0; 9].iter().chain(middle).chain(&[100.0; 9]);
            bpms.enumerate().map(|(i, &b)| (6.0 + TEMPO_STEP_S * i as f64, b)).collect()
        };
        let pts = curve(&[131.0, 118.0, 152.0]);
        let end = pts[pts.len() - 1].0 + 6.0;
        let (plateaus, changes) = detect_plateaus(&pts, &[], end, None).expect("one change");
        assert_eq!((plateaus.len(), changes.len()), (2, 1));
        assert_eq!((plateaus[0].bpm, plateaus[1].bpm), (126.0, 100.0));
        // A longer stretch without a steady tempo is music of its own.
        let pts = curve(&[131.0, 118.0, 152.0, 109.0, 140.0, 122.0, 98.0, 147.0]);
        assert!(detect_plateaus(&pts, &[], pts[pts.len() - 1].0 + 6.0, None).is_none());
    }

    #[test]
    fn the_profile_follows_the_grid() {
        let (beats, end) = piecewise_beats(&[(120.0, 60.0), (132.0, 60.0)], 0.0);
        let mut p = analyze(&beats, &onset_from_times(&beats, end, 1.0), SR, HOP, 120.0, end);
        assert_eq!(p.kind, "switch");
        p.follow_grid(&[(0.0, 120.0), (60.04, 131.98)]);
        assert_eq!((p.changes[0].at_s, p.changes[0].to_bpm), (60.0, 132.0));
        assert_eq!((p.plateaus[0].end_s, p.plateaus[1].start_s), (60.0, 60.0));
    }

    #[test]
    fn a_stretch_of_dotted_notes_is_not_a_tempo_change() {
        // 128 BPM throughout; the curve reads its middle at 5/4 of that.
        let step = 60.0 / 128.0 / 4.0;
        let end = 120.0;
        let times: Vec<f64> = (0..).map(|k| k as f64 * step).take_while(|&t| t < end).collect();
        let mut onset = onset_from_times(&times, end, 0.6);
        let accents: Vec<f64> = (0..).map(|k| k as f64 * 4.0 * step).take_while(|&t| t < end).collect();
        for (o, a) in onset.iter_mut().zip(onset_from_times(&accents, end, 1.0)) {
            *o += a;
        }
        let env = Envelope { onset: &onset, fps: SR / HOP as f64 };
        let n = ((end - 12.0) / TEMPO_STEP_S) as usize;
        let read = |k: usize| if (n / 3..2 * n / 3).contains(&k) { 160.0 } else { 128.0 };
        let pts: Vec<(f64, f64)> = (0..n).map(|k| (6.0 + TEMPO_STEP_S * k as f64, read(k))).collect();
        assert!(detect_plateaus(&pts, &[], end, Some(env)).is_none());
    }
}
