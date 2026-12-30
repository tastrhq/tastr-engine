//! The core stage: BPM, beats and downbeats, meter, key, energy, loudness and the
//! shared scalar features.

use super::{Ctx, HOP};
use crate::card::{Card, Key};
use crate::features::Matrix;
use crate::json::Json;
use crate::music;
use crate::np::{
    argmax, clip, mean, mean_f32, median, median_f32, pairwise_sum, percentile, polyfit1, round_dec, round_half_even,
    std, std_f32, strided_mean,
};
use crate::rhythm;

const MIN_BPM: f64 = 70.0;
const MAX_BPM: f64 = 180.0;
const MIN_BEATS: usize = 8;
/// At this share of percussive energy or more the audio is drums alone and gets no key: whatever chroma a drum
/// kit leaves picks a key, often confidently (a drum break 0.88), so confidence can't tell. Set from 100
/// GiantSteps tracks (most percussive 0.736) and 76 drum-only recordings (IDMT-SMT-Drums, MDB Drums: median
/// 0.92, 55 of 76 at 0.85 or more); docs/engine-report.md, "Drum-only clips".
const DRUMS_ONLY: f64 = 0.85;
/// `loop_tempo`: the longest loop it snaps, in bars (a power of two), and how far (in beats over the whole clip)
/// the detected tempo may be from the loop's.
const LOOP_MAX_BARS: u32 = 32;
const LOOP_DRIFT: f64 = 0.1;
/// How far (in beats) the tracked beats may sit from a grid starting at 0 for the clip to count as a loop that
/// starts on its bar 1. A pad loop's soft attacks put the tracker 0.13 beat early.
const LOOP_PHASE: f64 = 0.15;
/// How far (in beats) any tracked beat may stray from the even grid for a loop's grid to replace them.
const LOOP_STEADY: f64 = 0.1;
const THREE_TWO_RATIO: f64 = 0.8;
const THREE_TWO_MAX_METER: f64 = 0.0;
/// Drum & bass read at half tempo (87 for 174) is doubled when the doubled tempo lands in DOUBLE_MIN..MAX_BPM
/// and the snare and clap hit evenly on every beat of the slow grid (`fast_backbeat`): at least
/// BACKBEAT_BALANCE as hard on the weaker of the two hits and BACKBEAT_CONTRAST times the half beats between
/// them. A real 85-90 BPM backbeat hits on every other beat (docs/bench.md, "Tempo notes").
const DOUBLE_MIN: f64 = 160.0;
pub const BACKBEAT_BALANCE: f64 = 0.8;
pub const BACKBEAT_CONTRAST: f64 = 2.0;
/// Pulse clarity: (onset on the tracker's beats / mean onset - 1) / PULSE_SCALE, read before the kick
/// alignment (core.py PULSE_SCALE).
const PULSE_SCALE: f64 = 4.0;
/// `refine_period` searches periods within this fraction of the beat grid's, in steps of REFINE_STEP of it.
const REFINE_SPAN: f64 = 0.025;
const REFINE_STEP: f64 = 0.0002;
/// How far (in beats) a tracked beat may sit from the beat or the off-beat for `one_phase`.
const ONE_PHASE_TOLERANCE: f64 = 0.12;
/// The share of tracked beats that must sit on one of the two phases.
const ONE_PHASE_SHARE: f64 = 0.9;
const METER_CUE_SCALES: [(&str, f64); 6] =
    [("timbre_lag", 0.1), ("bass_lag", 0.27), ("kick", 0.3), ("snare", 0.25), ("change", 0.17), ("bass_change", 0.22)];
pub const METER_THRESHOLD: f64 = 1.0;

pub fn run(ctx: &mut Ctx, card: &mut Card) -> Result<(), String> {
    let sr = ctx.sr;
    let n = ctx.y.len();
    let duration = n as f64 / sr;
    let sq: Vec<f32> = ctx.y.iter().map(|v| v * v).collect();
    let loud = 20.0f32 * libm::log10f((if n > 0 { mean_f32(&sq) } else { f32::NAN }).sqrt() + 1e-9);
    card.core.loudness_db = Some(round_dec(loud as f64, 2));
    // A meter the caller set holds even when no tempo is found (silent or beatless audio).
    if let Some(m @ (3 | 4)) = ctx.beats_per_bar {
        card.core.beats_per_bar = m;
        card.core.meter_set = true;
    }
    if n == 0 || !ctx.y.iter().any(|v| v.abs() > 1e-4) {
        return Ok(());
    }
    let rms_db: Vec<f32> = ctx.rms.iter().map(|&v| 20.0f32 * libm::log10f(v.max(1e-5))).collect();
    let n_frames = ctx.onset.len();

    let (bpm, beat_frames, profile_frames, bpm_conf, stability, pulse_clarity) = tempo_and_beats(ctx, n_frames);
    let fits = bpm.and_then(|b| loop_tempo(b, duration, if ctx.beats_per_bar == Some(3) { 3 } else { 4 }));
    // A loop takes its exact tempo; its grid starts at 0 only when the tracked beats agree that it starts on a
    // beat (a clip that merely has a loop's length keeps its own beat phase, and its bar 1 is found as usual).
    let mut looped = false;
    // Tracked beats at double time (a short clip escapes the octave fold) are read against the double-time
    // period, or every other beat would cancel the phase out. A clip whose tracked beats stray from that even
    // grid (live playing, a tempo change) keeps them and its detected tempo: matching length says nothing about
    // the timing inside.
    let fits = fits.zip(bpm).and_then(|((exact, bars), detected)| {
        let octaves = libm::round(libm::log2(detected / exact)).max(0.0);
        let fine = exact * libm::exp2(octaves);
        let offset = beat_offset(&beat_frames, fine, sr);
        (grid_error(&beat_frames, fine, sr, offset) <= LOOP_STEADY).then_some((exact, bars, offset))
    });
    let (bpm, beat_frames) = match fits {
        Some((exact, bars, offset)) => {
            looped = offset.abs() <= LOOP_PHASE * 60.0 / exact;
            if looped {
                card.extras.set("core.loop_bars", bars);
            }
            (Some(exact), loop_grid(exact, duration, sr, if looped { 0.0 } else { offset }))
        }
        None => (bpm, beat_frames),
    };
    let index = |frames: &[f64]| -> Vec<usize> {
        frames.iter().map(|&f| clip(round_half_even(f), 0.0, n_frames.max(1) as f64 - 1.0) as usize).collect()
    };
    let mut beat_idx = index(&beat_frames);
    let mut tempo = None;
    if let Some(mut bpm) = bpm {
        let beat_times: Vec<f64> = beat_frames.iter().map(|f| f * HOP as f64 / sr).collect();
        set_tempo(ctx, card, bpm, bpm_conf, &beat_times, &beat_idx, duration, looped);
        let profile_beats: Vec<f64> =
            profile_frames.iter().map(|f| f * HOP as f64 / sr).filter(|&t| t >= 0.0 && t <= duration).collect();
        let profile = crate::tempo_profile::analyze(&profile_beats, &ctx.onset, sr, HOP, bpm, duration);
        card.extras.set("core.tempo_profile", profile.to_json());
        card.tempo_profile = Some(profile);
        set_grid(ctx, card, bpm, looped);
        if let Some((main, frames)) = follow_changes(card, duration, sr) {
            bpm = main;
            beat_idx = index(&frames);
            let beat_times: Vec<f64> = frames.iter().map(|f| f * HOP as f64 / sr).collect();
            set_tempo(ctx, card, bpm, bpm_conf, &beat_times, &beat_idx, duration, false);
            let (bar1, meter) = (card.core.downbeat_times.first().copied(), card.core.beats_per_bar);
            if let Some(g) = card.grid.as_mut() {
                g.first_downbeat = bar1;
                card.extras.set("core.grid", g.stored_json(meter));
            }
        }
        tempo = Some(bpm);
    }
    set_features(ctx, card, tempo, &beat_idx, &rms_db, duration, (stability, pulse_clarity));
    set_key(ctx, card);
    if !card.core.downbeat_times.is_empty() {
        let (t, v) = bar_energy_series(&card.core.downbeat_times, &rms_db, sr, HOP, duration);
        card.series.push(("energy".into(), t, v));
    }
    Ok(())
}

/// The exact tempo of a loop: when the clip is a power-of-two number of bars (1 to LOOP_MAX_BARS) long at a
/// tempo within LOOP_DRIFT beats over the whole clip of the detected one, (that tempo, the bars at it), folded
/// into MIN_BPM..MAX_BPM by octaves. A tightly cut loop's length gives its tempo to the sample, where the detector
/// rounds (a one-bar loop at 124 read 121.85). The test is in beats over the whole clip, so it allows 2.5% on one
/// bar but only 0.16% on 16 bars: a longer clip that merely happens to be near a whole number of bars moves by
/// less than the detector's own error.
fn loop_tempo(bpm: f64, duration: f64, beats_per_bar: u32) -> Option<(f64, f64)> {
    if !(bpm > 0.0 && duration > 0.0) {
        return None;
    }
    let detected = duration * bpm / 60.0; // beats in the clip at the detected tempo
    let bars = (0..=LOOP_MAX_BARS.trailing_zeros()).map(|p| 1u32 << p).find(|&bars| {
        let beats = (bars * beats_per_bar) as f64;
        (detected - beats).abs() <= LOOP_DRIFT
    })?;
    let mut exact = 60.0 * (bars * beats_per_bar) as f64 / duration;
    let mut bars = bars as f64;
    while exact >= MAX_BPM {
        exact /= 2.0;
        bars /= 2.0;
    }
    while exact < MIN_BPM {
        exact *= 2.0;
        bars *= 2.0;
    }
    Some((exact, bars))
}

/// Where the tracked beats (frame positions) sit against an even grid at `bpm` from 0: the circular mean of
/// their phases, in seconds, from minus half a beat to plus half a beat.
fn beat_offset(frames: &[f64], bpm: f64, sr: f64) -> f64 {
    let period = 60.0 / bpm;
    let (mut c, mut s) = (0.0, 0.0);
    for &f in frames {
        let a = 2.0 * std::f64::consts::PI * (f * HOP as f64 / sr) / period;
        c += libm::cos(a);
        s += libm::sin(a);
    }
    if frames.is_empty() {
        return 0.0;
    }
    libm::atan2(s, c) / (2.0 * std::f64::consts::PI) * period
}

