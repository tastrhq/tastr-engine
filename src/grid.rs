//! A DJ beat grid: the tempo and the time of the first beat to a fraction of a millisecond, plus an anchor
//! wherever the tempo really changes (a live drummer, an edit).
//!
//! The beat tracker's beats come from an onset envelope on 23 ms frames whose long windows pull each beat a few
//! milliseconds to tens of milliseconds early. Here every tracked beat is moved to the attack it belongs to,
//! found with an energy-ratio onset function at sample resolution, and a straight line `t = t0 + k * period` is
//! fitted through the moved beats. Tracks whose tempo drifts get more than one line (anchors).
//!
//! The onset function at sample `t` is ln(energy in [t, t + W) / energy in [t - W, t)), on the whole band and on
//! a zero-phase low-passed copy (kicks). For an attack starting at `t*` both windows are symmetric about `t*`,
//! so the peak lands on the attack itself rather than a window's length before or after it.

use crate::json::Json;
use crate::np::round_dec;

/// Energy windows either side of a sample, in seconds.
const WINDOW_S: f64 = 0.010;
/// The onset function is evaluated every HOP_SAMPLES samples (0.36 ms at 22,050 Hz), then interpolated.
const HOP_SAMPLES: usize = 8;
/// Low band for the kick, Hz (one-pole low-pass run forwards and backwards, so it adds no delay).
const LOW_HZ: f64 = 150.0;
/// A tracked beat looks for its attack within this many seconds either side (and at most a fifth of a beat).
const SEARCH_S: f64 = 0.035;
/// Attacks weaker than this (natural-log energy ratio, summed over both bands) don't count.
const MIN_STRENGTH: f64 = 0.4;
/// Beats further than this from the fitted line are dropped and the line refitted (seconds), in rounds that
/// tighten to OUTLIER_S, so a line first pulled off by a drifting tempo doesn't throw most beats away.
const OUTLIER_ROUNDS_S: [f64; 4] = [0.06, 0.03, 0.018, 0.012];
const OUTLIER_S: f64 = 0.012;
/// Anchors: the split of the attacks into lines that minimises squared error plus ANCHOR_COST * jitter^2 *
/// ln(attacks) per line (a BIC-like penalty, so a hand-played steady tempo keeps one line and a drifting one
/// gets as many as it needs). Jitter is the spread of the attacks around lines through their neighbours
/// (NEIGHBOURS each side), at least MIN_JITTER_S; attacks further than OUTLIER_S from that local line are left
/// out. No line covers fewer than MIN_SEGMENT attacks.
const ANCHOR_COST: f64 = 6.0;
const NEIGHBOURS: usize = 8;
const MIN_JITTER_S: f64 = 0.001;
const MIN_SEGMENT: usize = 16;
const MAX_ANCHORS: usize = 16;
/// Beats this close (seconds) to an even spacing came from the core stage's even grid (it rounds to 1 ms).
const EVEN_S: f64 = 0.0015;
/// Over even beats, one line replaces the anchors when they never stray further than this from it (seconds).
const STEADY_MAX_S: f64 = 0.04;
/// The first beat of a new tempo is looked for this far either side of where the tempo profile puts the change
/// (seconds), and looked for again from the place found when that is more than CHANGE_FAR_S away.
const CHANGE_SEARCH_S: f64 = 12.0;
const CHANGE_FAR_S: f64 = 8.0;
/// The steady music that shows how each tempo's beat fits its attacks: up to this many seconds, from this far outside
/// the change.
const CHANGE_LEARN_S: f64 = 30.0;
const CHANGE_EDGE_S: f64 = 12.0;
/// Near the change each beat is moved by up to this much (seconds) and its tempo by up to this share, to fit there: over
/// a minute, a line fitted to the whole part can be a few hundredths of a second out by its end.
const REFIT_S: f64 = 0.04;
const REFIT_SHARE: f64 = 0.0012;
const REFIT_SIGMA_S: f64 = 0.008;
/// How far off a beat an attack can be and still count for it (seconds, one standard deviation), how much better a
/// later beat has to do to be the change (log-likelihood), and how far apart attacks are.
const CHANGE_SIGMA_S: f64 = 0.010;
const CHANGE_LEAD: f64 = 0.25;
const ATTACK_GAP_S: f64 = 0.05;
/// Too few attacks to trust a grid.
const MIN_POINTS: usize = 8;

/// How the grid treats the tempo.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum GridMode {
    /// One tempo and one beat phase for a track whose tempo holds steady, an anchor wherever it really changes.
    #[default]
    Auto,
    /// One tempo and one beat phase for the whole track, whatever the tracker found: for music made to a click
    /// (most electronic music, even recorded live), like a DJ program's "normal" analysis.
    Constant,
}

/// Where the grid starts a (new) tempo.
#[derive(Clone, Debug, PartialEq)]
pub struct Anchor {
    /// Time of the anchor beat, seconds.
    pub time: f64,
    /// Beats per minute from here to the next anchor, three decimals.
    pub bpm: f64,
}

/// The fitted grid. Times are seconds from the start of the audio.
#[derive(Clone, Debug, PartialEq)]
pub struct Grid {
    /// The first anchor's tempo, three decimals.
    pub bpm: f64,
    /// The earliest grid beat at or after 0 s (the first anchor's grid carried back to the start).
    pub first_beat: f64,
    /// The grid beat at the first downbeat, carried back to the earliest whole bar at or after 0 s; None without
    /// downbeats.
    pub first_downbeat: Option<f64>,
    /// One anchor for a steady track, more where the tempo changes. The first is at `first_beat`.
    pub anchors: Vec<Anchor>,
    /// Root-mean-square distance of the attacks used from the grid, in milliseconds: small (1-3) for programmed
    /// music, larger for live playing.
    pub fit_ms: f64,
    /// How many beats found an attack and fed the fit.
    pub beats_used: usize,
}

/// The version of the grid as a card stores it (`Grid::stored_json`). It goes up when a field changes its meaning.
pub const STORED_VERSION: i64 = 1;

impl Grid {
    fn anchors_json(&self) -> Json {
        Json::Arr(self.anchors.iter().map(|a| Json::obj().with("time", a.time).with("bpm", a.bpm)).collect())
    }

