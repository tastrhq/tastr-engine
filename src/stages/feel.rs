//! Feel words: how a track moves, how fast it feels, how much energy it has and whether its loudness
//! stays even (docs/feel.md). Rules over numbers the core and sections stages already measured, plus the accent
//! pattern of the beat grid read from the onset envelope. Written to `extras["tags.feel"]`, apart from the vibe
//! tags in `card.tags`.

use super::{Ctx, HOP};
use crate::card::Card;
use crate::json::Json;
use crate::np::{clip, mean, percentile, round_dec};

/// A movement word shows from this score up, like a vibe tag.
pub const MIN_MOVEMENT: f64 = 0.2;

/// Felt tempo edges in BPM: slower than the first reads slow, faster than the second reads fast.
const SLOW_BELOW: f64 = 90.0;
const FAST_FROM: f64 = 125.0;
/// Energy level edges (the card's `energy`, 0..1).
const LOW_BELOW: f64 = 0.4;
const HIGH_FROM: f64 = 0.62;
/// A track whose third beat hits this many times harder than its second and fourth is in half time.
const HALF_TIME_RATIO: f64 = 1.17;
/// Half time is only read on tracks at least this fast: a slower track's backbeat is its own tempo.
const HALF_TIME_MIN_BPM: f64 = 110.0;
/// Fewer beats than this and the accent pattern isn't read.
const MIN_BEATS: usize = 16;

/// 0 at `lo` and below, 1 at `hi` and above, a straight line between.
fn ramp(x: f64, lo: f64, hi: f64) -> f64 {
    clip((x - lo) / (hi - lo), 0.0, 1.0)
}

/// The mean of the parts, pulled down by the weakest: a word needs all its signs, and one missing sign (a part
/// at 0) rules it out.
fn blend(parts: &[f64]) -> f64 {
    let min = parts.iter().cloned().fold(f64::INFINITY, f64::min);
    mean(parts) * min.sqrt()
}

/// How hard the beats of the grid hit, from the onset envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct Accents {
    /// Mean onset strength on each beat of the bar, against the mean over all beats (1 = average).
    pub bar: Vec<f64>,
    /// Mean onset strength halfway between beats, against the mean on the beats.
    pub offbeat: f64,
}

/// The envelope's peak within two frames of a time.
fn peak_near(onset: &[f32], t: f64, sr: f64) -> Option<f64> {
    let c = (t * sr / HOP as f64).round();
    if c < 0.0 {
        return None;
    }
    let c = c as usize;
    if c >= onset.len() {
        return None;
    }
    let (lo, hi) = (c.saturating_sub(2), (c + 3).min(onset.len()));
    Some(onset[lo..hi].iter().cloned().fold(0.0f32, f32::max) as f64)
}

/// The accent pattern: the beats counted off in bars of `per_bar` from the first beat found. Which beat is the
/// downbeat doesn't matter to what is read from it (the grid's downbeat often sits on the snare), so the bar here
/// may start on any beat. None when the grid is too short or the envelope is silent.
pub fn accents(onset: &[f32], beats: &[f64], per_bar: usize, sr: f64) -> Option<Accents> {
    if per_bar < 2 || beats.len() < MIN_BEATS {
        return None;
    }
    let (mut sums, mut counts) = (vec![0.0f64; per_bar], vec![0usize; per_bar]);
    let (mut mid_sum, mut mid_n) = (0.0f64, 0usize);
    for (i, &t) in beats.iter().enumerate() {
        let Some(p) = peak_near(onset, t, sr) else { continue };
        let pos = i % per_bar;
        sums[pos] += p;
        counts[pos] += 1;
        if let Some(&next) = beats.get(i + 1) {
            if (next - t) * sr / HOP as f64 >= 8.0 {
                if let Some(m) = peak_near(onset, 0.5 * (t + next), sr) {
                    mid_sum += m;
                    mid_n += 1;
                }
            }
        }
    }
    if counts.contains(&0) || mid_n == 0 {
        return None;
    }
    let pos_mean: Vec<f64> = sums.iter().zip(&counts).map(|(s, &c)| s / c as f64).collect();
    let all = mean(&pos_mean);
    if all <= 1e-9 {
        return None;
    }
    Some(Accents { bar: pos_mean.iter().map(|m| m / all).collect(), offbeat: (mid_sum / mid_n as f64) / all })
}