/// How far, in beats at `bpm`, the farthest tracked beat (frame positions) sits from the even grid at `bpm`
/// through `offset` seconds.
fn grid_error(frames: &[f64], bpm: f64, sr: f64, offset: f64) -> f64 {
    let period = 60.0 / bpm;
    frames
        .iter()
        .map(|&f| {
            let beats = (f * HOP as f64 / sr - offset) / period;
            (beats - libm::round(beats)).abs()
        })
        .fold(0.0, f64::max)
}

/// An even grid at `bpm` from `offset` seconds (folded to the first beat at or after 0) to the end of the clip, as
/// frame positions.
fn loop_grid(bpm: f64, duration: f64, sr: f64, offset: f64) -> Vec<f64> {
    let period = 60.0 / bpm;
    let first = offset.rem_euclid(period);
    let first = if period - first < 1e-9 { 0.0 } else { first };
    // Beats before the end (one exactly at the end is the next pass of the loop).
    let n = libm::ceil((duration - first) / period - 1e-6).max(0.0) as usize;
    (0..n).map(|k| (first + k as f64 * period) * sr / HOP as f64).collect()
}

/// BPM, beats, meter and downbeats on the card.
/// A loop (`looped`) starts on its first downbeat.
#[allow(clippy::too_many_arguments)]
fn set_tempo(
    ctx: &Ctx,
    card: &mut Card,
    bpm: f64,
    conf: f64,
    beat_times: &[f64],
    beat_idx: &[usize],
    duration: f64,
    looped: bool,
) {
    let core = &mut card.core;
    core.bpm = Some(round_dec(bpm, 2));
    core.bpm_confidence = Some(round_dec(conf, 3));
    core.bpm_likely_correct = Some(music::likely_correct("bpm", conf));
    core.beat_times = beat_times.iter().filter(|&&t| t <= duration).map(|&t| round_dec(t, 3)).collect();
    let cues = if beat_idx.len() >= MIN_BEATS && ctx.log_mel.cols >= 2 {
        Some(beat_cues(beat_idx, &ctx.log_mel, &ctx.log_mel_freqs))
    } else {
        None
    };
    let meter = meter_score(beat_idx, &ctx.log_mel, &ctx.log_mel_freqs, cues.as_ref());
    let guess = if meter > METER_THRESHOLD { 3 } else { 4 };
    card.extras.set("core.meter_guess", Json::obj().with("beats_per_bar", guess).with("score", round_dec(meter, 2)));
    let (bpb, set) = match ctx.beats_per_bar {
        Some(m @ (3 | 4)) => (m, true),
        _ => (guess, false),
    };
    let core = &mut card.core;
    core.beats_per_bar = bpb;
    core.meter_set = set;
    let phase = if looped {
        0
    } else {
        downbeat_phase(beat_idx, &ctx.log_mel, &ctx.log_mel_freqs, bpb as usize, cues.as_ref())
    };
    core.downbeat_times = beat_times
        .iter()
        .skip(phase)
        .step_by(bpb as usize)
        .filter(|&&t| t <= duration)
        .map(|&t| round_dec(t, 3))
        .collect();
    card.extras.set("core.bpm_alternatives", vec![round_dec(bpm / 2.0, 2), round_dec(bpm * 2.0, 2)]);
    card.extras.set("core.downbeat_phase", phase);
}

/// The DJ beat grid (grid.rs) from the beats now on the card: `card.grid` and extras["core.grid"], neither when
/// there are too few clear attacks.
fn set_grid(ctx: &Ctx, card: &mut Card, bpm: f64, looped: bool) {
    let c = &card.core;
    let fitted = crate::grid::fit_with_profile(
        &ctx.y,
        ctx.sr,
        &c.beat_times,
        &c.downbeat_times,
        c.beats_per_bar,
        ctx.grid_mode,
        card.tempo_profile.as_ref(),
        Some(&ctx.onset),
        &ctx.low_flux,
    );
    if let Some(g) = &fitted {
        // A loop's length and first sample give its grid exactly, so the card keeps that one: the attacks can only
        // move it off the point where the loop repeats.
        let stored = if looped { g.pinned_to_start(bpm) } else { g.clone() };
        card.extras.set("core.grid", stored.stored_json(c.beats_per_bar));
    }
    card.grid = fitted;
}

/// A part has the whole track's tempo when it is this close to it.
const SAME_TEMPO: f64 = 0.02;

/// On a track whose tempo changes, the tracker's beats follow one tempo and are wrong for the rest of the track. The
/// grid has an anchor per tempo, so the card takes its beats from there: (the card's tempo, the grid's beats as
/// frame positions). The profile's changes move to the anchors too. None when the tempo doesn't change.
fn follow_changes(card: &mut Card, duration: f64, sr: f64) -> Option<(f64, Vec<f64>)> {
    let profile = card.tempo_profile.as_mut().filter(|p| matches!(p.kind, "switch" | "set"))?;
    let anchors = &card.grid.as_ref()?.anchors;
    if anchors.len() != profile.plateaus.len() {
        return None;
    }
    profile.follow_grid(&anchors.iter().map(|a| (a.time, a.bpm)).collect::<Vec<_>>());
    card.extras.set("core.tempo_profile", profile.to_json());
    let mut frames = Vec::new();
    // The tempo read over the whole track, when a part has it, else the longest part's.
    let whole = card.core.bpm.unwrap_or(0.0);
    let mut main = (0.0, 0.0);
    for (i, a) in anchors.iter().enumerate() {
        let period = 60.0 / a.bpm;
        let end = anchors.get(i + 1).map_or(duration, |n| n.time);
        let first = if (a.bpm - whole).abs() <= SAME_TEMPO * whole { duration } else { 0.0 };
        let share = first + end - a.time;
        if share > main.0 {
            main = (share, a.bpm);
        }
        // The last beat before a change is at least half a beat from it.
        let last = if i + 1 < anchors.len() { end - 0.5 * period } else { end };
        let n = libm::ceil((last - a.time) / period).max(0.0) as usize;
        frames.extend((0..n).map(|k| (a.time + k as f64 * period) * sr / HOP as f64));
    }
    Some((main.1, frames))
}

/// The share of spectral power below 150 Hz.
fn low_end(ctx: &Ctx) -> f64 {
    let bins = crate::spectral::BINS;
    let frames = ctx.frames;
    let freqs = crate::features::fft_frequencies(ctx.sr, crate::spectral::N_FFT);
    let mut low = Vec::new();
    let mut all = Vec::with_capacity(bins * frames);
    for (b, &fb) in freqs.iter().enumerate().take(bins) {
        for t in 0..frames {
            let p = ctx.mag[t * bins + b] * ctx.mag[t * bins + b];
            all.push(p);
            if fb < 150.0 {
                low.push(p);
            }
        }
    }
    (pairwise_sum(&low) / (pairwise_sum(&all) + 1e-9)) as f64
}

/// Energy and the scalar features (brightness, percussiveness, danceability, swing...).
fn set_features(
    ctx: &Ctx,
    card: &mut Card,
    bpm: Option<f64>,
    beat_idx: &[usize],
    rms_db: &[f32],
    duration: f64,
    (stability, pulse_clarity): (f64, f64),
) {
    let low_end = low_end(ctx);
    let brightness = clip((mean_f32(&ctx.centroid) / 3500.0f32) as f64, 0.0, 1.0);
    let sum_sq = |x: &[f32]| pairwise_sum(&x.iter().map(|v| v * v).collect::<Vec<f32>>());
    let (hp, pp) = (sum_sq(&ctx.harmonic), sum_sq(&ctx.percussive));
    let perc_ratio = (pp / (hp + pp + 1e-9)) as f64;
    let onsets = rhythm::onset_detect(&ctx.onset, ctx.sr, HOP);
    let onset_rate = if duration > 0.0 { onsets.len() as f64 / duration } else { 0.0 };
    let perc_score = clip(perc_ratio / 0.5, 0.0, 1.0);
    let loud_score = clip((card.core.loudness_db.unwrap() + 30.0) / 22.0, 0.0, 1.0);
    let energy = 0.35 * loud_score + 0.25 * clip(onset_rate / 6.0, 0.0, 1.0) + 0.20 * brightness + 0.20 * perc_score;
    card.core.energy = Some(round_dec(clip(energy, 0.0, 1.0), 3));

    let tempo_fit = bpm.map_or(0.0, |b| libm::exp(-((b - 135.0) / 45.0).powi(2)));
    let danceability = 0.25 * tempo_fit + 0.75 * perc_score;
    let (swing_pct, swing_conf) = if bpm.is_some() { swing(&ctx.onset, beat_idx) } else { (50.0, 0.0) };
    let rdb: Vec<f64> = rms_db.iter().map(|&v| v as f64).collect();
    for (k, v) in [
        ("brightness", round_dec(brightness, 3)),
        ("percussiveness", round_dec(perc_ratio, 3)),
        ("low_end", round_dec(low_end, 3)),
        ("pulse_clarity", round_dec(pulse_clarity, 3)),
        ("danceability", round_dec(clip(danceability, 0.0, 1.0), 3)),
        ("onset_rate", round_dec(onset_rate, 3)),
        ("dynamic_range_db", round_dec(percentile(&rdb, 95.0) - percentile(&rdb, 10.0), 2)),
        ("swing_percent", round_dec(swing_pct, 1)),
        ("swing_confidence", round_dec(swing_conf, 3)),
        ("tempo_stability", round_dec(stability, 3)),
    ] {
        card.set_feature(k, v);
    }
    let raw =
        crate::features::character_raw(&ctx.mag, ctx.sr, &ctx.log_mel, &ctx.rms, &ctx.percussive, &onsets, ctx.y.len());
    for (k, v) in crate::features::character_scores(&raw) {
        card.set_feature(k, round_dec(v, 3));
    }
}

/// The key and its alternatives, when the track has any pitch content and isn't drums alone.
fn set_key(ctx: &Ctx, card: &mut Card) {
    let profile = music::key_profile(&ctx.chroma);
    if !profile.iter().any(|&v| v > 0.0) {
        return;
    }
    if card.feature("percussiveness").is_some_and(|p| p >= DRUMS_ONLY) {
        card.extras.set("core.key_skipped", "drums only");
        return;
    }
    let est = music::estimate_key(&profile);
    card.core.key = Some(Key {
        tonic: est.tonic,
        mode: est.mode,
        scale: music::refine_mode(&profile, est.tonic, est.mode),
        camelot: music::camelot(est.tonic, est.mode),
        confidence: est.confidence,
        likely_correct: music::likely_correct("key", est.confidence),
        mode_uncertain: music::mode_uncertain(&profile, est.tonic, est.mode_margin),
    });
    let alts: Vec<Json> =
        est.alternatives.iter().map(|(k, p)| Json::obj().with("key", k.clone()).with("probability", *p)).collect();
    card.extras.set("core.key_alternatives", Json::Arr(alts));
}