    /// The grid as `tastr-engine dj` prints it.
    pub fn json(&self) -> Json {
        Json::obj()
            .with("bpm", self.bpm)
            .with("first_beat", self.first_beat)
            .with("first_downbeat", self.first_downbeat)
            .with("anchors", self.anchors_json())
            .with("fit_ms", self.fit_ms)
            .with("beats_used", self.beats_used)
    }

    /// The grid as the card stores it in extras["core.grid"], with a version and the meter it was fitted with, so
    /// it can be read on its own.
    pub fn stored_json(&self, beats_per_bar: i64) -> Json {
        Json::obj()
            .with("version", STORED_VERSION)
            .with("first_beat", self.first_beat)
            .with("first_downbeat", self.first_downbeat)
            .with("beats_per_bar", beats_per_bar)
            .with("anchors", self.anchors_json())
            .with("fit_ms", self.fit_ms)
            .with("beats_used", self.beats_used)
    }

    /// One even grid at `bpm` whose bar 1 is the first sample, for a loop. `fit_ms` and `beats_used` stay those of the
    /// line fitted through the attacks.
    pub fn pinned_to_start(&self, bpm: f64) -> Grid {
        let bpm = round_dec(bpm, 3);
        Grid {
            bpm,
            first_beat: 0.0,
            first_downbeat: Some(0.0),
            anchors: vec![Anchor { time: 0.0, bpm }],
            ..self.clone()
        }
    }
}

/// A grid from mono audio `y` at `sr` Hz and the tracker's beats and downbeats (seconds). None when there are
/// too few clear attacks. `GridMode::Constant` always fits one line.
pub fn fit(y: &[f32], sr: f64, beats: &[f64], downbeats: &[f64], beats_per_bar: i64, mode: GridMode) -> Option<Grid> {
    if beats.len() < MIN_POINTS || y.is_empty() || sr <= 0.0 {
        return None;
    }
    let period = crate::np::median(&beats.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>());
    if !(period.is_finite() && period > 0.0) {
        return None;
    }
    let onset = OnsetFunction::new(y, sr);
    let search = SEARCH_S.min(0.2 * period);
    // (beat count, attack time, strength)
    let counts = beat_counts(beats);
    let mut points: Vec<(f64, f64, f64)> = Vec::new();
    for (&b, &k) in beats.iter().zip(&counts) {
        if let Some((t, s)) = onset.peak(b - search, b + search) {
            if s >= MIN_STRENGTH {
                points.push((k, t, s));
            }
        }
    }
    if points.len() < MIN_POINTS {
        return None;
    }
    let mut segments = Vec::new();
    if mode == GridMode::Constant {
        segments.push(fit_line(&points, period));
    } else {
        segment(&points, period, &mut segments);
    }
    segments.sort_by(|a, b| a.k0.total_cmp(&b.k0));
    // The core stage found a steady tempo and laid its beats on an even grid: one line, one tempo, unless the
    // anchors drift away from it (a live band the core stage still called steady).
    if segments.len() > 1 && is_even(beats) {
        let line = fit_line(&points, period);
        let apart = points
            .iter()
            .map(|p| {
                let s = segments.iter().rev().find(|s| s.k0 <= p.0).unwrap_or(&segments[0]);
                (s.at(p.0) - line.at(p.0)).abs()
            })
            .fold(0.0, f64::max);
        if apart <= STEADY_MAX_S {
            segments = vec![line];
        }
    }
    let first = &segments[0];
    // Carry the first segment's line back to the earliest beat at or after 0 s.
    let t_first = first.at(first.k0);
    let first_beat = t_first - libm::floor(t_first / first.period + 1e-9) * first.period;
    let mut anchors = vec![Anchor { time: round_dec(first_beat, 4), bpm: round_dec(60.0 / first.period, 3) }];
    for s in &segments[1..] {
        anchors.push(Anchor { time: round_dec(s.at(s.k0), 4), bpm: round_dec(60.0 / s.period, 3) });
    }
    let first_downbeat = downbeats.first().map(|&d| {
        let seg = segments.iter().rev().find(|s| s.at(s.k0) <= d + 0.5 * s.period).unwrap_or(first);
        let on_grid = seg.at(libm::round((d - seg.intercept) / seg.period));
        let bar = beats_per_bar.max(1) as f64 * first.period;
        // Carry back along the first segment when the downbeat lies in it.
        if std::ptr::eq(seg, first) {
            on_grid - libm::floor(on_grid / bar + 1e-9) * bar
        } else {
            on_grid
        }
    });
    let (sse, w): (f64, f64) =
        segments.iter().map(|s| (s.sse, s.weight)).fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1));
    Some(Grid {
        bpm: anchors[0].bpm,
        first_beat: anchors[0].time,
        first_downbeat: first_downbeat.map(|t| round_dec(t, 4)),
        anchors,
        fit_ms: round_dec(1000.0 * libm::sqrt(sse / w.max(1e-12)), 2),
        beats_used: segments.iter().map(|s| s.used).sum(),
    })
}

/// As `fit`, but uses detected tempo plateaus from `profile` to emit one fitted anchor per sustained plateau
/// on `"switch"` and `"set"` tracks in `GridMode::Auto`. Steady, live, ramp and `GridMode::Constant` tracks
/// use `fit` unchanged.
#[allow(clippy::too_many_arguments)]
pub fn fit_with_profile(
    y: &[f32],
    sr: f64,
    beats: &[f64],
    downbeats: &[f64],
    beats_per_bar: i64,
    mode: GridMode,
    profile: Option<&crate::tempo_profile::TempoProfile>,
    onset_env: Option<&[f32]>,
    low_flux: &[f32],
) -> Option<Grid> {
    let Some(prof) = profile else {
        return fit(y, sr, beats, downbeats, beats_per_bar, mode);
    };
    if mode != GridMode::Auto || !matches!(prof.kind, "switch" | "set") || prof.plateaus.len() < 2 {
        return fit(y, sr, beats, downbeats, beats_per_bar, mode);
    }
    if y.is_empty() || sr <= 0.0 {
        return None;
    }
    if let Some(g) = fit_plateaus(y, sr, beats, downbeats, beats_per_bar, &prof.plateaus, onset_env, low_flux) {
        return Some(g);
    }
    fit(y, sr, beats, downbeats, beats_per_bar, mode)
}