/// The percussive mel bands from 150 Hz to 4 kHz (above the kick, under the hats), as the mean rise in dB from one
/// frame to the next: the snare and clap band, one value per frame.
fn snare_flux(ctx: &Ctx) -> Vec<f32> {
    let m = &ctx.mel_perc;
    let rows: Vec<usize> = (0..m.rows).filter(|&r| (150.0..4000.0).contains(&ctx.mel_perc_freqs[r])).collect();
    if rows.is_empty() {
        return vec![0.0; m.cols];
    }
    let mut db = Vec::with_capacity(rows.len() * m.cols);
    for &r in &rows {
        db.extend(crate::features::power_to_db(m.row(r), 1.0, Some(60.0)));
    }
    (0..m.cols)
        .map(|t| {
            let mut acc = 0.0f64;
            for k in 0..rows.len() {
                let prev = db[k * m.cols + t.saturating_sub(1)];
                acc += 0.0f32.max(db[k * m.cols + t] - prev) as f64;
            }
            (acc / rows.len() as f64) as f32
        })
        .collect()
}

/// How far the loudness of the track's 2-second stretches spreads, in dB (10th to 90th percentile). None for
/// fewer than six stretches.
fn loud_spread(rms: &[f32], sr: f64) -> Option<f64> {
    let win = (2.0 * sr / HOP as f64).round() as usize;
    if win == 0 {
        return None;
    }
    let levels: Vec<f64> = rms
        .chunks_exact(win)
        .map(|c| c.iter().map(|&v| 20.0 * libm::log10(v.max(1e-5) as f64)).sum::<f64>() / win as f64)
        .collect();
    (levels.len() >= 6).then(|| percentile(&levels, 90.0) - percentile(&levels, 10.0))
}

/// How much harder the strongest beat of the bar hits than the beat opposite it and the two between. In a
/// backbeat the snare falls on two beats opposite each other, so the ratio stays near 1; in half time the snare
/// has a beat to itself, and the ratio is high. Which beat it is doesn't matter.
fn half_time_ratio(a: &Accents) -> Option<f64> {
    if a.bar.len() != 4 {
        return None;
    }
    let top = (0..4).fold(0, |best, i| if a.bar[i] > a.bar[best] { i } else { best });
    let opposite = a.bar[(top + 2) % 4];
    let between = 0.5 * (a.bar[(top + 1) % 4] + a.bar[(top + 3) % 4]);
    Some(a.bar[top] / opposite.max(between).max(1e-6))
}

/// The numbers the feel rules read.
struct Inputs {
    bpm: f64,
    per_bar: i64,
    energy: Option<f64>,
    pulse: Option<f64>,
    stability: Option<f64>,
    low: Option<f64>,
    perc: Option<f64>,
    dance: Option<f64>,
    tonality: Option<f64>,
    attack: Option<f64>,
    /// Spread (10th to 90th percentile) of the loudness of 2-second stretches, in dB.
    loud_spread: Option<f64>,
    onset_rate: Option<f64>,
    swing_pct: Option<f64>,
    swing_conf: Option<f64>,
    contrast: Option<f64>,
    accents: Option<Accents>,
    /// The same read over the mid band's envelope, where the snare sits: the backbeat shows here.
    snare: Option<Accents>,
}

impl Inputs {
    fn of(ctx: &Ctx, card: &Card) -> Option<Inputs> {
        let bpm = card.core.bpm?;
        let f = |k: &str| card.feature(k);
        let per_bar = card.core.beats_per_bar;
        let read = |env: &[f32]| {
            if per_bar >= 2 {
                accents(env, &card.core.beat_times, per_bar as usize, ctx.sr)
            } else {
                None
            }
        };
        Some(Inputs {
            bpm,
            per_bar,
            energy: card.core.energy,
            pulse: f("pulse_clarity"),
            stability: f("tempo_stability"),
            low: f("low_end"),
            perc: f("percussiveness"),
            dance: f("danceability"),
            tonality: f("tonality"),
            attack: f("attack"),
            loud_spread: loud_spread(&ctx.rms, ctx.sr),
            onset_rate: f("onset_rate"),
            swing_pct: f("swing_percent"),
            swing_conf: f("swing_confidence"),
            contrast: f("section_contrast"),
            accents: read(&ctx.onset),
            snare: read(&snare_flux(ctx)),
        })
    }