fn diffs(x: &[f64]) -> Vec<f64> {
    x.windows(2).map(|w| w[1] - w[0]).collect()
}

pub fn beat_index(frames: &[f64], n_frames: usize) -> Vec<usize> {
    frames.iter().map(|&f| clip(round_half_even(f), 0.0, n_frames as f64 - 1.0) as usize).collect()
}

/// _tempo_and_beats: (bpm, beat frames, profile beat frames, confidence, stability, pulse clarity).
pub(crate) fn tempo_and_beats(ctx: &mut Ctx, n_frames: usize) -> (Option<f64>, Vec<f64>, Vec<f64>, f64, f64, f64) {
    let Ctx { onset, low_flux, tempogram, log_mel, log_mel_freqs, mel_perc, mel_perc_freqs, air_flux, sr, .. } = ctx;
    let meter_of = |frames: &[f64]| meter_score(&beat_index(frames, n_frames), log_mel, log_mel_freqs, None);
    let backbeat_of = |frames: &[f64]| fast_backbeat(frames, &mid_drum_hits(mel_perc, mel_perc_freqs, air_flux));
    let constant = ctx.grid_mode == crate::grid::GridMode::Constant;
    tempo_from_envelopes_with_raw(onset, low_flux, *sr, n_frames, tempogram, &meter_of, &backbeat_of, constant)
}

/// The drum part between kick and hats (snare, clap, perc) as an onset strength per frame of `mel`, a
/// percussive mel power spectrogram: drums.rs's mid part, less what the kick and hats leak into it.
pub fn mid_drum_hits(mel: &Matrix, freqs: &[f64], air_flux: &[f32]) -> Vec<f32> {
    let [_, mid, _] = crate::drums::Drums::new(mel, freqs, air_flux).nov;
    mid
}

/// How evenly the mid drum part (`mid`, per frame) hits on every beat of the grid `beats` (in those frames):
/// its strongest hit near each half beat, averaged over the four half beats of a two-beat cycle, and of the
/// two pairs one beat apart the stronger pair's (balance, contrast): the weaker hit of the pair over the
/// stronger, and the pair's sum over the other pair's. A backbeat on every other beat has a low balance;
/// drum & bass at half tempo, its snare on every slow beat, a high one.
pub fn fast_backbeat(beats: &[f64], mid: &[f32]) -> (f64, f64) {
    if beats.len() < 2 * MIN_BEATS || mid.is_empty() {
        return (0.0, 0.0);
    }
    let mut halves: Vec<usize> = Vec::with_capacity(2 * beats.len());
    for w in beats.windows(2) {
        for f in [w[0], (w[0] + w[1]) / 2.0] {
            halves.push(clip(round_half_even(f), 0.0, mid.len() as f64 - 1.0) as usize);
        }
    }
    let hits = sample(mid, &halves, 1);
    let m: Vec<f64> = (0..4).map(|p| strided_mean(&hits, p, 4)).collect();
    let (a, b) = if m[0] + m[2] >= m[1] + m[3] { (0, 1) } else { (1, 0) };
    let (pair, other) = (m[a] + m[a + 2], m[b] + m[b + 2]);
    if pair <= 0.0 {
        return (0.0, 0.0);
    }
    (m[a].min(m[a + 2]) / m[a].max(m[a + 2]), pair / (other + 1e-9))
}

/// The tempo logic on its own: an onset envelope and low-band flux on core's frame grid (`sr` / HOP), the
/// 384-lag tempogram mean when already computed (filled in on first use), `meter_of`, the meter score of a
/// beat grid in those frames (the 1.5x switch is skipped when the faster beats group in 3s), and
/// `backbeat_of`, `fast_backbeat` of a beat grid in those frames (it decides the drum & bass doubling). The
/// spectrogram benchmarks call it on envelopes rebuilt from a log-mel spectrogram (bench.rs).
#[allow(clippy::too_many_arguments)]
pub fn tempo_from_envelopes(
    onset: &[f32],
    low_flux: &[f32],
    sr: f64,
    n_frames: usize,
    tempogram: &mut Option<Vec<f64>>,
    meter_of: &dyn Fn(&[f64]) -> f64,
    backbeat_of: &dyn Fn(&[f64]) -> (f64, f64),
    constant: bool,
) -> (Option<f64>, Vec<f64>, f64, f64, f64) {
    let (bpm, frames, _, conf, stability, pulse) =
        tempo_from_envelopes_with_raw(onset, low_flux, sr, n_frames, tempogram, meter_of, backbeat_of, constant);
    (bpm, frames, conf, stability, pulse)
}

#[allow(clippy::too_many_arguments)]
fn tempo_from_envelopes_with_raw(
    onset: &[f32],
    low_flux: &[f32],
    sr: f64,
    n_frames: usize,
    tempogram: &mut Option<Vec<f64>>,
    meter_of: &dyn Fn(&[f64]) -> f64,
    backbeat_of: &dyn Fn(&[f64]) -> (f64, f64),
    constant: bool,
) -> (Option<f64>, Vec<f64>, Vec<f64>, f64, f64, f64) {
    let hop = HOP as f64;
    let max = onset.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    if n_frames < 2 || max <= 1e-6 || std_f32(onset) < 1e-6 {
        return (None, Vec::new(), Vec::new(), 0.0, 0.0, 0.0);
    }
    let frames = tracked_beats(onset, sr, n_frames);
    let bpm = 60.0 / (median(&diffs(&frames)) * hop / sr);
    let (bpm, frames) = three_over_two(onset, sr, tempogram, meter_of, bpm, frames);
    let (bpm, frames) = fold_into_range(bpm, frames);
    let (mut bpm, frames) = double_for_fast_backbeat(bpm, frames, backbeat_of);
    let ibis: Vec<f64> = diffs(&frames).iter().map(|d| d * hop / sr).collect();
    let stability = if ibis.is_empty() { 0.0 } else { clip(1.0 - std(&ibis) / (mean(&ibis) + 1e-9) * 4.0, 0.0, 1.0) };
    let raw_frames = frames.clone();
    let frames = regularize(&frames, n_frames);
    let (frames, one_phased) = if is_uniform(&frames) {
        (frames, false)
    } else if let Some(even) = one_phase(&frames, onset, n_frames, constant) {
        (even, !constant)
    } else {
        (frames, false)
    };
    let profile_frames = if one_phased { frames.clone() } else { raw_frames };
    let picked: Vec<f32> = beat_index(&frames, n_frames).into_iter().map(|i| onset[i]).collect();
    let ratio = mean_f32(&picked) / (mean_f32(onset) + 1e-9);
    let pulse = clip(((ratio - 1.0) as f64) / PULSE_SCALE, 0.0, 1.0);
    let mut frames = align_to_kick(&frames, low_flux);
    if frames.len() > 1 {
        let fit = beat_period(&frames);
        let period = refine_period(onset, fit);
        if is_uniform(&frames) {
            frames = respace(&frames, period, n_frames);
        }
        bpm = 60.0 * sr / (hop * period);
    }
    (Some(bpm), frames, profile_frames, 0.5 * stability + 0.5 * pulse, stability, pulse)
}

/// The beat tracker's beats, or an even grid at its tempo (120 BPM when it has none) when it finds too few.
fn tracked_beats(onset: &[f32], sr: f64, n_frames: usize) -> Vec<f64> {
    let (mut tempo, beats) = rhythm::beat_track(onset, sr, HOP, None);
    if beats.len() >= MIN_BEATS && tempo > 0.0 {
        return beats.iter().map(|&b| b as f64).collect();
    }
    if tempo <= 0.0 {
        tempo = 120.0;
    }
    let step = 60.0 / tempo * sr / HOP as f64;
    let count = libm::ceil(n_frames as f64 / step) as usize;
    (0..count).map(|i| i as f64 * step).collect()
}

/// Try 1.5x the tempo (a 3:2 error): taken when its periodicity is nearly as strong and its beats don't read as
/// triple meter.
fn three_over_two(
    onset: &[f32],
    sr: f64,
    tempogram: &mut Option<Vec<f64>>,
    meter_of: &dyn Fn(&[f64]) -> f64,
    bpm: f64,
    frames: Vec<f64>,
) -> (f64, Vec<f64>) {
    if !(bpm * 1.5 < MAX_BPM
        && periodicity(onset, sr, tempogram, bpm * 1.5) >= THREE_TWO_RATIO * periodicity(onset, sr, tempogram, bpm))
    {
        return (bpm, frames);
    }
    let faster: Vec<f64> = rhythm::beat_track(onset, sr, HOP, Some(bpm * 1.5)).1.iter().map(|&b| b as f64).collect();
    if faster.len() >= MIN_BEATS && meter_of(&faster) <= THREE_TWO_MAX_METER {
        return (60.0 / (median(&diffs(&faster)) * HOP as f64 / sr), faster);
    }
    (bpm, frames)
}

/// Double or halve the beats until the tempo is in MIN_BPM..MAX_BPM (halving only while enough beats remain).
fn fold_into_range(mut bpm: f64, mut frames: Vec<f64>) -> (f64, Vec<f64>) {
    while bpm < MIN_BPM {
        let mut all = frames.clone();
        all.extend(frames.windows(2).map(|w| (w[0] + w[1]) / 2.0));
        all.sort_by(|a, b| a.total_cmp(b));
        frames = all;
        bpm *= 2.0;
    }
    while bpm >= MAX_BPM && frames.len() >= 2 * MIN_BEATS {
        frames = frames.iter().step_by(2).cloned().collect();
        bpm /= 2.0;
    }
    (bpm, frames)
}

/// Double a tempo whose double lands in DOUBLE_MIN..MAX_BPM when the snare hits on every beat (drum & bass
/// read at half tempo); the new beats go halfway between the old.
fn double_for_fast_backbeat(bpm: f64, frames: Vec<f64>, backbeat_of: &dyn Fn(&[f64]) -> (f64, f64)) -> (f64, Vec<f64>) {
    if !(2.0 * bpm >= DOUBLE_MIN && 2.0 * bpm < MAX_BPM) {
        return (bpm, frames);
    }
    let (balance, contrast) = backbeat_of(&frames);
    if balance < BACKBEAT_BALANCE || contrast < BACKBEAT_CONTRAST {
        return (bpm, frames);
    }
    let mut all = frames.clone();
    all.extend(frames.windows(2).map(|w| (w[0] + w[1]) / 2.0));
    all.sort_by(|a, b| a.total_cmp(b));
    (2.0 * bpm, all)
}