/// Fits one sample-accurate anchor per sustained tempo plateau. Returns `None` if any plateau lacks enough
/// clear attacks (letting the caller fall back to `fit`).
#[allow(clippy::too_many_arguments)]
fn fit_plateaus(
    y: &[f32],
    sr: f64,
    beats: &[f64],
    downbeats: &[f64],
    beats_per_bar: i64,
    plateaus: &[crate::tempo_profile::TempoPlateau],
    onset_env: Option<&[f32]>,
    low_flux: &[f32],
) -> Option<Grid> {
    let onset_fn = OnsetFunction::new(y, sr);
    let env = onset_env
        .filter(|o| !o.is_empty())
        .map(|onset| crate::tempo_profile::Envelope { onset, fps: sr / crate::spectral::HOP as f64 });
    // One part's own even beat, fitted to its attacks.
    let part = |start_s: f64, end_s: f64, bpm: f64| -> Option<Segment> {
        if !(bpm > 0.0 && end_s > start_s) {
            return None;
        }
        let period = 60.0 / bpm;
        let search = SEARCH_S.min(0.2 * period);
        // The tracker's beats follow one tempo for the whole track, so this part's come from its own even beat.
        let p_beats: Vec<f64> = match env {
            Some(env) => {
                let (f, beat) = env.line(start_s, end_s, bpm);
                let beat = env.on_the_beat(start_s, end_s, f, beat, low_flux);
                let (a, b) = (libm::ceil((start_s - beat) * f), libm::floor((end_s - beat) * f));
                (a as i64..=b as i64).map(|k| beat + k as f64 / f).collect()
            }
            None => {
                let lo = beats.partition_point(|&t| t < start_s);
                beats[lo..].iter().copied().take_while(|&t| t <= end_s).collect()
            }
        };
        if p_beats.len() < MIN_POINTS {
            return None;
        }
        let counts = beat_counts(&p_beats);
        let mut points: Vec<(f64, f64, f64)> = Vec::new();
        for (&b, &k) in p_beats.iter().zip(&counts) {
            if let Some((t, s)) = onset_fn.peak(b - search, b + search) {
                if s >= MIN_STRENGTH {
                    points.push((k, t, s));
                }
            }
        }
        if points.len() < MIN_POINTS {
            return None;
        }
        let seg = fit_line(&points, period);
        if seg.used < MIN_POINTS || !seg.period.is_finite() || seg.period <= 0.0 {
            return None;
        }
        let fitted_bpm = 60.0 / seg.period;
        if (fitted_bpm - bpm).abs() > 0.04 * bpm {
            return None;
        }
        Some(seg)
    };
    let attacks = if plateaus.len() > 1 { onset_fn.attacks() } else { Vec::new() };
    let mut starts: Vec<f64> = plateaus.iter().map(|p| p.start_s).collect();
    let mut segments: Vec<Segment> = Vec::new();
    let mut moved = vec![f64::INFINITY; plateaus.len()];
    // The first round's parts can hold some of their neighbour's music, which pulls their beat; the second fits them
    // again without it.
    for _ in 0..2 {
        segments.clear();
        for (i, p) in plateaus.iter().enumerate() {
            segments.push(part(starts[i], starts.get(i + 1).copied().unwrap_or(p.end_s), p.bpm)?);
        }
        if plateaus.len() < 2 {
            break;
        }
        for i in 1..plateaus.len() {
            let right = &segments[i];
            let start = if moved[i] > CHANGE_FAR_S {
                let span = (starts[i - 1], starts.get(i + 1).copied().unwrap_or(plateaus[i].end_s));
                change_time(&attacks, &segments[i - 1], right, starts[i], span)
            } else {
                starts[i]
            };
            moved[i] = (start - starts[i]).abs();
            starts[i] = right.at(libm::round((start - right.intercept) / right.period));
        }
    }

    let first = &segments[0];
    let t_first = first.at(first.k0);
    let first_beat = t_first - libm::floor(t_first / first.period + 1e-9) * first.period;
    let mut anchors = vec![Anchor { time: round_dec(first_beat, 4), bpm: round_dec(60.0 / first.period, 3) }];
    for (s, &start) in segments.iter().zip(&starts).skip(1) {
        let t = round_dec(start, 4);
        if t <= anchors.last().unwrap().time {
            return None;
        }
        anchors.push(Anchor { time: t, bpm: round_dec(60.0 / s.period, 3) });
    }
    let first_downbeat = downbeats.first().map(|&d| {
        let seg = segments.iter().rev().find(|s| s.at(s.k0) <= d + 0.5 * s.period).unwrap_or(first);
        let on_grid = seg.at(libm::round((d - seg.intercept) / seg.period));
        let bar = beats_per_bar.max(1) as f64 * first.period;
        if std::ptr::eq(seg, first) {
            on_grid - libm::floor(on_grid / bar + 1e-9) * bar
        } else {
            on_grid
        }
    });
    let (sse, w): (f64, f64) =
        segments.iter().map(|s| (s.sse, s.weight)).fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1));
    Some(Grid {
        bpm: anchors[0].bpm,
        first_beat: anchors[0].time,
        first_downbeat: first_downbeat.map(|t| round_dec(t, 4)),
        anchors,
        fit_ms: round_dec(1000.0 * libm::sqrt(sse / w.max(1e-12)), 2),
        beats_used: segments.iter().map(|s| s.used).sum(),
    })
}

/// How well an attack at `t` fits a beat: 1 on it, half that on a half beat, 0 elsewhere.
fn beat_fit(t: f64, (beat, period): (f64, f64), sigma: f64) -> f64 {
    let halves = (t - beat) / (0.5 * period);
    let k = libm::round(halves);
    let off = (halves - k) * 0.5 * period / sigma;
    (if k.rem_euclid(2.0) == 0.0 { 1.0 } else { 0.5 }) * libm::exp(-0.5 * off * off)
}