    fn half_time(&self) -> Option<f64> {
        let r = half_time_ratio(self.snare.as_ref()?)?;
        (self.per_bar == 4 && self.bpm >= HALF_TIME_MIN_BPM).then_some(r)
    }

    fn is_half_time(&self) -> bool {
        self.half_time().is_some_and(|r| r >= HALF_TIME_RATIO)
    }

    /// The tempo a listener taps: half the BPM in half time.
    fn felt_bpm(&self) -> f64 {
        if self.is_half_time() {
            self.bpm / 2.0
        } else {
            self.bpm
        }
    }

    /// How far the off-beat 8ths swing late, 0 (straight) to 1 (a triplet feel), counting only a confident read.
    fn swing_amount(&self) -> f64 {
        match (self.swing_pct, self.swing_conf) {
            (Some(p), Some(c)) if c > 0.3 => ramp(p, 52.0, 62.0),
            _ => 0.0,
        }
    }

    /// Off-beat 8ths against the beats, 0 (none) to 1 (as strong as the beats).
    fn offbeat(&self) -> Option<f64> {
        self.accents.as_ref().map(|a| clip(a.offbeat, 0.0, 1.0))
    }
}

/// Each movement word's score; a word whose numbers aren't on the card isn't scored.
fn movement(v: &Inputs) -> Vec<(&'static str, f64)> {
    let mut out: Vec<(&'static str, f64)> = Vec::new();
    let felt = v.felt_bpm();
    let (Some(pulse), Some(stab)) = (v.pulse, v.stability) else { return out };
    let energy = v.energy.unwrap_or(0.5);
    let straight = 1.0 - v.swing_amount();
    let off = v.offbeat();

    // driving: a clear, steady, forward-pushing pulse at a fast felt tempo and high energy
    out.push((
        "driving",
        blend(&[ramp(pulse, 0.6, 0.9), ramp(stab, 0.8, 0.95), ramp(energy, 0.45, 0.75), ramp(v.bpm, 105.0, 135.0)])
            * (0.6 + 0.4 * straight),
    ));
    // stomping: heavy beats, little between them, a low end, at a walking to mid tempo
    if let (Some(low), Some(perc)) = (v.low, v.perc) {
        let between = off.map_or(0.5, |o| 1.0 - ramp(o, 0.4, 0.9));
        let pace = ramp(felt, 50.0, 70.0) * (1.0 - ramp(felt, 125.0, 150.0));
        let base = blend(&[ramp(low, 0.3, 0.55), ramp(pulse, 0.6, 0.9), ramp(perc, 0.3, 0.6), between, pace]);
        // half time lifts a word that is already there; it never makes one
        out.push(("stomping", if v.is_half_time() { base * 1.15 } else { base }));
    }
    // bouncy: lively off-beats or a swung beat, danceable, at an easy mid tempo
    if let Some(dance) = v.dance {
        let lift = off.map_or(v.swing_amount(), |o| ramp(o, 0.4, 0.9).max(v.swing_amount()));
        let pace = ramp(v.bpm, 75.0, 95.0) * (1.0 - ramp(v.bpm, 130.0, 160.0));
        out.push(("bouncy", blend(&[lift, ramp(dance, 0.5, 0.8), ramp(energy, 0.35, 0.65), pace])));
    }
    // groovy: a clear pulse with a pocket (swing or off-beat play) and a bass to sit on
    if let Some(low) = v.low {
        let pocket = off.map_or(v.swing_amount(), |o| ramp(o, 0.4, 0.8).max(v.swing_amount()));
        out.push(("groovy", blend(&[ramp(pulse, 0.5, 0.8), ramp(stab, 0.8, 0.93), pocket, ramp(low, 0.2, 0.4)])));
    }
    // robotic: machine steady, dead straight, almost no spread in how loud it gets
    if let (Some(conf), Some(pct)) = (v.swing_conf, v.swing_pct) {
        let drift = (pct - 50.0).abs();
        let level = v.loud_spread.map_or(0.5, |d| 1.0 - ramp(d, 2.0, 6.0));
        out.push((
            "robotic",
            blend(&[
                ramp(stab, 0.93, 0.99),
                ramp(pulse, 0.8, 0.97),
                1.0 - ramp(drift, 0.5, 2.5),
                ramp(conf, 0.4, 0.8),
                level,
            ]),
        ));
    }
    // flowing: soft attacks, no hard pulse, few onsets, tonal
    if let (Some(perc), Some(attack)) = (v.perc, v.attack) {
        let tonal = v.tonality.map_or(0.5, |t| ramp(t, 0.35, 0.65));
        let sparse = v.onset_rate.map_or(0.5, |r| 1.0 - ramp(r, 2.0, 5.0));
        out.push((
            "flowing",
            blend(&[
                1.0 - ramp(perc, 0.25, 0.5),
                1.0 - ramp(pulse, 0.35, 0.7),
                1.0 - ramp(attack, 0.4, 0.7),
                tonal,
                sparse,
            ]),
        ));
    }
    out
}

/// One word out of three by where a value falls against two edges; the score runs from 0.5 on an edge to 1 a
/// `span` away from it.
fn pick3(x: f64, edges: (f64, f64), span: f64, words: [&str; 3]) -> (&str, f64) {
    let (word, dist) = if x < edges.0 {
        (words[0], edges.0 - x)
    } else if x >= edges.1 {
        (words[2], x - edges.1)
    } else {
        (words[1], (x - edges.0).min(edges.1 - x))
    };
    (word, 0.5 + 0.5 * ramp(dist, 0.0, span))
}

/// Whether the loudness stays even or varies over the track, from its spread in dB: the word, its score (0.5 on the
/// edge to 1) and the spread on a 0 to 1 scale. About loudness only, not swing in the beat.
fn dynamics(spread_db: f64) -> (&'static str, f64, f64) {
    let s = ramp(spread_db, 5.0, 10.0);
    if s >= 0.5 {
        ("varied", s, s)
    } else {
        ("even", 1.0 - s, s)
    }
}

/// The feel words for a card, or None when the card has no tempo to read them from.
pub fn feel(ctx: &Ctx, card: &Card) -> Option<Json> {
    let v = Inputs::of(ctx, card)?;
    let mut movement: Vec<(&str, f64)> =
        movement(&v).into_iter().map(|(w, s)| (w, round_dec(clip(s, 0.0, 1.0), 3))).filter(|(_, s)| *s > 0.0).collect();
    movement.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut out =
        Json::obj().with("movement", Json::Obj(movement.iter().map(|(w, s)| (w.to_string(), Json::Num(*s))).collect()));

    let felt = v.felt_bpm();
    let (word, score) = pick3(felt, (SLOW_BELOW, FAST_FROM), 15.0, ["slow", "medium", "fast"]);
    let mut tempo = Json::obj()
        .with("tag", word)
        .with("score", round_dec(score, 3))
        .with("felt_bpm", round_dec(felt, 2))
        .with("half_time", v.is_half_time());
    if let Some(r) = v.half_time() {
        tempo.set("half_time_ratio", round_dec(r, 3));
    }
    out.set("perceived_tempo", tempo);

    if let Some(e) = v.energy {
        let (word, score) = pick3(e, (LOW_BELOW, HIGH_FROM), 0.1, ["low", "medium", "high"]);
        out.set("energy_level", Json::obj().with("tag", word).with("score", round_dec(score, 3)));
    }

    if let Some(d) = v.loud_spread {
        let (word, score, spread) = dynamics(d);
        out.set(
            "dynamics",
            Json::obj().with("tag", word).with("score", round_dec(score, 3)).with("spread", round_dec(spread, 3)),
        );
    }
    out.set("measured", measured(&v));
    Some(out)
}

/// The raw numbers the words came from, so a word can be explained and its edges checked against listeners.
fn measured(v: &Inputs) -> Json {
    let bars = |a: &Option<Accents>| match a {
        Some(a) => Json::Arr(a.bar.iter().map(|&x| Json::Num(round_dec(x, 3))).collect()),
        None => Json::Null,
    };
    let off = |a: &Option<Accents>| a.as_ref().map_or(Json::Null, |a| Json::Num(round_dec(a.offbeat, 3)));
    Json::obj()
        .with("loud_spread_db", v.loud_spread.map(|x| round_dec(x, 2)))
        .with("section_contrast", v.contrast)
        .with("beat_accents", bars(&v.accents))
        .with("offbeat_accent", off(&v.accents))
        .with("snare_accents", bars(&v.snare))
        .with("snare_offbeat", off(&v.snare))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A grid of `bars` bars of four beats, 24 frames apart: an envelope with a hit of `strength[i % 4]` on each beat
    /// and `off` halfway between.
    fn grid(strength: [f32; 4], off: f32, bars: usize) -> (Vec<f32>, Vec<f64>, f64) {
        let sr = 22_050.0;
        let beat = 24usize; // frames
        let n = bars * 4;
        let mut env = vec![0.0f32; (n + 2) * beat];
        let mut beats = Vec::new();
        let spf = HOP as f64 / sr;
        for i in 0..n {
            env[i * beat] = strength[i % 4];
            env[i * beat + beat / 2] = off;
            beats.push(i as f64 * beat as f64 * spf);
        }
        (env, beats, sr)
    }

    fn ratio(strength: [f32; 4]) -> f64 {
        let (env, b, sr) = grid(strength, 0.1, 8);
        half_time_ratio(&accents(&env, &b, 4, sr).unwrap()).unwrap()
    }

    #[test]
    fn four_on_the_floor_is_not_half_time() {
        let (env, b, sr) = grid([1.0; 4], 0.3, 8);
        let a = accents(&env, &b, 4, sr).unwrap();
        assert!((half_time_ratio(&a).unwrap() - 1.0).abs() < 1e-9);
        assert!((a.offbeat - 0.3).abs() < 1e-6);
    }

    #[test]
    fn a_backbeat_on_two_and_four_is_not_half_time() {
        assert!(ratio([0.3, 1.0, 0.3, 1.0]) < 1.1);
        assert!(ratio([1.0, 0.3, 1.0, 0.3]) < 1.1); // the same, counted from the other beat
    }

    #[test]
    fn a_snare_alone_in_the_bar_is_half_time_whichever_beat_it_falls_on() {
        for strength in [[1.0, 0.2, 0.3, 0.2], [0.3, 0.2, 1.0, 0.2], [0.2, 1.0, 0.2, 0.3], [0.2, 0.3, 0.2, 1.0]] {
            assert!(ratio(strength) >= HALF_TIME_RATIO, "{strength:?}");
        }
    }

    #[test]
    fn short_or_silent_grids_give_no_accents() {
        let (env, b, sr) = grid([1.0; 4], 0.3, 2);
        assert!(accents(&env, &b, 4, sr).is_none());
        let (_, b, sr) = grid([1.0; 4], 0.3, 8);
        assert!(accents(&vec![0.0; 800], &b, 4, sr).is_none());
    }

    fn base() -> Inputs {
        Inputs {
            bpm: 128.0,
            per_bar: 4,
            energy: Some(0.7),
            pulse: Some(0.95),
            stability: Some(0.97),
            low: Some(0.5),
            perc: Some(0.5),
            dance: Some(0.8),
            tonality: Some(0.3),
            attack: Some(0.6),
            loud_spread: Some(2.0),
            onset_rate: Some(4.0),
            swing_pct: Some(50.0),
            swing_conf: Some(0.9),
            contrast: Some(0.1),
            accents: Some(Accents { bar: vec![1.2, 0.9, 1.0, 0.9], offbeat: 0.2 }),
            snare: Some(Accents { bar: vec![0.8, 1.2, 0.8, 1.2], offbeat: 0.2 }),
        }
    }

    fn score(v: &Inputs, word: &str) -> f64 {
        movement(v).into_iter().find(|(w, _)| *w == word).map_or(0.0, |(_, s)| s)
    }

    #[test]
    fn a_steady_fast_pulse_drives() {
        let v = base();
        assert!(score(&v, "driving") > 0.7);
        assert!(score(&v, "flowing") < 0.1);
    }

    #[test]
    fn a_swung_light_beat_bounces_and_does_not_drive_as_hard() {
        let mut v = base();
        v.bpm = 100.0;
        v.swing_pct = Some(60.0);
        v.accents = Some(Accents { bar: vec![1.1, 1.0, 1.0, 0.9], offbeat: 0.8 });
        assert!(score(&v, "bouncy") > 0.6);
        assert!(score(&v, "bouncy") > score(&v, "driving"));
        assert!(score(&v, "robotic") < 0.1);
    }

    #[test]
    fn a_dead_straight_machine_is_robotic() {
        let mut v = base();
        v.loud_spread = Some(1.0);
        v.stability = Some(0.99);
        v.pulse = Some(0.99);
        assert!(score(&v, "robotic") > 0.8);
    }

    #[test]
    fn a_soft_tonal_wash_flows() {
        let mut v = base();
        v.perc = Some(0.1);
        v.pulse = Some(0.2);
        v.attack = Some(0.1);
        v.tonality = Some(0.8);
        v.onset_rate = Some(1.0);
        v.energy = Some(0.2);
        assert!(score(&v, "flowing") > 0.8);
        assert!(score(&v, "driving") < 0.1);
    }

    #[test]
    fn a_heavy_slow_beat_stomps() {
        let mut v = base();
        v.bpm = 140.0;
        v.accents = Some(Accents { bar: vec![0.3, 0.3, 1.5, 0.3], offbeat: 0.1 });
        v.snare = v.accents.clone();
        assert!(v.is_half_time());
        assert_eq!(v.felt_bpm(), 70.0);
        assert!(score(&v, "stomping") > 0.6);
    }

    #[test]
    fn half_time_makes_a_fast_bpm_feel_slow() {
        let mut v = base();
        v.bpm = 140.0;
        v.snare = Some(Accents { bar: vec![0.3, 0.3, 1.5, 0.3], offbeat: 0.2 });
        assert_eq!(pick3(v.felt_bpm(), (SLOW_BELOW, FAST_FROM), 15.0, ["slow", "medium", "fast"]).0, "slow");
        v.snare = Some(Accents { bar: vec![1.0, 1.0, 1.0, 1.0], offbeat: 0.2 });
        assert_eq!(pick3(v.felt_bpm(), (SLOW_BELOW, FAST_FROM), 15.0, ["slow", "medium", "fast"]).0, "fast");
    }

    #[test]
    fn half_time_is_only_read_on_fast_four_four() {
        let mut v = base();
        v.snare = Some(Accents { bar: vec![0.3, 0.3, 1.5, 0.3], offbeat: 0.2 });
        v.bpm = 100.0;
        assert!(!v.is_half_time());
        v.bpm = 140.0;
        v.per_bar = 3;
        assert!(!v.is_half_time());
    }

    #[test]
    fn dynamics_reads_the_loudness_spread() {
        assert_eq!(dynamics(3.0), ("even", 1.0, 0.0));
        assert_eq!(dynamics(7.4).0, "even");
        assert_eq!(dynamics(7.5), ("varied", 0.5, 0.5));
        assert_eq!(dynamics(12.0), ("varied", 1.0, 1.0));
    }

    #[test]
    fn pick3_scores_run_from_half_on_an_edge_to_one() {
        let w = ["a", "b", "c"];
        assert_eq!(pick3(60.0, (90.0, 125.0), 15.0, w), ("a", 1.0));
        assert_eq!(pick3(89.9, (90.0, 125.0), 15.0, w).0, "a");
        assert_eq!(pick3(90.0, (90.0, 125.0), 15.0, w), ("b", 0.5));
        assert_eq!(pick3(125.0, (90.0, 125.0), 15.0, w), ("c", 0.5));
        assert_eq!(pick3(107.5, (90.0, 125.0), 15.0, w), ("b", 1.0));
    }
}