/// _periodicity: the 384-lag tempogram's mean strength at `bpm`, best of the nearest three lags. The
/// tempogram is computed on first use and kept in `tempogram`.
fn periodicity(onset: &[f32], sr: f64, tempogram: &mut Option<Vec<f64>>, bpm: f64) -> f64 {
    let ac = tempogram.get_or_insert_with(|| rhythm::tempogram_mean(&rhythm::tempogram(onset, 384), 384, onset.len()));
    let bpms = rhythm::tempo_frequencies(ac.len(), sr, HOP);
    let d: Vec<f64> = bpms[1..].iter().map(|b| (b - bpm).abs()).collect();
    let mut i = 0;
    for (j, &v) in d.iter().enumerate() {
        if v < d[i] {
            i = j;
        }
    }
    let i = i + 1;
    ac[(i - 1).max(1)..(i + 2).min(ac.len())].iter().cloned().fold(f64::NEG_INFINITY, f64::max)
}

/// The beat count at each tracked beat: 0 at the first, then each gap rounded to a whole number of typical
/// beats (the mean of the gaps under 1.5x the median), so a missed beat counts as two.
fn beat_counts(frames: &[f64]) -> Vec<f64> {
    let d = diffs(frames);
    let med = median(&d);
    let small: Vec<f64> = d.iter().cloned().filter(|&v| v < 1.5 * med).collect();
    let typical = mean(&small);
    let mut k = vec![0.0f64];
    let mut acc = 0.0;
    for v in &d {
        acc += round_half_even(v / typical).max(1.0);
        k.push(acc);
    }
    k
}

/// The beat period in frames: the slope of a line through the beats against their beat counts. The tracker's
/// beats sit on whole frames, so the median gap snaps to one (21 or 22 frames is 123.05 or 117.45 BPM) while
/// the beats themselves alternate and average in between. Under MIN_BEATS beats, or when the fit fails, the
/// median gap.
fn beat_period(frames: &[f64]) -> f64 {
    let med = median(&diffs(frames));
    if frames.len() < MIN_BEATS {
        return med;
    }
    let (period, _) = polyfit1(&beat_counts(frames), frames);
    if period.is_finite() && period > 0.5 * med && period < 1.5 * med {
        period
    } else {
        med
    }
}

/// The beat period (in frames) near `period` that best matches the whole onset envelope: the strongest sum of the
/// envelope's Fourier magnitudes at the beat and half-beat rates, searched within REFINE_SPAN of `period`. The
/// line fit through the tracked beats is only as good as the beat count: where the tracker slips (a gap of 1.2
/// beats counted as one), it reads low. A steady track's periodicity over its whole length pins the tempo to a
/// few hundredths of a BPM. `period` itself when the best lies on the edge of the search, or the envelope is flat.
fn refine_period(onset: &[f32], period: f64) -> f64 {
    if onset.len() < 2 || period.is_nan() || period <= 1.0 {
        return period;
    }
    let m = mean_f32(onset) as f64;
    let x: Vec<f64> = onset.iter().map(|&v| v as f64 - m).collect();
    let steps = libm::round(REFINE_SPAN / REFINE_STEP) as i64;
    let mut best = (f64::NEG_INFINITY, 0i64);
    for s in -steps..=steps {
        let p = period * (1.0 + s as f64 * REFINE_STEP);
        let score = fourier_mag(&x, 1.0 / p) + fourier_mag(&x, 2.0 / p);
        if score > best.0 {
            best = (score, s);
        }
    }
    if !best.0.is_finite() || best.0 <= 0.0 || best.1.abs() == steps {
        return period;
    }
    period * (1.0 + best.1 as f64 * REFINE_STEP)
}

/// |sum x[n] e^(-2 pi i f n)|, `f` in cycles per frame (the rotation is stepped, not recomputed per frame).
fn fourier_mag(x: &[f64], f: f64) -> f64 {
    let w = 2.0 * core::f64::consts::PI * f;
    let (step_re, step_im) = (libm::cos(w), -libm::sin(w));
    let (mut c, mut s) = (1.0f64, 0.0f64);
    let (mut re, mut im) = (0.0, 0.0);
    for (i, &v) in x.iter().enumerate() {
        if i % 1024 == 0 {
            let a = w * i as f64;
            (c, s) = (libm::cos(a), -libm::sin(a));
        }
        re += v * c;
        im += v * s;
        (c, s) = (c * step_re - s * step_im, c * step_im + s * step_re);
    }
    libm::sqrt(re * re + im * im)
}

/// Whether the beats are an even grid (as `regularize` and `align_to_kick` leave a steady track), allowing for the
/// first beat clamped to frame 0.
fn is_uniform(frames: &[f64]) -> bool {
    if frames.len() < MIN_BEATS {
        return false;
    }
    let d = diffs(&frames[1..]);
    let med = median(&d);
    d.iter().all(|v| (v - med).abs() < 1e-6 * med.max(1.0))
}

/// An even grid at `period`, kept on the middle beat of `frames` and spanning the track as `align_to_kick` leaves
/// it (from frame -2, clamped to 0, to the last frame).
fn respace(frames: &[f64], period: f64, n_frames: usize) -> Vec<f64> {
    let mid = frames[frames.len() / 2];
    let first = libm::ceil((-2.0 - mid) / period - 1e-9) as i64;
    let last = libm::floor((n_frames as f64 - 1.0 - mid) / period + 1e-9) as i64;
    (first..=last).map(|k| (mid + period * k as f64).max(0.0)).collect()
}

/// _regularize: a uniform grid across the track when the tracked beats are steady.
fn regularize(frames: &[f64], n_frames: usize) -> Vec<f64> {
    if frames.len() < MIN_BEATS {
        return frames.to_vec();
    }
    let k = beat_counts(frames);
    let (period, offset) = polyfit1(&k, frames);
    let worst =
        frames.iter().zip(&k).map(|(f, kk)| (f - (offset + period * kk)).abs()).fold(f64::NEG_INFINITY, f64::max);
    if period > 0.0 && worst <= 0.2 * period {
        return even_grid(offset, period, n_frames);
    }
    frames.to_vec()
}

/// Beats at `offset + period * i` from the first at or after frame 0 to the last frame.
fn even_grid(offset: f64, period: f64, n_frames: usize) -> Vec<f64> {
    let first = libm::ceil(-offset / period - 1e-9) as i64;
    let last = libm::floor((n_frames as f64 - 1.0 - offset) / period) as i64;
    (first..=last).map(|i| offset + period * i as f64).collect()
}

/// A steady tempo whose tracked beats drift onto the off-beat for a stretch and back (the tracker follows an
/// off-beat bass or hi-hat): measured against an even grid at the whole envelope's beat period (`refine_period`),
/// nearly every beat sits on one phase or half a beat from it. Then one even grid on the phase most beats share
/// (`align_to_kick` may still move it onto the kick). None when the beats wander off both phases (a tempo that
/// really changes, a live drummer) or never leave the main one.
fn one_phase(frames: &[f64], onset: &[f32], n_frames: usize, constant: bool) -> Option<Vec<f64>> {
    if frames.len() < MIN_BEATS {
        return None;
    }
    let period = refine_period(onset, beat_period(frames));
    if period.is_nan() || period <= 1.0 {
        return None;
    }
    let tau = 2.0 * core::f64::consts::PI;
    // Phase in beats, 0..1, against a grid through frame 0; doubled angles map both phases to one direction.
    let phases: Vec<f64> = frames.iter().map(|f| (f / period).rem_euclid(1.0)).collect();
    let (c, s) =
        phases.iter().fold((0.0, 0.0), |a, p| (a.0 + libm::cos(2.0 * tau * p), a.1 + libm::sin(2.0 * tau * p)));
    let base = (libm::atan2(s, c) / (2.0 * tau)).rem_euclid(0.5);
    let dist = |p: f64, centre: f64| {
        let d = (p - centre).rem_euclid(1.0);
        d.min(1.0 - d)
    };
    let (mut on, mut off) = (0usize, 0usize);
    for &p in &phases {
        if dist(p, base) <= ONE_PHASE_TOLERANCE {
            on += 1;
        } else if dist(p, base + 0.5) <= ONE_PHASE_TOLERANCE {
            off += 1;
        }
    }
    let n = frames.len();
    if !constant && (((on + off) as f64) < ONE_PHASE_SHARE * n as f64 || on.min(off) == 0) {
        return None;
    }
    let phase = if on >= off { base } else { base + 0.5 };
    Some(even_grid(phase * period, period, n_frames))
}

/// _align_to_kick: slide the grid onto the kick when the kick evidence is clearly stronger elsewhere.
fn align_to_kick(frames: &[f64], low_flux: &[f32]) -> Vec<f64> {
    let n = low_flux.len();
    let max = low_flux.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    if frames.len() < MIN_BEATS || n == 0 || max <= 0.0 {
        return frames.to_vec();
    }
    let period = median(&diffs(frames));
    let half = libm::floor(period / 2.0) as i64;
    let scores: Vec<f32> = (-half..=half)
        .map(|d| {
            let v: Vec<f32> = frames
                .iter()
                .map(|&f| low_flux[clip(round_half_even(f + d as f64), 0.0, n as f64 - 1.0) as usize])
                .collect();
            mean_f32(&v)
        })
        .collect();
    let base = scores[half as usize];
    let mut best = 0;
    for (i, &s) in scores.iter().enumerate() {
        if s > scores[best] {
            best = i;
        }
    }
    if scores[best] <= base * 1.25 + 1e-9 {
        return frames.to_vec();
    }
    let shift = best as f64 - half as f64;
    let mut shifted: Vec<f64> =
        frames.iter().map(|f| f + shift).filter(|&f| f >= -2.0 && f <= n as f64 - 1.0).collect();
    if shifted.is_empty() {
        return frames.to_vec();
    }
    while shifted[0] - period >= -2.0 {
        shifted.insert(0, shifted[0] - period);
    }
    shifted.iter().map(|&f| f.max(0.0)).collect()
}