/// (time of one beat, period) near `line` that fits these attacks best.
fn refit(attacks: &[(f64, f64)], (beat, period): (f64, f64)) -> (f64, f64) {
    if attacks.len() < MIN_POINTS {
        return (beat, period);
    }
    let middle = 0.5 * (attacks[0].0 + attacks[attacks.len() - 1].0);
    let beat = beat + libm::round((middle - beat) / period) * period;
    let mut best = (f64::NEG_INFINITY, (beat, period));
    for i in -12..=12 {
        let p = period * (1.0 + REFIT_SHARE * i as f64 / 12.0);
        for j in -16..=16 {
            let b = beat + REFIT_S * j as f64 / 16.0;
            let fit: f64 = attacks.iter().map(|&(t, w)| w * beat_fit(t, (b, p), REFIT_SIGMA_S)).sum();
            if fit > best.0 {
                best = (fit, (b, p));
            }
        }
    }
    best.1
}

/// The strongest attack at a time, less the further it is from it, 0 when nothing hits there.
fn hit(attacks: &[(f64, f64)], t: f64) -> f64 {
    let i = attacks.partition_point(|a| a.0 < t - 4.0 * CHANGE_SIGMA_S);
    let near = attacks[i..].iter().take_while(|a| a.0 <= t + 4.0 * CHANGE_SIGMA_S);
    near.map(|&(at, w)| {
        let off = (at - t) / CHANGE_SIGMA_S;
        w * libm::exp(-0.5 * off * off)
    })
    .fold(0.0, f64::max)
}

/// What each beat and half beat of `own` says for its music still (or already) playing: (time, log-likelihood). How hard
/// they are hit in `played`, where it plays, and in `not`, where the other tempo's does, shows what a hit or a silent
/// beat there means. A beat that falls on one of `other`'s too says little.
fn beats_say(
    attacks: &[(f64, f64)],
    own: (f64, f64),
    other: (f64, f64),
    played: (f64, f64),
    not: (f64, f64),
) -> Vec<(f64, f64)> {
    let (from, to) = (played.0.min(not.0), played.1.max(not.1));
    let mut said = Vec::new();
    for half in [0.0, 0.5] {
        let first = own.0 + half * own.1;
        let (a, b) = (libm::ceil((from - first) / own.1) as i64, libm::floor((to - first) / own.1) as i64);
        let hits: Vec<(f64, f64)> = (a..=b).map(|k| first + k as f64 * own.1).map(|t| (t, hit(attacks, t))).collect();
        let stats = |span: (f64, f64)| {
            let v: Vec<f64> = hits.iter().filter(|h| h.0 >= span.0 && h.0 < span.1).map(|h| h.1).collect();
            let mean = v.iter().sum::<f64>() / v.len().max(1) as f64;
            (mean, v.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / v.len().max(1) as f64)
        };
        let ((m1, v1), (m0, v0)) = (stats(played), stats(not));
        let scale = (m1 - m0).max(0.0) / (0.5 * (v1 + v0) + 1e-9);
        said.extend(hits.iter().map(|&(t, v)| {
            let beats = (t - other.0) / other.1;
            let off = (beats - libm::round(beats)) * other.1 / (2.0 * CHANGE_SIGMA_S);
            (t, scale * (v - 0.5 * (m1 + m0)) * (1.0 - libm::exp(-0.5 * off * off)))
        }));
    }
    said
}

/// The first beat of the new tempo within CHANGE_SEARCH_S of `about`: the split where the beats before it look most
/// like the old tempo's steady music and those after it like the new one's. How hard a beat is hit differs a lot (a
/// four-on-the-floor kick against a drumless break), so each part shows what is usual for it. `attacks` are the whole
/// track's, and the two parts run `from`..`to`.
fn change_time(attacks: &[(f64, f64)], left: &Segment, right: &Segment, about: f64, (from, to): (f64, f64)) -> f64 {
    let far = CHANGE_EDGE_S + CHANGE_LEARN_S;
    let before = ((about - far).max(from), (about - 0.5 * CHANGE_EDGE_S).max(from));
    let after = ((about + 0.5 * CHANGE_EDGE_S).min(to), (about + far).min(to));
    let between =
        |s: (f64, f64)| &attacks[attacks.partition_point(|a| a.0 < s.0)..attacks.partition_point(|a| a.0 < s.1)];
    let old = refit(between(before), (left.intercept, left.period));
    let new = refit(between(after), (right.intercept, right.period));
    let mut said = beats_say(attacks, old, new, before, after);
    said.extend(beats_say(attacks, new, old, after, before).iter().map(|s| (s.0, -s.1)));
    let (lo, hi) = ((about - CHANGE_SEARCH_S).max(from), (about + CHANGE_SEARCH_S).min(to));
    said.retain(|s| s.0 >= lo && s.0 <= hi);
    said.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut score = 0.0;
    let mut splits: Vec<(f64, f64)> = Vec::new();
    let mut i = 0;
    let mut k = libm::ceil((lo - new.0) / new.1);
    while new.0 + k * new.1 <= hi {
        let beat = new.0 + k * new.1;
        while i < said.len() && said[i].0 < beat - 3.0 * CHANGE_SIGMA_S {
            score += said[i].1;
            i += 1;
        }
        splits.push((beat, score));
        k += 1.0;
    }
    let best = splits.iter().fold(f64::NEG_INFINITY, |m, s| m.max(s.1));
    splits.iter().find(|s| s.1 >= best - CHANGE_LEAD).map_or(about, |s| s.0)
}

/// Whether the beats are an even grid (the core stage's beats for a steady track, rounded to milliseconds); the
/// first may be clamped to 0 s, so it doesn't count.
fn is_even(beats: &[f64]) -> bool {
    let gaps: Vec<f64> = beats.windows(2).skip(1).map(|w| w[1] - w[0]).collect();
    if gaps.len() < MIN_POINTS {
        return false;
    }
    let med = crate::np::median(&gaps);
    gaps.iter().all(|g| (g - med).abs() <= EVEN_S)
}

/// Each beat's count from the first, stepping beat to beat by the local beat length (the median gap of the
/// gaps around it), so a skipped beat counts as two and a tempo change doesn't throw the count off.
fn beat_counts(beats: &[f64]) -> Vec<f64> {
    let gaps: Vec<f64> = beats.windows(2).map(|w| w[1] - w[0]).collect();
    let mut k = vec![0.0; beats.len()];
    for (i, g) in gaps.iter().enumerate() {
        let lo = i.saturating_sub(8);
        let hi = (i + 9).min(gaps.len());
        let local = crate::np::median(&gaps[lo..hi]);
        k[i + 1] = k[i] + libm::round(g / local).max(1.0);
    }
    k
}

/// A line through some of the attacks: t = intercept + period * k.
#[derive(Clone, Debug)]
struct Segment {
    intercept: f64,
    period: f64,
    /// First beat count of the segment.
    k0: f64,
    /// Weighted sum of squared residuals and the weights, over the points kept.
    sse: f64,
    weight: f64,
    used: usize,
    /// sse plus OUTLIER_S squared for every dropped point (weighted), to compare splits fairly.
    cost: f64,
}

impl Segment {
    fn at(&self, k: f64) -> f64 {
        self.intercept + self.period * k
    }
}

/// Weighted least-squares line through (k, t) with weights s, dropping points further than OUTLIER_S from it
/// and refitting (OUTLIER_ROUNDS_S). `period` is the fallback slope for fewer than two points.
fn fit_line(points: &[(f64, f64, f64)], period: f64) -> Segment {
    let mut keep = vec![true; points.len()];
    let mut seg = Segment {
        intercept: 0.0,
        period,
        k0: points.first().map_or(0.0, |p| p.0),
        sse: 0.0,
        weight: 0.0,
        used: 0,
        cost: 0.0,
    };
    for limit in OUTLIER_ROUNDS_S {
        let (mut sw, mut sk, mut st, mut skk, mut skt) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (p, _) in points.iter().zip(&keep).filter(|(_, &k)| k) {
            let (k, t, w) = *p;
            sw += w;
            sk += w * k;
            st += w * t;
            skk += w * k * k;
            skt += w * k * t;
        }
        let det = sw * skk - sk * sk;
        if sw <= 0.0 {
            break;
        }
        if det.abs() > 1e-12 * sw * skk.max(1.0) {
            seg.period = (sw * skt - sk * st) / det;
            seg.intercept = (st - seg.period * sk) / sw;
        } else {
            seg.intercept = (st - seg.period * sk) / sw;
        }
        for (p, k) in points.iter().zip(keep.iter_mut()) {
            *k = (p.1 - seg.at(p.0)).abs() <= limit;
        }
    }
    let (mut sse, mut w, mut used, mut dropped) = (0.0, 0.0, 0, 0.0);
    for (p, &k) in points.iter().zip(&keep) {
        if !k {
            dropped += p.2 * OUTLIER_S * OUTLIER_S;
            continue;
        }
        if used == 0 {
            seg.k0 = p.0;
        }
        let r = p.1 - seg.at(p.0);
        sse += p.2 * r * r;
        w += p.2;
        used += 1;
    }
    seg.cost = sse + dropped;
    seg.sse = sse;
    seg.weight = w;
    seg.used = used;
    seg
}

/// Plain least-squares line through (k, t) from prefix sums: (sse, n) for points a..b.
struct Sums {
    n: Vec<f64>,
    k: Vec<f64>,
    t: Vec<f64>,
    kk: Vec<f64>,
    kt: Vec<f64>,
    tt: Vec<f64>,
}

impl Sums {
    fn new(points: &[(f64, f64, f64)]) -> Sums {
        let mut s = Sums { n: vec![0.0], k: vec![0.0], t: vec![0.0], kk: vec![0.0], kt: vec![0.0], tt: vec![0.0] };
        for &(k, t, _) in points {
            s.n.push(s.n.last().unwrap() + 1.0);
            s.k.push(s.k.last().unwrap() + k);
            s.t.push(s.t.last().unwrap() + t);
            s.kk.push(s.kk.last().unwrap() + k * k);
            s.kt.push(s.kt.last().unwrap() + k * t);
            s.tt.push(s.tt.last().unwrap() + t * t);
        }
        s
    }

    fn sse(&self, a: usize, b: usize) -> f64 {
        let d = |v: &Vec<f64>| v[b] - v[a];
        let (n, k, t, kk, kt, tt) = (d(&self.n), d(&self.k), d(&self.t), d(&self.kk), d(&self.kt), d(&self.tt));
        let skk = kk - k * k / n;
        let skt = kt - k * t / n;
        let stt = tt - t * t / n;
        (if skk > 0.0 { stt - skt * skt / skk } else { stt }).max(0.0)
    }
}

/// Each attack's distance from a least-squares line through its NEIGHBOURS on either side (not itself).
fn local_residuals(points: &[(f64, f64, f64)]) -> Vec<f64> {
    (0..points.len())
        .map(|i| {
            let lo = i.saturating_sub(NEIGHBOURS);
            let hi = (i + NEIGHBOURS + 1).min(points.len());
            let (k, t): (Vec<f64>, Vec<f64>) =
                points[lo..hi].iter().enumerate().filter(|(j, _)| lo + j != i).map(|(_, p)| (p.0, p.1)).unzip();
            if k.len() < 2 {
                return 0.0;
            }
            let (slope, icpt) = crate::np::polyfit1(&k, &t);
            points[i].1 - (icpt + slope * points[i].0)
        })
        .collect()
}