/// Peak of an envelope within `radius` frames of each frame.
fn sample(env: &[f32], frames: &[usize], radius: usize) -> Vec<f64> {
    frames
        .iter()
        .map(|&f| {
            let (a, b) = (f.saturating_sub(radius), (f + radius + 1).min(env.len()));
            if b > a {
                env[a..b].iter().cloned().fold(f32::NEG_INFINITY, f32::max) as f64
            } else {
                0.0
            }
        })
        .collect()
}

pub struct Cues {
    kick: Vec<f64>,
    snare: Vec<f64>,
    /// beats x bands, float32 as numpy has them
    timbre: Vec<Vec<f32>>,
    bass: Vec<Vec<f32>>,
    change: Vec<f64>,
    bass_change: Vec<f64>,
    near_quiet: Vec<bool>,
}

fn rows_in(freqs: &[f64], lo: f64, hi: f64) -> Vec<usize> {
    (0..freqs.len()).filter(|&r| freqs[r] >= lo && freqs[r] < hi).collect()
}

/// Mean positive rise per frame over the given rows (float32, rows added in order).
fn band_flux(m: &Matrix, rows: &[usize]) -> Vec<f32> {
    let t = m.cols;
    let mut acc = vec![0.0f32; t];
    for &r in rows {
        let row = m.row(r);
        for (j, a) in acc.iter_mut().enumerate() {
            let prev = row[j.saturating_sub(1)];
            *a += 0.0f32.max(row[j] - prev);
        }
    }
    acc.iter().map(|a| a / rows.len() as f32).collect()
}

fn norm_f32(v: &[f32]) -> f32 {
    pairwise_sum(&v.iter().map(|x| x * x).collect::<Vec<f32>>()).sqrt()
}

pub fn beat_cues(beat_frames: &[usize], log_mel: &Matrix, freqs: &[f64]) -> Cues {
    let n_frames = log_mel.cols;
    let frames: Vec<usize> = beat_frames.iter().map(|&f| f.min(n_frames - 1)).collect();
    let spectra = |lo: f64, hi: f64| -> Vec<Vec<f32>> {
        let rows = rows_in(freqs, lo, hi);
        let last = frames[frames.len() - 1];
        let step = (last as i64 - frames[frames.len() - 2] as i64).max(1) as usize;
        let mut edges = frames.clone();
        edges.push(n_frames.min(last + step));
        edges
            .windows(2)
            .map(|w| {
                let (a, b) = (w[0], w[1].max(w[0] + 1));
                rows.iter().map(|&r| mean_f32(&log_mel.row(r)[a..b.min(n_frames)])).collect()
            })
            .collect()
    };
    let timbre = spectra(60.0, 5000.0);
    let bass = spectra(30.0, 250.0);
    let changes = |x: &Vec<Vec<f32>>| -> Vec<f64> {
        let mut out = vec![0.0];
        for w in x.windows(2) {
            let d: Vec<f32> = w[1].iter().zip(&w[0]).map(|(a, b)| a - b).collect();
            out.push(norm_f32(&d) as f64);
        }
        out
    };
    let mut change = changes(&timbre);
    let mut bass_change = changes(&bass);
    let level: Vec<f32> = timbre.iter().map(|v| mean_f32(v)).collect();
    let thr = 0.5f32 * median_f32(&level);
    let quiet: Vec<bool> = level.iter().map(|&l| l < thr).collect();
    let n = quiet.len();
    let mut near: Vec<bool> =
        (0..n).map(|i| quiet[i] || (i > 0 && quiet[i - 1]) || (i + 1 < n && quiet[i + 1])).collect();
    for (i, &q) in quiet.iter().enumerate() {
        if q {
            for v in near.iter_mut().take((i + 5).min(n)).skip(i.saturating_sub(4)) {
                *v = true;
            }
        }
    }
    for i in 0..n {
        if near[i] {
            change[i] = 0.0;
            bass_change[i] = 0.0;
        }
    }
    Cues {
        kick: sample(&band_flux(log_mel, &rows_in(freqs, 30.0, 150.0)), &frames, 2),
        snare: sample(&band_flux(log_mel, &rows_in(freqs, 180.0, 2500.0)), &frames, 2),
        timbre,
        bass,
        change,
        bass_change,
        near_quiet: near,
    }
}

fn per_phase(v: &[f64], m: usize) -> Vec<f64> {
    (0..m).map(|p| strided_mean(v, p, m)).collect()
}

pub fn downbeat_phase(beat_frames: &[usize], log_mel: &Matrix, freqs: &[f64], m: usize, cues: Option<&Cues>) -> usize {
    if beat_frames.len() < MIN_BEATS || log_mel.cols < 2 {
        return 0;
    }
    let owned;
    let c = match cues {
        Some(c) => c,
        None => {
            owned = beat_cues(beat_frames, log_mel, freqs);
            &owned
        }
    };
    let n = c.timbre.len();
    let mut bar_change = vec![0.0f64; n];
    let bands = c.timbre[0].len();
    let block_mean = |a: usize, b: usize| -> Vec<f32> {
        (0..bands)
            .map(|j| {
                let mut s = 0.0f32;
                for row in &c.timbre[a..b] {
                    s += row[j];
                }
                s / (b - a) as f32
            })
            .collect()
    };
    if n >= m {
        for (i, bc) in bar_change.iter_mut().enumerate().take(n - m + 1).skip(m) {
            let (x, y) = (block_mean(i, i + m), block_mean(i - m, i));
            let d: Vec<f32> = x.iter().zip(&y).map(|(a, b)| a - b).collect();
            let mut dot = 0.0f32;
            for v in &d {
                dot += v * v;
            }
            *bc = dot.sqrt() as f64;
        }
    }
    for (bc, &q) in bar_change.iter_mut().zip(&c.near_quiet) {
        if q {
            *bc = 0.0;
        }
    }
    let sn = per_phase(&c.snare, m);
    let backbeat: Vec<f64> = if m == 4 {
        (0..4).map(|p| sn[(p + 1) % 4] + sn[(p + 3) % 4] - sn[p] - sn[(p + 2) % 4]).collect()
    } else {
        let total: f64 = sn.iter().sum();
        sn.iter().map(|s| (total - s) / (m as f64 - 1.0) - s).collect()
    };
    let mut total = vec![0.0f64; m];
    for sc in [
        per_phase(&c.kick, m),
        backbeat,
        per_phase(&c.change, m),
        per_phase(&c.bass_change, m),
        per_phase(&bar_change, m),
    ] {
        let (mu, sd) = (mean(&sc), std(&sc));
        for (t, s) in total.iter_mut().zip(&sc) {
            *t += (s - mu) / (sd + 1e-9);
        }
    }
    let best = argmax(&total);
    if total[best] - total[0] > 1.0 {
        best
    } else {
        0
    }
}

pub fn meter_score(beat_frames: &[usize], log_mel: &Matrix, freqs: &[f64], cues: Option<&Cues>) -> f64 {
    if beat_frames.len() < 2 * MIN_BEATS || log_mel.cols < 2 {
        return 0.0;
    }
    let owned;
    let c = match cues {
        Some(c) => c,
        None => {
            owned = beat_cues(beat_frames, log_mel, freqs);
            &owned
        }
    };
    let lag_ratio = |x: &Vec<Vec<f32>>| -> f64 {
        let d = |k: usize| -> f32 {
            let norms: Vec<f32> = (k..x.len())
                .map(|i| norm_f32(&x[i].iter().zip(&x[i - k]).map(|(a, b)| a - b).collect::<Vec<f32>>()))
                .collect();
            mean_f32(&norms)
        };
        let (d3, d4, d6, d8) = (d(3), d(4), d(6), d(8));
        libm::logf((d4 + d8 + 1e-9) / (d3 + d6 + 1e-9)) as f64
    };
    let spread = |v: &[f64], m: usize| -> f64 { std(&per_phase(v, m)) / (std(v) + 1e-9) };
    let mut total = 0.0;
    for (k, s) in METER_CUE_SCALES {
        let raw = match k {
            "timbre_lag" => lag_ratio(&c.timbre),
            "bass_lag" => lag_ratio(&c.bass),
            _ => {
                let v = match k {
                    "kick" => &c.kick,
                    "snare" => &c.snare,
                    "change" => &c.change,
                    _ => &c.bass_change,
                };
                spread(v, 3) - spread(v, 4)
            }
        };
        total += raw / s;
    }
    total
}

/// Where the off-beat 16th lands inside each beat, as (percent, confidence).
fn swing(onset: &[f32], beats: &[usize]) -> (f64, f64) {
    let (mut pos, mut w) = (Vec::new(), Vec::new());
    for p in beats.windows(2) {
        let (a, b) = (p[0], p[1]);
        let length = b as i64 - a as i64;
        if length < 8 {
            continue;
        }
        let lo = a + (length as f64 * 0.18) as usize;
        let hi = (a + (length as f64 * 0.42) as usize).min(onset.len());
        if hi <= lo {
            continue;
        }
        let win = &onset[lo..hi];
        let mut k = 0;
        for (i, &v) in win.iter().enumerate() {
            if v > win[k] {
                k = i;
            }
        }
        let mut offset = k as f64;
        if k > 0 && k < win.len() - 1 {
            let (l, c, r) = (win[k - 1], win[k], win[k + 1]);
            let denom = l - 2.0 * c + r;
            if denom < 0.0 {
                offset += (0.5f32 * (l - r) / denom).clamp(-0.5, 0.5) as f64;
            }
        }
        pos.push((lo as f64 + offset - a as f64) / length as f64);
        w.push(win[k] as f64);
    }
    let wsum = pairwise_sum(&w);
    if pos.is_empty() || w.iter().sum::<f64>() == 0.0 {
        return (50.0, 0.0);
    }
    let pw: Vec<f64> = pos.iter().zip(&w).map(|(p, w)| p * w).collect();
    let avg = pairwise_sum(&pw) / wsum;
    let dev: Vec<f64> = pos.iter().zip(&w).map(|(p, w)| (p - avg) * (p - avg) * w).collect();
    let spread = libm::sqrt(pairwise_sum(&dev) / wsum);
    (clip(avg / 0.5 * 100.0, 50.0, 75.0), clip(1.0 - spread / 0.08, 0.0, 1.0))
}