/// Split `points` into lines (see ANCHOR_COST) by dynamic programming over where each line starts.
fn segment(points: &[(f64, f64, f64)], period: f64, out: &mut Vec<Segment>) {
    let local = local_residuals(points);
    let clean: Vec<(f64, f64, f64)> =
        points.iter().zip(&local).filter(|(_, r)| r.abs() <= OUTLIER_S).map(|(p, _)| *p).collect();
    let n = clean.len();
    if n < 2 * MIN_SEGMENT {
        out.push(fit_line(points, period));
        return;
    }
    let mut abs: Vec<f64> = local.iter().filter(|r| r.abs() <= OUTLIER_S).map(|r| r.abs()).collect();
    abs.sort_by(|a, b| a.total_cmp(b));
    let jitter = (1.4826 * abs[abs.len() / 2]).max(MIN_JITTER_S);
    let sums = Sums::new(&clean);
    let mut penalty = ANCHOR_COST * jitter * jitter * libm::log(n as f64);
    let starts = loop {
        // best[j]: the cheapest cover of clean[..j]; from[j]: where its last line starts.
        let mut best = vec![f64::INFINITY; n + 1];
        let mut from = vec![0usize; n + 1];
        best[0] = 0.0;
        for j in MIN_SEGMENT..=n {
            for i in 0..=j - MIN_SEGMENT {
                if !best[i].is_finite() {
                    continue;
                }
                let c = best[i] + sums.sse(i, j) + penalty;
                if c < best[j] {
                    best[j] = c;
                    from[j] = i;
                }
            }
        }
        let mut starts = Vec::new();
        let mut j = n;
        while j > 0 {
            starts.push(from[j]);
            j = from[j];
        }
        starts.reverse();
        if starts.len() <= MAX_ANCHORS {
            break starts;
        }
        penalty *= 2.0;
    };
    // Lines through the clean attacks; then each boundary moves to the first attack (outliers included) that
    // the next line explains better than the previous one, and every line refits robustly on its stretch.
    let ends: Vec<usize> = starts.iter().skip(1).copied().chain([n]).collect();
    let rough: Vec<Segment> = starts.iter().zip(&ends).map(|(&a, &b)| fit_line(&clean[a..b], period)).collect();
    let mut cuts = vec![f64::NEG_INFINITY];
    for s in 1..rough.len() {
        let (prev, next) = (&rough[s - 1], &rough[s]);
        let (gap_lo, gap_hi) = (clean[starts[s] - 1].0, clean[starts[s]].0);
        let cut = points
            .iter()
            .filter(|p| p.0 > gap_lo && p.0 <= gap_hi)
            .find(|p| (p.1 - next.at(p.0)).abs() < (p.1 - prev.at(p.0)).abs())
            .map_or(gap_hi, |p| p.0);
        cuts.push(cut);
    }
    cuts.push(f64::INFINITY);
    for w in cuts.windows(2) {
        let part: Vec<(f64, f64, f64)> = points.iter().filter(|p| p.0 >= w[0] && p.0 < w[1]).copied().collect();
        out.push(fit_line(&part, period));
    }
}

/// The energy-ratio onset function on the whole band and the low band, every HOP_SAMPLES samples.
struct OnsetFunction {
    values: Vec<f64>,
    sr: f64,
    /// W in samples.
    window: usize,
}

impl OnsetFunction {
    fn new(y: &[f32], sr: f64) -> OnsetFunction {
        let w = libm::round(WINDOW_S * sr).max(4.0) as usize;
        let low = zero_phase_low_pass(y, sr, LOW_HZ);
        let full = cumulative_energy(y.iter().map(|&v| v as f64));
        let lowc = cumulative_energy(low.iter().copied());
        let floor = |c: &[f64]| 1e-3 * c[c.len() - 1] / y.len() as f64 * w as f64 + 1e-12;
        let (ff, fl) = (floor(&full), floor(&lowc));
        let ratio = |c: &[f64], t: usize, eps: f64| {
            let after = c[t + w] - c[t];
            let before = c[t] - c[t - w];
            libm::log((after + eps) / (before + eps)).max(0.0)
        };
        let n = y.len();
        let values = (0..n.div_ceil(HOP_SAMPLES))
            .map(|i| {
                let t = i * HOP_SAMPLES;
                if t < w || t + w > n {
                    0.0
                } else {
                    ratio(&full, t, ff) + ratio(&lowc, t, fl)
                }
            })
            .collect();
        OnsetFunction { values, sr, window: w }
    }

    /// The track's clear attacks in time order: (time, strength), each the strongest within ATTACK_GAP_S.
    fn attacks(&self) -> Vec<(f64, f64)> {
        let h = HOP_SAMPLES as f64 / self.sr;
        let near = libm::round(ATTACK_GAP_S / h) as usize;
        (0..self.values.len())
            .filter(|&i| {
                let v = self.values[i];
                let (lo, hi) = (i.saturating_sub(near), (i + near + 1).min(self.values.len()));
                v >= MIN_STRENGTH
                    && self.values[lo..i].iter().rev().all(|&x| x < v)
                    && self.values[i + 1..hi].iter().all(|&x| x <= v)
            })
            .map(|i| (self.start(i), self.values[i]))
            .collect()
    }

    /// The strongest attack between `from` and `to` seconds: (time, strength).
    fn peak(&self, from: f64, to: f64) -> Option<(f64, f64)> {
        let h = HOP_SAMPLES as f64 / self.sr;
        let a = libm::ceil(from.max(0.0) / h) as usize;
        let b = (libm::floor(to / h) as usize).min(self.values.len().saturating_sub(1));
        if a > b {
            return None;
        }
        let (i, &v) =
            self.values[a..=b]
                .iter()
                .enumerate()
                .fold((0, &f64::NEG_INFINITY), |m, (j, x)| if *x > *m.1 { (j, x) } else { m });
        (v > 0.0).then(|| (self.start(a + i), v))
    }

    /// The time of the attack that peaks at `values[i]`.
    fn start(&self, i: usize) -> f64 {
        let h = HOP_SAMPLES as f64 / self.sr;
        // The function rises over the window before an attack and drops sharply once the attack enters the
        // "before" window, so the attack is where it falls through half its peak after the peak.
        let span = self.window / HOP_SAMPLES + 2;
        let end = (i + span).min(self.values.len() - 1);
        let half = 0.5 * self.values[i];
        for j in i + 1..=end {
            if self.values[j] < half {
                let (hi, lo) = (self.values[j - 1], self.values[j]);
                let frac = if hi > lo { (hi - half) / (hi - lo) } else { 0.0 };
                return (j as f64 - 1.0 + frac) * h;
            }
        }
        i as f64 * h
    }
}

/// Running sum of squares, with a leading 0 (c[t] = energy of samples before t).
fn cumulative_energy(x: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut c = vec![0.0];
    let mut s = 0.0;
    for v in x {
        s += v * v;
        c.push(s);
    }
    c
}

/// A one-pole low-pass at `hz`, run forwards then backwards so it adds no delay.
fn zero_phase_low_pass(y: &[f32], sr: f64, hz: f64) -> Vec<f64> {
    let a = libm::exp(-2.0 * core::f64::consts::PI * hz / sr);
    let mut out: Vec<f64> = Vec::with_capacity(y.len());
    let mut s = 0.0;
    for &v in y {
        s = (1.0 - a) * v as f64 + a * s;
        out.push(s);
    }
    s = 0.0;
    for v in out.iter_mut().rev() {
        s = (1.0 - a) * *v + a * s;
        *v = s;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 22_050.0;

    /// Kick-like clicks starting at `starts` (seconds) over quiet noise.
    fn clicks(starts: &[f64], seconds: f64) -> Vec<f32> {
        let n = (seconds * SR) as usize;
        let mut y: Vec<f32> = (0..n).map(|i| 0.002 * libm::sin(i as f64 * 12.9898) as f32).collect();
        for &t0 in starts {
            let s = libm::round(t0 * SR) as usize;
            for i in 0..(0.06 * SR) as usize {
                if s + i < n {
                    let t = i as f64 / SR;
                    y[s + i] +=
                        (libm::exp(-t / 0.012) * libm::sin(2.0 * core::f64::consts::PI * 70.0 * t + 0.6)) as f32;
                }
            }
        }
        y
    }

    /// The tracker's view: beats on a coarse 23 ms grid, shifted early.
    fn coarse(starts: &[f64], shift: f64) -> Vec<f64> {
        let frame = 512.0 / SR;
        starts.iter().map(|t| libm::round((t - shift) / frame) * frame).collect()
    }

    #[test]
    fn steady_grid_to_a_fraction_of_a_millisecond() {
        for (bpm, offset) in [(124.0, 0.25), (128.0, 0.0731), (174.0, 0.41), (93.5, 0.6)] {
            let p = 60.0 / bpm;
            let starts: Vec<f64> = (0..).map(|k| offset + k as f64 * p).take_while(|&t| t < 59.0).collect();
            let g = fit(
                &clicks(&starts, 60.0),
                SR,
                &coarse(&starts, 0.02),
                &coarse(&starts[2..], 0.02).iter().step_by(4).cloned().collect::<Vec<_>>(),
                4,
                GridMode::Auto,
            )
            .unwrap();
            assert_eq!(g.anchors.len(), 1, "{bpm}: {:?}", g.anchors);
            assert!((g.bpm - bpm).abs() < 0.01, "{bpm}: bpm {}", g.bpm);
            let first = offset - libm::floor(offset / p) * p;
            assert!((g.first_beat - first).abs() < 0.002, "{bpm}: first beat {} vs {first}", g.first_beat);
            let bar = 4.0 * p;
            let want = starts[2] - libm::floor(starts[2] / bar) * bar;
            assert!(
                (g.first_downbeat.unwrap() - want).abs() < 0.002,
                "{bpm}: downbeat {:?} vs {want}",
                g.first_downbeat
            );
            assert!(g.fit_ms < 1.0, "{bpm}: fit {}", g.fit_ms);
        }
    }

    #[test]
    fn a_tempo_change_gets_a_second_anchor() {
        let mut starts = Vec::new();
        let mut t = 0.5;
        for _ in 0..96 {
            starts.push(t);
            t += 60.0 / 120.0;
        }
        let change = t;
        for _ in 0..96 {
            starts.push(t);
            t += 60.0 / 126.0;
        }
        let g = fit(&clicks(&starts, t + 1.0), SR, &coarse(&starts, 0.01), &[], 4, GridMode::Auto).unwrap();
        assert_eq!(g.anchors.len(), 2, "{:?}", g.anchors);
        assert!((g.anchors[0].bpm - 120.0).abs() < 0.02 && (g.anchors[1].bpm - 126.0).abs() < 0.02, "{:?}", g.anchors);
        assert!((g.anchors[1].time - change).abs() < 0.6, "{:?} vs {change}", g.anchors);
        assert_eq!(g.first_downbeat, None);
    }

    #[test]
    fn a_drifting_live_tempo_stays_within_a_few_ms() {
        // A drummer speeding up from 118 to 122 BPM over 120 beats: no single line fits within 20 ms.
        let mut starts = Vec::new();
        let mut t = 0.4;
        for k in 0..120 {
            starts.push(t);
            t += 60.0 / (118.0 + 4.0 * k as f64 / 120.0);
        }
        let g = fit(&clicks(&starts, t + 1.0), SR, &coarse(&starts, 0.01), &[], 4, GridMode::Auto).unwrap();
        assert!(g.anchors.len() >= 2, "{g:?}");
        let mut worst: f64 = 0.0;
        for &s in &starts {
            let a = g.anchors.iter().rev().find(|a| a.time <= s + 0.1).unwrap();
            let p = 60.0 / a.bpm;
            let k = libm::round((s - a.time) / p);
            worst = worst.max((s - (a.time + k * p)).abs());
        }
        assert!(worst < 0.02, "worst {worst} with {:?}", g.anchors);
    }

    #[test]
    fn a_steady_drummer_with_jitter_keeps_one_anchor() {
        // 125 BPM played by hand: each hit up to 8 ms early or late (sd about 4.6 ms), no drift.
        let p = 60.0 / 125.0;
        let starts: Vec<f64> = (0..200)
            .map(|k| 0.3 + k as f64 * p + 0.008 * libm::sin(k as f64 * 7.31 + libm::sin(k as f64 * 1.7)))
            .collect();
        let g = fit(&clicks(&starts, starts[199] + 1.0), SR, &coarse(&starts, 0.01), &[], 4, GridMode::Auto).unwrap();
        assert!(g.anchors.len() <= 2, "{:?}", g.anchors);
        assert!((g.bpm - 125.0).abs() < 0.05 && (g.first_beat - 0.3).abs() < 0.004, "{g:?}");
    }

    #[test]
    fn missing_and_extra_hits_dont_move_it() {
        let p = 60.0 / 125.0;
        let starts: Vec<f64> = (0..110).map(|k| 0.3 + k as f64 * p).collect();
        // Every fifth kick missing, and a loud off-beat hit in every bar.
        let kept: Vec<f64> = starts.iter().enumerate().filter(|(i, _)| i % 5 != 0).map(|(_, &t)| t).collect();
        let mut audio = kept.clone();
        audio.extend(starts.iter().step_by(4).map(|t| t + 0.5 * p));
        let g = fit(&clicks(&audio, 54.0), SR, &coarse(&starts, 0.015), &[], 4, GridMode::Auto).unwrap();
        assert_eq!(g.anchors.len(), 1);
        assert!((g.bpm - 125.0).abs() < 0.01 && (g.first_beat - 0.3).abs() < 0.002, "{g:?}");
    }

    #[test]
    fn even_beats_keep_one_anchor_through_small_wobbles() {
        // 120 BPM whose attacks wobble +-6 ms in slow waves (a mastered track, an encoder): the beats from the
        // core stage are already even, so one line, not an anchor per wave.
        let p = 0.5;
        let starts: Vec<f64> = (0..400).map(|k| 0.2 + k as f64 * p + 0.006 * libm::sin(k as f64 * 0.05)).collect();
        let beats: Vec<f64> = (0..400).map(|k| crate::np::round_dec(0.2 + k as f64 * p - 0.015, 3)).collect();
        let audio = clicks(&starts, 201.0);
        let auto = fit(&audio, SR, &beats, &[], 4, GridMode::Auto).unwrap();
        assert_eq!(auto.anchors.len(), 1, "{:?}", auto.anchors);
        assert!((auto.bpm - 120.0).abs() < 0.01, "{auto:?}");
        // Uneven beats (the tracker's own) over the same attacks may split, but stay within a few ms.
        let uneven: Vec<f64> = starts.iter().map(|t| libm::round((t - 0.015) / (512.0 / SR)) * 512.0 / SR).collect();
        assert!(!is_even(&uneven));
    }

    #[test]
    fn constant_mode_keeps_one_anchor_through_a_tempo_change() {
        let mut starts = Vec::new();
        let mut t = 0.5;
        for k in 0..192 {
            starts.push(t);
            t += 60.0 / if k < 96 { 120.0 } else { 121.0 };
        }
        let g = fit(&clicks(&starts, t + 1.0), SR, &coarse(&starts, 0.01), &[], 4, GridMode::Constant).unwrap();
        assert_eq!(g.anchors.len(), 1, "{:?}", g.anchors);
        assert!((g.bpm - 120.5).abs() < 0.3, "{g:?}");
    }

    #[test]
    fn silence_or_too_few_beats_has_no_grid() {
        assert_eq!(
            fit(
                &vec![0.0; 22_050 * 10],
                SR,
                &(0..20).map(|k| k as f64 * 0.5).collect::<Vec<_>>(),
                &[],
                4,
                GridMode::Auto
            ),
            None
        );
        assert_eq!(fit(&clicks(&[0.5, 1.0], 3.0), SR, &[0.5, 1.0], &[], 4, GridMode::Auto), None);
    }

    #[test]
    fn low_pass_adds_no_delay() {
        let mut y = vec![0.0f32; 4001];
        y[2000] = 1.0;
        let out = zero_phase_low_pass(&y, SR, LOW_HZ);
        let peak = out.iter().enumerate().fold((0, f64::NEG_INFINITY), |m, (i, &v)| if v > m.1 { (i, v) } else { m }).0;
        assert_eq!(peak, 2000);
    }

    #[test]
    fn every_clear_attack_is_listed_once() {
        let starts: Vec<f64> = (0..200).map(|k| 0.213 + k as f64 * 0.4837).collect();
        let found = OnsetFunction::new(&clicks(&starts, 98.0), SR).attacks();
        let missed = starts.iter().filter(|&&s| !found.iter().any(|a| (a.0 - s).abs() < 0.003)).count();
        assert_eq!(missed, 0, "{} attacks", found.len());
        assert!(found.windows(2).all(|w| w[1].0 - w[0].0 > 0.5 * ATTACK_GAP_S), "one attack listed twice");
    }

    fn line(beat: f64, bpm: f64) -> Segment {
        Segment { intercept: beat, period: 60.0 / bpm, k0: 0.0, sse: 0.0, weight: 1.0, used: 100, cost: 0.0 }
    }

    /// Beats at `bpm` from `from` to `to`, each with a softer hit on its half and a hat on its third sixteenth.
    fn played(from: f64, to: f64, bpm: f64) -> Vec<(f64, f64)> {
        let p = 60.0 / bpm;
        let n = libm::round((to - from) / p) as usize;
        (0..n).map(|k| from + k as f64 * p).flat_map(|t| [(t, 10.0), (t + 0.5 * p, 4.0), (t + 0.75 * p, 2.0)]).collect()
    }

    #[test]
    fn a_change_is_placed_on_the_first_beat_of_the_new_tempo() {
        for (a, b, change) in [(120.0, 128.0, 48.0), (126.0, 100.0, 45.714_285_7), (128.0, 124.0, 60.0)] {
            let mut attacks = played(0.0, change, a);
            attacks.extend(played(change, change + 60.0, b));
            for about in [change - 7.3, change, change + 6.1] {
                // The old tempo's line is a little out, as one fitted over a whole part can be.
                let t = change_time(&attacks, &line(0.012, a), &line(change, b), about, (0.0, change + 60.0));
                assert!((t - change).abs() < 0.01, "{a} to {b} at {change}, from {about}: {t}");
            }
        }
    }

    #[test]
    fn a_bar_without_drums_is_not_a_change() {
        let mut attacks = played(0.0, 48.0, 120.0);
        attacks.retain(|a| !(40.0..42.0).contains(&a.0));
        attacks.extend(played(48.0, 108.0, 128.0));
        let t = change_time(&attacks, &line(0.0, 120.0), &line(48.0, 128.0), 44.0, (0.0, 108.0));
        assert!((t - 48.0).abs() < 0.01, "{t}");
    }
}