/// The card's "energy" series: each bar's mean RMS in dB, scaled 0 to 1 between the 5th and 95th percentile
/// bars, at its downbeat. `rms_db` is per frame, `hop` samples apart at `sr`.
pub fn bar_energy_series(
    downbeats: &[f64],
    rms_db: &[f32],
    sr: f64,
    hop: usize,
    duration: f64,
) -> (Vec<f64>, Vec<f64>) {
    let mut edges = downbeats.to_vec();
    edges.push(duration);
    let raw: Vec<f64> = edges
        .windows(2)
        .map(|w| {
            let fa = (w[0] * sr / hop as f64) as usize;
            let fb = ((w[1] * sr / hop as f64) as usize).max(fa + 1);
            let seg = if fa < rms_db.len() { &rms_db[fa..fb.min(rms_db.len())] } else { &rms_db[rms_db.len() - 1..] };
            mean_f32(seg) as f64
        })
        .collect();
    let (lo, hi) = (percentile(&raw, 5.0), percentile(&raw, 95.0));
    let norm: Vec<f64> = if hi - lo < 1e-9 {
        vec![0.5; raw.len()]
    } else {
        raw.iter().map(|v| clip((v - lo) / (hi - lo), 0.0, 1.0)).collect()
    };
    (downbeats.iter().map(|&t| round_dec(t, 3)).collect(), norm.iter().map(|&v| round_dec(v, 3)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_tempo_snaps_whole_bars_and_leaves_the_rest() {
        let bars_at = |bpm: f64, bars: f64| bars * 4.0 * 60.0 / bpm;
        // A one-bar loop at 124 read 121.85: 0.07 beats out over the clip, so it snaps.
        assert_eq!(loop_tempo(121.85, bars_at(124.0, 1.0), 4), Some((124.0, 1.0)));
        // Read at double time: snapped, then folded back into range, with the bars at the folded tempo.
        let (bpm, bars) = loop_tempo(183.95, bars_at(92.0, 2.0), 4).unwrap();
        assert!((bpm - 92.0).abs() < 1e-9 && bars == 2.0, "{bpm} {bars}");
        // Three bars isn't a loop length; nor is a clip whose length is off by more than LOOP_DRIFT beats.
        assert_eq!(loop_tempo(124.0, bars_at(124.0, 3.0), 4), None);
        assert_eq!(loop_tempo(124.0, bars_at(124.0, 16.0) + 0.15 * 60.0 / 124.0, 4), None);
        // The longer the clip, the less it may move: 16 bars allow 0.16%, so 0.5% off stays as detected.
        assert_eq!(loop_tempo(124.0 * 1.005, bars_at(124.0, 16.0), 4), None);
        assert!(loop_tempo(124.0 * 1.001, bars_at(124.0, 16.0), 4).is_some());
        // A 3/4 meter the caller set counts three beats a bar.
        assert_eq!(loop_tempo(119.0, bars_at(120.0, 2.0) * 0.75, 3), Some((120.0, 2.0)));
        assert_eq!(loop_tempo(124.0, bars_at(124.0, 64.0), 4), None, "longer than LOOP_MAX_BARS");
        assert_eq!(loop_tempo(0.0, 2.0, 4), None);
    }

    #[test]
    fn a_clip_with_a_loops_length_but_offset_beats_keeps_their_phase() {
        // 16 bars at 128 is exactly 30 s; kicks start 0.1 s in (0.21 beat), so it isn't a loop cut on bar 1.
        let sr = crate::SR as f64;
        let period = 60.0 / 128.0;
        let mut y = vec![0.0f32; (30.0 * sr) as usize];
        for k in 0..64 {
            let start = libm::round((0.1 + k as f64 * period) * sr) as usize;
            for i in 0..((0.06 * sr) as usize).min(y.len().saturating_sub(start)) {
                let t = i as f64 / sr;
                y[start + i] += (libm::exp(-t / 0.01) * libm::sin(2.0 * std::f64::consts::PI * 70.0 * t)) as f32;
            }
        }
        let card = crate::analyze(y, None, None);
        assert_eq!(card.core.bpm, Some(128.0));
        assert!(card.extras.get("core.loop_bars").is_none());
        for (k, &t) in card.core.beat_times.iter().take(8).enumerate() {
            assert!((t - (0.1 + k as f64 * period)).abs() < 0.03, "beat {k} at {t}");
        }
    }

    #[test]
    fn a_loop_tracked_at_double_time_still_starts_on_its_first_beat() {
        // Eight beats at 183.95 BPM from 0, snapped to 92: against 92's period alternate beats would cancel.
        let sr = crate::SR as f64;
        let fps = sr / HOP as f64;
        let frames: Vec<f64> = (0..8).map(|k| k as f64 * 60.0 / 183.95 * fps).collect();
        let octaves = libm::round(libm::log2(183.95 / 92.0));
        assert!(beat_offset(&frames, 92.0 * libm::exp2(octaves), sr).abs() < 0.01);
        assert!(beat_offset(&frames, 92.0, sr).abs() > 0.05, "the cancelling the fold avoids");
    }

    #[test]
    fn a_clip_with_a_loops_length_but_drifting_beats_keeps_them() {
        // Two bars' length at 120 (4 s), but the hits speed up: 0, 0.55, 1.05, 1.5, 1.9, 2.3, 2.7, 3.1 s.
        let sr = crate::SR as f64;
        let hits = [0.0, 0.55, 1.05, 1.5, 1.9, 2.3, 2.7, 3.1];
        let frames: Vec<f64> = hits.iter().map(|t| t * sr / HOP as f64).collect();
        let offset = beat_offset(&frames, 120.0, sr);
        assert!(grid_error(&frames, 120.0, sr, offset) > LOOP_STEADY);
        let even: Vec<f64> = (0..8).map(|k| k as f64 * 0.5 * sr / HOP as f64).collect();
        assert!(grid_error(&even, 120.0, sr, beat_offset(&even, 120.0, sr)) < 1e-6);
    }

    #[test]
    fn grid_offsets_fold_to_the_first_beat() {
        let fps = crate::SR as f64 / HOP as f64;
        let period = 0.5; // 120 BPM
        assert!((beat_offset(&[0.1 * fps, 0.6 * fps, 1.1 * fps], 120.0, crate::SR as f64) - 0.1).abs() < 1e-9);
        assert!((beat_offset(&[0.45 * fps, 0.95 * fps], 120.0, crate::SR as f64) + 0.05).abs() < 1e-9);
        let g = loop_grid(120.0, 2.0, crate::SR as f64, -0.05);
        assert_eq!(g.len(), 4);
        assert!((g[0] / fps - (period - 0.05)).abs() < 1e-9);
    }

    #[test]
    fn drums_alone_get_no_key() {
        // Hi-hat-like noise bursts on eighths for 8 s: all percussive, so no key, and the card says why.
        let sr = crate::SR as f64;
        let mut y = vec![0.0f32; (8.0 * sr) as usize];
        let mut seed = 12345u32;
        let step = (60.0 / 128.0 / 2.0 * sr) as usize;
        for start in (0..y.len() - 2000).step_by(step) {
            for (i, v) in y[start..start + 2000].iter_mut().enumerate() {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let noise = (seed >> 16) as f32 / 32768.0 - 1.0;
                *v = noise * libm::expf(-(i as f32) / 300.0) * 0.5;
            }
        }
        let card = crate::analyze(y, None, None);
        assert!(card.feature("percussiveness").unwrap() >= DRUMS_ONLY);
        assert!(card.core.key.is_none());
        assert!(matches!(card.extras.get("core.key_skipped"), Some(Json::Str(s)) if s == "drums only"));
    }

    #[test]
    fn a_tight_one_bar_loop_gets_its_exact_tempo_and_starts_on_the_downbeat() {
        let sr = crate::SR as f64;
        let period = 60.0 / 124.0;
        let mut y = vec![0.0f32; libm::round(4.0 * period * sr) as usize];
        for k in 0..4 {
            let start = libm::round(k as f64 * period * sr) as usize;
            for i in 0..(0.06 * sr) as usize {
                let t = i as f64 / sr;
                let gain = if k == 0 { 1.0 } else { 0.6 };
                y[start + i] += (gain * libm::exp(-t / 0.01) * libm::sin(2.0 * std::f64::consts::PI * 70.0 * t)) as f32;
            }
        }
        let card = crate::analyze(y, None, None);
        assert_eq!(card.core.bpm, Some(124.0));
        assert_eq!(card.core.beat_times, vec![0.0, 0.484, 0.968, 1.452]);
        assert_eq!(card.core.downbeat_times, vec![0.0]);
        assert!(matches!(card.extras.get("core.loop_bars"), Some(Json::Num(b)) if *b == 1.0));
    }

    #[test]
    fn refine_period_finds_the_pulse_a_slipped_count_misses() {
        // Kicks every 20.5 frames (126.05 BPM at 43.07 fps) and a period 1.6% slow, as a beat count that lost
        // four beats in 250 gives.
        let true_period = 20.5;
        let mut onset = vec![0.0f32; 5200];
        let mut t = 3.0;
        while (t as usize) < onset.len() {
            onset[libm::round(t) as usize] = 1.0;
            t += true_period;
        }
        let got = refine_period(&onset, true_period * 1.016);
        assert!((got - true_period).abs() < 0.01, "{got}");
        // Already right: stays put; a flat envelope: unchanged; never further than REFINE_SPAN away.
        assert!((refine_period(&onset, true_period) - true_period).abs() < 0.01);
        assert_eq!(refine_period(&vec![0.5f32; 5200], 21.0), 21.0);
        assert!((refine_period(&onset, 25.0) / 25.0 - 1.0).abs() <= REFINE_SPAN + 1e-9);
    }

    /// An onset envelope with a kick every `period` frames from frame 3, `n` frames long.
    fn kicks(period: f64, n: usize) -> Vec<f32> {
        let mut onset = vec![0.01f32; n];
        let mut t = 3.0;
        while (libm::round(t) as usize) < n {
            onset[libm::round(t) as usize] = 1.0;
            t += period;
        }
        onset
    }

    #[test]
    fn one_phase_undoes_a_stretch_on_the_off_beat() {
        // 120 BPM (21.533 frames a beat): the tracker drifts onto the off-beat over 8 beats at beat 100, stays
        // there for 80 beats, then drifts back. (When most beats are on the off-beat, this picks the off-beat and
        // `align_to_kick` moves the grid onto the kick.)
        let p = 21.533;
        let onset = kicks(p, 6000);
        let frames: Vec<f64> = (0..275)
            .map(|k| {
                let k = k as f64;
                let shift = ((k - 100.0) / 8.0).clamp(0.0, 1.0) - ((k - 180.0) / 8.0).clamp(0.0, 1.0);
                libm::round(3.0 + p * (k + 0.5 * shift))
            })
            .collect();
        assert!(!is_uniform(&regularize(&frames, 6000)));
        let even = one_phase(&frames, &onset, 6000, false).expect("one phase");
        assert!(is_uniform(&even));
        for f in &even {
            let off = ((f - 3.0) / p).rem_euclid(1.0);
            assert!(off.min(1.0 - off) < 0.02, "beat at {f} is {off} of a beat off");
        }
    }

    #[test]
    fn one_phase_leaves_a_real_tempo_change_alone() {
        // 120 BPM for 120 beats, then 126 BPM: the beats wander off both phases of any one tempo.
        let onset = kicks(21.533, 6000);
        let mut frames = Vec::new();
        let mut t = 3.0;
        for k in 0..250 {
            frames.push(libm::round(t));
            t += if k < 120 { 21.533 } else { 20.508 };
        }
        assert_eq!(one_phase(&frames, &onset, 6000, false), None);
        // GridMode::Constant lays one grid over it anyway.
        assert!(is_uniform(&one_phase(&frames, &onset, 6000, true).expect("constant")));
    }

    #[test]
    fn respace_keeps_the_middle_beat_and_spans_the_track() {
        let frames: Vec<f64> = (0..100).map(|i| 5.0 + 21.0 * i as f64).collect();
        let grid = respace(&frames, 20.9, 2100);
        assert!(is_uniform(&frames) && is_uniform(&grid));
        assert!(grid.iter().any(|&f| (f - frames[50]).abs() < 1e-9));
        assert!(grid[0] >= 0.0 && grid[0] < 20.9 && *grid.last().unwrap() <= 2099.0);
        assert!(!is_uniform(&[0.0, 21.0, 42.0, 64.0, 85.0, 106.0, 127.0, 148.0, 169.0]));
    }

    #[test]
    fn swing_measures_the_offbeat_position() {
        let beat = 24; // frames per beat
        let beats: Vec<usize> = (0..40).map(|i| i * beat).collect();
        for (sixteenth, expected) in [(6, 50.0), (8, 66.7)] {
            // 25% vs 33% of the beat
            let mut env = vec![0.0f32; beat * 41];
            for &b in &beats {
                env[b] = 1.0;
                env[b + sixteenth] = 0.8;
            }
            let (percent, conf) = swing(&env, &beats);
            assert!((percent - expected).abs() <= 2.0, "{percent} vs {expected}");
            assert!(conf > 0.8);
        }
    }

    #[test]
    fn beat_period_reads_between_whole_frames() {
        // ~118.8 BPM at 43.07 frames/s is 21.75 frames a beat: the tracker's whole-frame beats go 22, 22, 22, 21,
        // so the median gap says 22 (117.45 BPM)
        let beats: Vec<f64> = (0..200).map(|i| round_half_even(i as f64 * 21.75)).collect();
        assert_eq!(median(&diffs(&beats)), 22.0);
        assert!((beat_period(&beats) - 21.75).abs() < 0.01, "{}", beat_period(&beats));
        // a missed beat (a double gap) doesn't stretch the period
        let mut missed = beats.clone();
        missed.remove(100);
        assert!((beat_period(&missed) - 21.75).abs() < 0.01, "{}", beat_period(&missed));
        // too few beats: the median gap
        assert_eq!(beat_period(&beats[..5]), 22.0);
    }

    /// A grid at 87 BPM (30 frames a beat) and mid-drum hits at the given half beats of each two-beat cycle.
    fn half_time_grid(hits: &[(usize, f32)]) -> (Vec<f64>, Vec<f32>) {
        let beat = 30;
        let beats: Vec<f64> = (0..40).map(|i| (i * beat) as f64).collect();
        let mut mid = vec![0.01f32; beat * 41];
        for cycle in 0..20 {
            for &(half, level) in hits {
                mid[cycle * 2 * beat + half * beat / 2] = level;
            }
        }
        (beats, mid)
    }

    #[test]
    fn fast_backbeat_tells_drum_and_bass_from_a_slow_backbeat() {
        // drum & bass at half tempo: the snare between every pair of slow beats
        let (beats, mid) = half_time_grid(&[(1, 1.0), (3, 0.9)]);
        let (balance, contrast) = fast_backbeat(&beats, &mid);
        assert!(balance >= BACKBEAT_BALANCE && contrast >= BACKBEAT_CONTRAST, "{balance} {contrast}");
        // the same with the beats on the snares
        let (beats, mid) = half_time_grid(&[(0, 1.0), (2, 1.0)]);
        let (balance, contrast) = fast_backbeat(&beats, &mid);
        assert!(balance >= BACKBEAT_BALANCE && contrast >= BACKBEAT_CONTRAST, "{balance} {contrast}");
        // a real 87 BPM backbeat: the snare on every other beat, a little kick leak on the others
        let (beats, mid) = half_time_grid(&[(0, 0.2), (2, 1.0)]);
        let (balance, _) = fast_backbeat(&beats, &mid);
        assert!(balance < BACKBEAT_BALANCE, "{balance}");
        // snare on every half beat (busy percussion): no pair stands out
        let (beats, mid) = half_time_grid(&[(0, 1.0), (1, 1.0), (2, 1.0), (3, 1.0)]);
        let (_, contrast) = fast_backbeat(&beats, &mid);
        assert!(contrast < BACKBEAT_CONTRAST, "{contrast}");
    }

    #[test]
    fn doubles_only_into_the_drum_and_bass_range() {
        let frames: Vec<f64> = (0..20).map(|i| (i * 30) as f64).collect();
        let yes = |_: &[f64]| (1.0, 5.0);
        let (bpm, doubled) = double_for_fast_backbeat(86.0, frames.clone(), &yes);
        assert_eq!(bpm, 172.0);
        assert_eq!(doubled.len(), 2 * frames.len() - 1);
        assert_eq!(doubled[1], 15.0);
        // 2 x 78 = 156 and 2 x 92 = 184 are outside 160..180
        for slow in [78.0, 92.0] {
            assert_eq!(double_for_fast_backbeat(slow, frames.clone(), &yes).0, slow);
        }
        let no = |_: &[f64]| (0.5, 5.0);
        assert_eq!(double_for_fast_backbeat(86.0, frames, &no).0, 86.0);
    }
}

#[cfg(test)]
mod character_tests {
    use super::super::{run_only, Ctx};
    use core::f64::consts::PI;

    const SR: f64 = crate::SR as f64;

    /// The core stage's features for `y`, by name.
    fn features(y: Vec<f32>) -> Vec<(String, f64)> {
        let mut ctx = Ctx::with_bass(y, None, false);
        run_only(&mut ctx, &["core"]).features
    }

    fn feature(fs: &[(String, f64)], name: &str) -> f64 {
        fs.iter().find(|(k, _)| k == name).unwrap_or_else(|| panic!("no {name}")).1
    }

    /// `seconds` of audio from a function of the time in seconds.
    fn signal(seconds: f64, f: impl Fn(f64) -> f64) -> Vec<f32> {
        (0..(seconds * SR) as usize).map(|i| f(i as f64 / SR) as f32).collect()
    }

    /// Uniform white noise in -1..1 from a fixed linear congruential generator.
    fn noise(n: usize, seed: u64) -> Vec<f64> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
            })
            .collect()
    }

    /// A sine whose frequency follows `freq(t)`, phase accumulated sample by sample.
    fn tone(seconds: f64, amp: impl Fn(f64) -> f64, freq: impl Fn(f64) -> f64) -> Vec<f32> {
        let mut phase = 0.0f64;
        (0..(seconds * SR) as usize)
            .map(|i| {
                let t = i as f64 / SR;
                phase += 2.0 * PI * freq(t) / SR;
                (amp(t) * libm::sin(phase)) as f32
            })
            .collect()
    }

    fn sine() -> Vec<f32> {
        tone(6.0, |_| 0.5, |_| 440.0)
    }

    fn white() -> Vec<f32> {
        noise((6.0 * SR) as usize, 7).into_iter().map(|v| (0.3 * v) as f32).collect()
    }

    fn clicks() -> Vec<f32> {
        (0..(6.0 * SR) as usize).map(|i| if i.is_multiple_of(SR as usize / 4) { 0.9 } else { 0.0 }).collect()
    }

    /// A chord swelling in and out over two seconds, three times.
    fn swell() -> Vec<f32> {
        let a = |t: f64| 0.3 * libm::sin(PI * t / 2.0).powi(2);
        signal(6.0, |t| {
            a(t) * (libm::sin(2.0 * PI * 220.0 * t) + libm::sin(2.0 * PI * 277.2 * t) + libm::sin(2.0 * PI * 329.6 * t))
        })
    }

    fn chord() -> Vec<f32> {
        signal(6.0, |t| {
            0.2 * (libm::sin(2.0 * PI * 261.6 * t) + libm::sin(2.0 * PI * 329.6 * t) + libm::sin(2.0 * PI * 392.0 * t))
        })
    }

    /// A tone gliding an octave either side of 440 Hz and back every two seconds.
    fn glide() -> Vec<f32> {
        tone(6.0, |_| 0.5, |t| 440.0 * libm::exp2(libm::sin(PI * t)))
    }

    /// 440 Hz with a 6 Hz vibrato of a quarter tone either way.
    fn vibrato() -> Vec<f32> {
        tone(6.0, |_| 0.5, |t| 440.0 * libm::exp2(0.5 / 12.0 * libm::sin(2.0 * PI * 6.0 * t)))
    }

    fn fade_in() -> Vec<f32> {
        let n = noise((6.0 * SR) as usize, 11);
        signal(6.0, |t| 0.5 * t / 6.0 * n[(t * SR) as usize])
    }

    /// A new random three-note chord every 150 ms, each note anywhere over three octaves: dense, changing
    /// material.
    fn busy() -> Vec<f32> {
        let notes = noise(512, 5);
        signal(6.0, |t| {
            let i = (t / 0.15) as usize;
            let f = |j: usize| 110.0 * libm::exp2(1.5 * (notes[j % 512] + 1.0));
            (0..3).map(|j| 0.2 * libm::sin(2.0 * PI * f(3 * i + j) * t)).sum()
        })
    }

    /// A kick (a falling 150-50 Hz sweep, 80 ms decay) every half second under a loud held chord.
    fn kicks_under_pad() -> Vec<f32> {
        signal(8.0, |t| {
            let since = t % 0.5;
            let pad = 0.25
                * (libm::sin(2.0 * PI * 220.0 * t) + libm::sin(2.0 * PI * 277.2 * t) + libm::sin(2.0 * PI * 329.6 * t));
            let sweep = 50.0 + 100.0 * libm::exp(-since / 0.02);
            pad + 0.6 * libm::exp(-since / 0.08) * libm::sin(2.0 * PI * sweep * since)
        })
    }

    const NAMES: [&str; 11] = [
        "band_sub",
        "band_bass",
        "band_lowmid",
        "band_mid",
        "band_high",
        "tonality",
        "noise",
        "complexity",
        "attack",
        "pitch_stability",
        "temporal_centroid",
    ];

    /// Every new feature is on the card, 0..1, rounded to 3 decimals.
    fn check(fs: &[(String, f64)]) {
        for name in NAMES {
            let v = feature(fs, name);
            assert!((0.0..=1.0).contains(&v), "{name} {v}");
            assert_eq!(v, crate::np::round_dec(v, 3), "{name} {v}");
        }
    }

    #[test]
    fn bands_follow_the_frequency_not_the_level() {
        let sub = features(tone(4.0, |_| 0.5, |_| 40.0));
        check(&sub);
        assert!(feature(&sub, "band_sub") > 0.95);
        for name in ["band_lowmid", "band_mid", "band_high"] {
            assert!(feature(&sub, name) < 0.05, "{name}");
        }
        let (loud, quiet) = (features(sine()), features(tone(6.0, |_| 0.02, |_| 440.0)));
        assert!(feature(&loud, "band_lowmid") > 0.95 && feature(&loud, "band_sub") < 0.05);
        for name in &NAMES[..5] {
            assert!((feature(&loud, name) - feature(&quiet, name)).abs() <= 0.002, "{name}");
        }
        // White noise: each band's share is its width over 11,005 Hz. The sub band (40 Hz) is 24 dB under the rest,
        // 18 dB under its reference: 0. The mid band (3,000 Hz) is 4.3 dB under the rest, 5.7 dB over its
        // reference: 0.69. The high band holds 64%: 1.
        let w = features(white());
        let b: Vec<f64> = NAMES[..5].iter().map(|n| feature(&w, n)).collect();
        assert!(b.windows(2).all(|p| p[0] < p[1]), "{b:?}");
        assert!(b[0] == 0.0 && (b[3] - 0.69).abs() < 0.02 && b[4] == 1.0, "{b:?}");
    }

    #[test]
    fn bands_score_against_the_rest_of_the_spectrum() {
        use crate::features::{character_scores, CharacterRaw};
        let score = |share: [f64; 5]| {
            let s = character_scores(&CharacterRaw { band_share: share, ..Default::default() });
            s[..5].iter().map(|(_, v)| *v).collect::<Vec<f64>>()
        };
        // The share at which a band's power is `db` against the rest.
        let at = |db: f64| 1.0 / (1.0 + libm::pow(10.0, -db / 10.0));
        // At its reference level a band scores 0.5, 15 dB either side 0 and 1.
        let refs = [-6.0, -4.0, -8.0, -10.0, -16.0];
        for (i, r) in refs.iter().enumerate() {
            for (offset, want) in [(0.0, 0.5), (-15.0, 0.0), (15.0, 1.0), (7.5, 0.75)] {
                let mut share = [0.0; 5];
                share[i] = at(r + offset);
                assert!((score(share)[i] - want).abs() < 1e-9, "{i} {offset}");
            }
        }
        // No power at all is 0; all of it is 1.
        assert_eq!(score([0.0, 0.0, 0.0, 0.0, 1.0]), vec![0.0, 0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn partial_bins_count_by_their_overlap() {
        let df = SR / 2048.0;
        // Every bin from 20 Hz to Nyquist is shared out exactly once across the five bands.
        for k in 3..1024 {
            let sum: f64 = crate::features::BANDS
                .iter()
                .map(|(_, lo, hi)| crate::features::bin_weight(k, df, *lo, hi.min(SR / 2.0)))
                .sum();
            assert!((sum - 1.0).abs() < 1e-12, "{k} {sum}");
        }
        let sub: f64 = (0..1025).map(|k| crate::features::bin_weight(k, df, 20.0, 60.0)).sum();
        assert!((sub - 40.0 / df).abs() < 1e-12, "{sub}");
    }

    #[test]
    fn noise_squares_the_flatness_scale() {
        use crate::features::{character_scores, CharacterRaw};
        let noise = |db: f64| {
            let s = character_scores(&CharacterRaw { flatness_db: db, ..Default::default() });
            s.iter().find(|(k, _)| *k == "noise").unwrap().1
        };
        for (db, want) in [(0.0, 1.0), (-30.0, 0.25), (-20.0, 4.0 / 9.0), (-60.0, 0.0), (-80.0, 0.0)] {
            assert!((noise(db) - want).abs() < 1e-12, "{db}");
        }
    }

    #[test]
    fn tonality_and_noise() {
        let (s, c, w, k) = (features(sine()), features(chord()), features(white()), features(clicks()));
        for fs in [&s, &c, &w, &k] {
            check(fs);
        }
        assert!(feature(&s, "tonality") > 0.95 && feature(&c, "tonality") > 0.9);
        assert!(feature(&w, "tonality") < 0.05 && feature(&k, "tonality") < 0.05);
        assert!(feature(&w, "noise") > 0.8 && feature(&k, "noise") > 0.8);
        assert!(feature(&s, "noise") < 0.1 && feature(&c, "noise") < 0.1);
    }

    #[test]
    fn complexity_rises_with_change() {
        // A held synthetic chord and steady noise sit at the low end of real music (about 0.15), not at 0: the
        // quiet bands between the partials still flicker from frame to frame.
        let (c, g, b) = (features(chord()), features(glide()), features(busy()));
        assert!(feature(&c, "complexity") < 0.2, "{}", feature(&c, "complexity"));
        assert!(feature(&features(white()), "complexity") < 0.2);
        assert!(feature(&g, "complexity") > feature(&c, "complexity") + 0.3);
        assert!(feature(&b, "complexity") > 0.9, "{}", feature(&b, "complexity"));
    }

    #[test]
    fn attack_is_fast_for_clicks_and_slow_for_swells() {
        assert!(feature(&features(clicks()), "attack") > 0.9);
        // Kicks under a loud held chord: the whole mix rises by little at each kick, its percussive part sharply.
        let v = feature(&features(kicks_under_pad()), "attack");
        assert!(v > 0.6, "{v}");
        for (name, y) in [("swell", swell()), ("fade in", fade_in()), ("white", white()), ("sine", sine())] {
            let v = feature(&features(y), "attack");
            assert!(v < 0.1, "{name} {v}");
        }
    }

    #[test]
    fn pitch_stability_drops_for_glides_and_vibrato() {
        assert!(feature(&features(sine()), "pitch_stability") > 0.95);
        assert!(feature(&features(chord()), "pitch_stability") > 0.95);
        assert!(feature(&features(vibrato()), "pitch_stability") < 0.5);
        assert!(feature(&features(glide()), "pitch_stability") < 0.3);
        // No tonal frames at all.
        assert_eq!(feature(&features(white()), "pitch_stability"), 0.0);
    }

    #[test]
    fn temporal_centroid_finds_where_the_loudness_sits() {
        assert!((feature(&features(sine()), "temporal_centroid") - 0.5).abs() < 0.01);
        // Power rising as t squared puts its centre at three quarters.
        let v = feature(&features(fade_in()), "temporal_centroid");
        assert!((v - 0.75).abs() < 0.02, "{v}");
    }

    #[test]
    fn short_and_silent_audio() {
        // Silence writes no features, as before; short audio writes all of them, in range.
        assert!(features(vec![0.0; 22050]).iter().all(|(k, _)| !NAMES.contains(&k.as_str())));
        for n in [1, 100, 2048, 11025] {
            let y: Vec<f32> = sine().into_iter().take(n).collect();
            check(&features(y));
        }
        let raw = crate::features::character_raw(
            &[],
            SR,
            &crate::features::Matrix { rows: 0, cols: 0, data: vec![] },
            &[],
            &[],
            &[],
            0,
        );
        assert!(crate::features::character_scores(&raw).iter().all(|(_, v)| *v == 0.0));
    }

    #[test]
    fn a_track_that_changes_tempo_has_a_marker_and_beats_that_follow() {
        // A kick, a softer off-beat and hats at 120 for 24 bars, then at 132 for 32.
        let sr = crate::SR as f64;
        let change = 24.0 * 4.0 * 0.5;
        let end = change + 32.0 * 4.0 * 60.0 / 132.0;
        let mut y = vec![0.0f32; (end * sr) as usize];
        let mut hit = |at: f64, hz: f64, decay: f64, gain: f64| {
            let start = libm::round(at * sr) as usize;
            for i in 0..((0.08 * sr) as usize).min(y.len().saturating_sub(start)) {
                let t = i as f64 / sr;
                y[start + i] += (gain * libm::exp(-t / decay) * libm::sin(2.0 * std::f64::consts::PI * hz * t)) as f32;
            }
        };
        for (from, bars, period) in [(0.0, 24, 0.5), (change, 32, 60.0 / 132.0)] {
            for k in 0..4 * bars {
                let t = from + k as f64 * period;
                hit(t, 60.0, 0.02, 0.8);
                hit(t + 0.5 * period, 6000.0, 0.008, 0.2);
                hit(t + 0.75 * period, 8000.0, 0.004, 0.1);
            }
        }
        let card = crate::analyze(y, None, None);
        let profile = card.tempo_profile.as_ref().unwrap();
        let grid = card.grid.as_ref().unwrap();
        assert_eq!((profile.kind, grid.anchors.len()), ("switch", 2), "{grid:?}");
        assert!((grid.anchors[1].time - change).abs() < 0.02, "{grid:?}");
        assert!((grid.anchors[0].bpm - 120.0).abs() < 0.1 && (grid.anchors[1].bpm - 132.0).abs() < 0.1, "{grid:?}");
        assert!((profile.changes[0].at_s - change).abs() < 0.1);
        // The card's tempo is one of the two, and its beats follow both.
        let bpm = card.core.bpm.unwrap();
        assert!((bpm - 120.0).abs() < 0.2 || (bpm - 132.0).abs() < 0.2, "{bpm}");
        for (from, to, period) in [(1.0, change - 1.0, 0.5), (change + 1.0, end - 1.0, 60.0 / 132.0)] {
            let start = if from < change { 0.0 } else { change };
            for t in card.core.beat_times.iter().filter(|&&t| t > from && t < to) {
                let beats = (t - start) / period;
                assert!((beats - libm::round(beats)).abs() * period < 0.03, "a beat at {t}");
            }
        }
    }
}
