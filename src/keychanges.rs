//! Key changes within a track: the key model's scores bar by bar, then a pass that picks one key signature per
//! stretch of bars, with a price on each change and a minimum length for each stretch.
//!
//! A key and its relative minor share a signature (one number on the Camelot wheel), so a verse in A minor and a
//! chorus in C major are one key here. A move to a neighbouring number on the wheel (C major to G major) doesn't
//! count either: it shares six of seven notes and is usually a passing colour, not a new key. Bars that are faint,
//! or drums alone, give no evidence either way. A change must win clearly on both sides, and one within
//! `SNAP_BARS` of a section start moves onto it.
//!
//! The tuning numbers below were picked on synthetic chord tracks (the unit tests) and set on the cautious side,
//! since there is no labelled key-change dataset to fit them on: a missed change costs less than a false one.

use crate::features::Matrix;
use crate::music;
use crate::np::{percentile, round_dec};

/// The shortest stretch that can hold a key, in bars.
pub const MIN_BARS: usize = 8;
/// The price of one change, in nats of the key model's log probability: about what four bars that favour the new
/// key four to one add up to (4 x ln 4 = 5.5).
const CHANGE_COST: f64 = 6.0;
/// Each side of a change must favour its own key over the other's by at least this much, as the mean difference of
/// the two signatures' probabilities over its voiced bars. Lower lets narrow wins through.
const MIN_MARGIN: f64 = 0.25;
/// Each side of a change needs at least this many voiced bars (not faint, not drums alone).
const MIN_VOICED: f64 = 4.0;
/// A change this many bars or fewer from a section start moves onto it.
pub const SNAP_BARS: usize = 2;
/// A bar whose harmonic part is quieter than this share of the loud bars' (90th percentile, in RMS: -20 dB) is
/// faint and gives no evidence.
const FAINT: f64 = 0.1;
/// A bar with this share of percussive energy or more is drums alone (the core stage's whole-track threshold).
const DRUMS_ONLY: f64 = 0.85;

/// One key change: the bar (index from 0) where the new key starts, the new key and the one before it (indices into
/// the key model's 24 keys, `2 * tonic + 1` for minor), and how clearly it won (0 to 1, the smaller of the two
/// sides' margins).
#[derive(Clone, Debug, PartialEq)]
pub struct KeyChange {
    pub bar: usize,
    pub key: usize,
    pub from: usize,
    pub score: f64,
}

/// The Camelot number of a key index, from 0 (1A/1B) to 11 (12A/12B).
pub fn signature(key: usize) -> usize {
    let tonic = key / 2;
    let major_pc = if key % 2 == 1 { (tonic + 3) % 12 } else { tonic };
    (7 * major_pc + 7) % 12
}

/// Steps between two signatures around the wheel, 0 to 6.
fn wheel_distance(a: usize, b: usize) -> usize {
    let d = (a + 12 - b) % 12;
    d.min(12 - d)
}

/// The key model's 24 probabilities for each bar, from the chroma frames in `spans` ([a, b) per bar). A bar with
/// no pitch content gets all zeros.
pub fn bar_probs(chroma: &Matrix, spans: &[(usize, usize)]) -> Vec<[f64; 24]> {
    spans
        .iter()
        .map(|&(a, b)| {
            let (a, b) = (a.min(chroma.cols), b.min(chroma.cols));
            if b <= a {
                return [0.0; 24];
            }
            let mut data = Vec::with_capacity(12 * (b - a));
            for r in 0..12 {
                data.extend_from_slice(&chroma.row(r)[a..b]);
            }
            let profile = music::key_profile(&Matrix { rows: 12, cols: b - a, data });
            if !profile.iter().any(|&v| v > 0.0) {
                return [0.0; 24];
            }
            music::key_probs(&profile)
        })
        .collect()
}

/// 1 for a bar that gives key evidence, 0 for one that is faint or drums alone, from the harmonic and percussive
/// parts' samples in `spans` ([a, b) per bar).
pub fn bar_weights(harmonic: &[f32], percussive: &[f32], spans: &[(usize, usize)]) -> Vec<f64> {
    let energy = |x: &[f32], a: usize, b: usize| -> f64 {
        let (a, b) = (a.min(x.len()), b.min(x.len()));
        x[a..b].iter().map(|&v| v as f64 * v as f64).sum::<f64>() / (b - a).max(1) as f64
    };
    let h: Vec<f64> = spans.iter().map(|&(a, b)| energy(harmonic, a, b)).collect();
    let p: Vec<f64> = spans.iter().map(|&(a, b)| energy(percussive, a, b)).collect();
    if h.is_empty() {
        return Vec::new();
    }
    let loud = libm::sqrt(percentile(&h, 90.0));
    h.iter()
        .zip(&p)
        .map(|(&h, &p)| {
            let faint = libm::sqrt(h) < FAINT * loud || h <= 0.0;
            let drums = p / (h + p + 1e-12) >= DRUMS_ONLY;
            if faint || drums {
                0.0
            } else {
                1.0
            }
        })
        .collect()
}

/// Each bar's probability per signature (12), weighted.
fn signature_probs(probs: &[[f64; 24]]) -> Vec<[f64; 12]> {
    probs
        .iter()
        .map(|p| {
            let mut s = [0.0f64; 12];
            for (k, &v) in p.iter().enumerate() {
                s[signature(k)] += v;
            }
            s
        })
        .collect()
}

/// A stretch of bars [start, end) in one signature.
#[derive(Clone, Copy, Debug)]
struct Part {
    start: usize,
    end: usize,
    sig: usize,
}

/// The key changes for a track whose bars have these key probabilities (`bar_probs`) and weights
/// (`bar_weights`), with sections starting at these bars (indices from 0). Empty when the key holds.
pub fn find(probs: &[[f64; 24]], weights: &[f64], section_starts: &[usize]) -> Vec<KeyChange> {
    let n = probs.len().min(weights.len());
    if n < 2 * MIN_BARS {
        return Vec::new();
    }
    let sp = signature_probs(&probs[..n]);
    // Log evidence per bar and signature; a bar with no weight scores every signature alike.
    let emit: Vec<[f64; 12]> = sp
        .iter()
        .zip(weights)
        .map(|(s, &w)| {
            let mut e = [0.0f64; 12];
            if w > 0.0 && s.iter().any(|&v| v > 0.0) {
                for (ek, &v) in e.iter_mut().zip(s) {
                    *ek = w * libm::log(v.max(1e-12));
                }
            }
            e
        })
        .collect();
    let mut parts = segment(&emit);
    loop {
        let before = parts.len();
        parts = merge_alike(parts, &emit);
        parts = drop_weakest(parts, &sp, weights, &emit);
        if parts.len() == before {
            break;
        }
    }
    let parts = snap(parts, section_starts, &sp, &weights[..n]);
    (1..parts.len())
        .map(|i| {
            let (a, b) = (parts[i - 1], parts[i]);
            KeyChange {
                bar: b.start,
                key: key_in(&probs[..n], weights, b),
                from: key_in(&probs[..n], weights, a),
                score: round_dec(margins(&sp, weights, a, b).map_or(0.0, |(x, y)| x.min(y)), 3),
            }
        })
        .collect()
}

/// The best split into parts of at least MIN_BARS bars, each a signature at least two steps around the wheel from
/// the one before, scoring the parts' log evidence minus CHANGE_COST per change (a semi-Markov Viterbi pass).
fn segment(emit: &[[f64; 12]]) -> Vec<Part> {
    let n = emit.len();
    let mut prefix = vec![[0.0f64; 12]; n + 1];
    for b in 0..n {
        for s in 0..12 {
            prefix[b + 1][s] = prefix[b][s] + emit[b][s];
        }
    }
    let span = |s: usize, a: usize, b: usize| prefix[b][s] - prefix[a][s];
    // best[i][s]: the best score of bars [0, i) whose last part has signature s; from[i][s]: where that part
    // starts and the signature before it (None for the first part).
    let mut best = vec![[f64::NEG_INFINITY; 12]; n + 1];
    let mut from: Vec<[Option<(usize, usize)>; 12]> = vec![[None; 12]; n + 1];
    // into[j][s]: the best score at j over signatures allowed before s, and which.
    let mut into: Vec<[(f64, usize); 12]> = vec![[(f64::NEG_INFINITY, 0); 12]; n + 1];
    for i in MIN_BARS..=n {
        for s in 0..12 {
            let mut top = span(s, 0, i);
            let mut arg = None;
            for (j, at) in into.iter().enumerate().take(i.saturating_sub(MIN_BARS) + 1).skip(MIN_BARS) {
                let (prev, ps) = at[s];
                let v = prev + span(s, j, i) - CHANGE_COST;
                if v > top {
                    top = v;
                    arg = Some((j, ps));
                }
            }
            best[i][s] = top;
            from[i][s] = arg;
        }
        for (s, slot) in into[i].iter_mut().enumerate() {
            let mut top = (f64::NEG_INFINITY, 0);
            for (ps, &v) in best[i].iter().enumerate() {
                if wheel_distance(ps, s) >= 2 && v > top.0 {
                    top = (v, ps);
                }
            }
            *slot = top;
        }
    }
    let mut s = (0..12).fold(0, |m, s| if best[n][s] > best[n][m] { s } else { m });
    let mut end = n;
    let mut parts = Vec::new();
    loop {
        match from[end][s] {
            Some((j, ps)) => {
                parts.push(Part { start: j, end, sig: s });
                end = j;
                s = ps;
            }
            None => {
                parts.push(Part { start: 0, end, sig: s });
                break;
            }
        }
    }
    parts.reverse();
    parts
}

/// The signature with the most evidence over bars [a, b); `fallback` when none has any.
fn best_sig(emit: &[[f64; 12]], a: usize, b: usize, fallback: usize) -> usize {
    let mut tot = [0.0f64; 12];
    for e in &emit[a..b] {
        for s in 0..12 {
            tot[s] += e[s];
        }
    }
    if tot.iter().all(|&v| v == 0.0) {
        return fallback;
    }
    (0..12).fold(0, |m, s| if tot[s] > tot[m] { s } else { m })
}

/// Joins neighbouring parts in the same signature or one step apart on the wheel.
fn merge_alike(parts: Vec<Part>, emit: &[[f64; 12]]) -> Vec<Part> {
    let mut out: Vec<Part> = Vec::with_capacity(parts.len());
    for p in parts {
        match out.last_mut() {
            Some(last) if wheel_distance(last.sig, p.sig) <= 1 => {
                last.end = p.end;
                last.sig = best_sig(emit, last.start, last.end, last.sig);
            }
            _ => out.push(p),
        }
    }
    out
}

/// How clearly each side of the change from `a` to `b` favours its own signature: the mean, over its voiced bars,
/// of its signature's probability minus the other's. None when either side has too few voiced bars.
fn margins(sp: &[[f64; 12]], weights: &[f64], a: Part, b: Part) -> Option<(f64, f64)> {
    let side = |p: Part, own: usize, other: usize| -> Option<f64> {
        let mut sum = 0.0;
        let mut voiced = 0.0;
        for bar in p.start..p.end {
            sum += weights[bar] * (sp[bar][own] - sp[bar][other]);
            voiced += weights[bar];
        }
        (voiced >= MIN_VOICED).then_some(sum / voiced)
    };
    Some((side(a, a.sig, b.sig)?, side(b, b.sig, a.sig)?))
}

/// Removes the weakest change that fails MIN_MARGIN or MIN_VOICED, if any, joining its two parts.
fn drop_weakest(mut parts: Vec<Part>, sp: &[[f64; 12]], weights: &[f64], emit: &[[f64; 12]]) -> Vec<Part> {
    let mut worst: Option<(usize, f64)> = None;
    for i in 1..parts.len() {
        let score = margins(sp, weights, parts[i - 1], parts[i]).map_or(f64::NEG_INFINITY, |(x, y)| x.min(y));
        if score < MIN_MARGIN && worst.is_none_or(|(_, w)| score < w) {
            worst = Some((i, score));
        }
    }
    if let Some((i, _)) = worst {
        let b = parts.remove(i);
        let a = &mut parts[i - 1];
        a.end = b.end;
        a.sig = best_sig(emit, a.start, a.end, a.sig);
    }
    parts
}

/// Moves each change within SNAP_BARS of a section start onto the nearest one (the earlier on a tie), unless the move
/// would leave a part shorter than MIN_BARS, or a change next to it no longer clear (MIN_MARGIN, MIN_VOICED).
fn snap(mut parts: Vec<Part>, section_starts: &[usize], sp: &[[f64; 12]], weights: &[f64]) -> Vec<Part> {
    let n = sp.len();
    let clear = |a: Part, b: Part| margins(sp, weights, a, b).is_some_and(|(x, y)| x.min(y) >= MIN_MARGIN);
    for i in 1..parts.len() {
        let b = parts[i].start;
        if section_starts.contains(&b) {
            continue; // already on a section start
        }
        let near = section_starts
            .iter()
            .filter(|&&s| s > 0 && s < n && s.abs_diff(b) <= SNAP_BARS)
            .min_by_key(|&&s| (s.abs_diff(b), s));
        let Some(&s) = near else { continue };
        let (mut left, mut right) = (parts[i - 1], parts[i]);
        left.end = s;
        right.start = s;
        let long = left.end >= left.start + MIN_BARS && right.end >= right.start + MIN_BARS;
        let ok = long
            && clear(left, right)
            && (i < 2 || clear(parts[i - 2], left))
            && parts.get(i + 1).is_none_or(|&next| clear(right, next));
        if ok {
            parts[i - 1] = left;
            parts[i] = right;
        }
    }
    parts
}

/// Which key of the part's signature (major or relative minor) its voiced bars favour.
fn key_in(probs: &[[f64; 24]], weights: &[f64], p: Part) -> usize {
    let keys: Vec<usize> = (0..24).filter(|&k| signature(k) == p.sig).collect();
    let (major, minor) = if keys[0].is_multiple_of(2) { (keys[0], keys[1]) } else { (keys[1], keys[0]) };
    let (mut maj, mut min) = (0.0, 0.0);
    for bar in p.start..p.end {
        maj += weights[bar] * probs[bar][major];
        min += weights[bar] * probs[bar][minor];
    }
    if min > maj {
        minor
    } else {
        major
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cqt, SR};

    #[test]
    fn signatures_follow_the_camelot_wheel() {
        for key in 0..24 {
            let (tonic, mode) = ((key / 2) as i64, if key % 2 == 1 { "minor" } else { "major" });
            let code = music::camelot(tonic, mode);
            let number: usize = code[..code.len() - 1].parse().unwrap();
            assert_eq!(signature(key), number - 1, "{}", music::key_name(key));
        }
        assert_eq!(signature(0), signature(2 * 9 + 1), "C major and A minor share one");
        assert_eq!(wheel_distance(signature(0), signature(14)), 1, "C and G are neighbours");
        assert_eq!(wheel_distance(signature(0), signature(8)), 4, "C and E are four steps apart");
    }

    const BAR: f64 = 2.0; // seconds: four beats at 120 BPM

    /// A bar's four chords (root and intervals above it, one per beat), or None for drums alone.
    type Bar = Option<[(i64, &'static [i64]); 4]>;

    /// One bar per entry, each a key given by its four chords (root and intervals above it, one per beat): tones
    /// from G3 up with five harmonics each, a bass root, and a kick on every beat. `None` is a bar of kicks alone.
    fn bars_audio(bars: &[Bar]) -> Vec<f32> {
        let sr = SR as f64;
        let beat = (BAR / 4.0 * sr) as usize;
        let mut y = vec![0.0f32; beat * 4 * bars.len()];
        for (k, bar) in bars.iter().enumerate() {
            for q in 0..4 {
                let at = (k * 4 + q) * beat;
                for i in 0..beat {
                    let t = i as f64 / sr;
                    let mut v = 0.0;
                    if let Some(chords) = bar {
                        let (root, tones) = chords[q];
                        let env = (t * 40.0).min(1.0) * ((BAR / 4.0 - t) * 40.0).min(1.0);
                        for iv in tones.iter() {
                            let f0 = 196.0 * libm::pow(2.0, ((root + iv - 7).rem_euclid(12)) as f64 / 12.0);
                            for h in 1..6 {
                                v += 0.1 / h as f64 * libm::sin(2.0 * std::f64::consts::PI * f0 * h as f64 * t);
                            }
                        }
                        let bass = 65.41 * libm::pow(2.0, root.rem_euclid(12) as f64 / 12.0);
                        v += 0.3 * libm::sin(2.0 * std::f64::consts::PI * bass * t);
                        v *= env;
                    }
                    v += 0.8 * libm::exp(-t * 30.0) * libm::sin(2.0 * std::f64::consts::PI * 55.0 * t);
                    y[at + i] = (0.3 * v) as f32;
                }
            }
        }
        y
    }

    const MAJ: &[i64] = &[0, 4, 7];
    const MIN: &[i64] = &[0, 3, 7];

    /// I IV V I in a major key.
    fn major(t: i64) -> Bar {
        Some([(t, MAJ), (t + 5, MAJ), (t + 7, MAJ), (t, MAJ)])
    }

    /// i iv v i in a natural minor key.
    fn minor(t: i64) -> Bar {
        Some([(t, MIN), (t + 5, MIN), (t + 7, MIN), (t, MIN)])
    }

    /// The changes found in the audio, on its known 2-second bars, with these section starts.
    fn changes(bars: &[Bar], sections: &[usize]) -> Vec<KeyChange> {
        let y = bars_audio(bars);
        let chroma = cqt::chroma_cqt(&y, SR as f64, crate::stages::HOP);
        let frames = BAR * SR as f64 / crate::stages::HOP as f64;
        let spans: Vec<(usize, usize)> =
            (0..bars.len()).map(|i| ((i as f64 * frames) as usize, ((i + 1) as f64 * frames) as usize)).collect();
        let probs = bar_probs(&chroma, &spans);
        // A whole-bar mix stands in for the harmonic part, and the kicks' share for the percussive one.
        let bar_len = (BAR * SR as f64) as usize;
        let sample_spans: Vec<(usize, usize)> = (0..bars.len()).map(|i| (i * bar_len, (i + 1) * bar_len)).collect();
        let harmonic: Vec<f32> =
            bars.iter().flat_map(|b| std::iter::repeat_n(if b.is_some() { 0.3 } else { 0.0 }, bar_len)).collect();
        let percussive = vec![0.05f32; harmonic.len()];
        let weights = bar_weights(&harmonic, &percussive, &sample_spans);
        find(&probs, &weights, sections)
    }

    fn track(parts: &[(usize, Bar)]) -> Vec<Bar> {
        parts.iter().flat_map(|&(n, b)| std::iter::repeat_n(b, n)).collect()
    }

    #[test]
    fn a_move_from_c_major_to_e_major_is_one_change_at_its_bar() {
        let found = changes(&track(&[(32, major(0)), (32, major(4))]), &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].bar.abs_diff(32) <= 1, "{found:?}");
        assert_eq!((found[0].from, found[0].key), (0, 8), "C major to E major: {found:?}");
        assert!(found[0].score >= MIN_MARGIN, "{found:?}");
    }

    #[test]
    fn a_move_to_the_relative_minor_is_no_change() {
        assert_eq!(changes(&track(&[(32, major(0)), (32, minor(9))]), &[]), vec![]);
    }

    #[test]
    fn a_move_to_a_neighbouring_key_is_no_change() {
        assert_eq!(changes(&track(&[(32, major(0)), (32, major(7))]), &[]), vec![]);
    }

    #[test]
    fn a_short_excursion_is_no_change() {
        assert_eq!(changes(&track(&[(16, major(0)), (4, major(4)), (16, major(0))]), &[]), vec![]);
    }

    #[test]
    fn drum_only_bars_neither_make_nor_hide_a_change() {
        // Drums alone between two stretches in one key: no change.
        assert_eq!(changes(&track(&[(16, major(0)), (16, None), (16, major(0))]), &[]), vec![]);
        // A change across a drum break is found.
        let found = changes(&track(&[(16, major(0)), (8, None), (16, major(4))]), &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!((16..=24).contains(&found[0].bar), "{found:?}");
    }

    #[test]
    fn a_change_just_before_a_section_start_snaps_onto_it() {
        let found = changes(&track(&[(30, major(0)), (34, major(4))]), &[0, 16, 32, 48]);
        assert_eq!(found.iter().map(|c| c.bar).collect::<Vec<_>>(), vec![32], "{found:?}");
        // Too far from any section start: stays put.
        let found = changes(&track(&[(28, major(0)), (36, major(4))]), &[0, 16, 32, 48]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].bar.abs_diff(28) <= 1, "{found:?}");
    }

    #[test]
    fn a_track_in_one_key_has_no_changes() {
        assert_eq!(changes(&track(&[(64, major(2))]), &[0, 16, 32]), vec![]);
        assert_eq!(changes(&track(&[(64, minor(4))]), &[]), vec![]);
    }

    #[test]
    fn faint_and_drum_only_bars_give_no_evidence() {
        // Four bars per kind: loud and tonal, faint (-26 dB), drums alone.
        let len = 1000;
        let spans: Vec<(usize, usize)> = (0..12).map(|i| (i * len, (i + 1) * len)).collect();
        let level = |i: usize| match i / 4 {
            0 => (0.5f32, 0.1f32),
            1 => (0.025, 0.0),
            _ => (0.1, 0.5),
        };
        let harmonic: Vec<f32> = (0..12).flat_map(|i| std::iter::repeat_n(level(i).0, len)).collect();
        let percussive: Vec<f32> = (0..12).flat_map(|i| std::iter::repeat_n(level(i).1, len)).collect();
        let w = bar_weights(&harmonic, &percussive, &spans);
        assert_eq!(w, [vec![1.0; 4], vec![0.0; 8]].concat());
        // Bars that would make a clear change to E major, but carry no weight: no change.
        let clear = |k: usize| {
            let mut p = [0.01f64; 24];
            p[k] = 1.0 - 0.01 * 23.0;
            p
        };
        let mut probs = vec![clear(0); 48];
        probs[16..32].iter_mut().for_each(|p| *p = clear(8));
        let mut weights = vec![1.0; 48];
        assert_eq!(find(&probs, &weights, &[]).len(), 2);
        weights[16..32].iter_mut().for_each(|w| *w = 0.0);
        assert_eq!(find(&probs, &weights, &[]), vec![]);
    }

    #[test]
    fn the_card_lists_a_change_from_c_major_to_e_major_at_bar_33() {
        use crate::json::Json;
        let card = crate::analyze(bars_audio(&track(&[(32, major(0)), (32, major(4))])), None, None);
        let Some(Json::Arr(list)) = card.extras.get("sections.key_changes") else { panic!("no key changes") };
        assert_eq!(list.len(), 1, "{list:?}");
        let bar = match list[0].get("bar") {
            Some(Json::Int(b)) => *b,
            other => panic!("{other:?}"),
        };
        assert!((32..=34).contains(&bar), "{list:?}");
        assert_eq!(list[0].get("key"), Some(&Json::from("E major")), "{list:?}");
        assert_eq!(list[0].get("camelot"), Some(&Json::from("12B")), "{list:?}");
        assert_eq!(list[0].get("from"), Some(&Json::from("C major")), "{list:?}");
        // The card's key is still the whole track's.
        assert!(card.core.key.is_some());
    }

    #[test]
    fn a_snap_keeps_every_part_long_and_clear() {
        let clear = |k: usize| {
            let mut p = [0.01f64; 24];
            p[k] = 1.0 - 0.01 * 23.0;
            p
        };
        // Eight bars of C major, then E major: a section start 2 bars early would leave 6 bars of C major.
        let mut probs = vec![clear(0); 32];
        probs[8..].iter_mut().for_each(|p| *p = clear(8));
        let bars = |found: Vec<KeyChange>| found.iter().map(|c| c.bar).collect::<Vec<_>>();
        assert_eq!(bars(find(&probs, &[1.0; 32], &[6])), vec![8]);
        // With room to spare, the same snap goes ahead.
        let mut probs = vec![clear(0); 32];
        probs[12..].iter_mut().for_each(|p| *p = clear(8));
        assert_eq!(bars(find(&probs, &[1.0; 32], &[10])), vec![10]);
        // A snap that would leave the first part too few voiced bars stays put.
        let mut weights = vec![0.0; 32];
        weights[8..].iter_mut().for_each(|w| *w = 1.0);
        let found = find(&probs, &weights, &[10]);
        assert_eq!(bars(found.clone()), vec![12], "{found:?}");
        assert!(found[0].score >= MIN_MARGIN, "{found:?}");
    }

    #[test]
    fn a_change_on_a_section_start_stays_there() {
        let clear = |k: usize| {
            let mut p = [0.01f64; 24];
            p[k] = 1.0 - 0.01 * 23.0;
            p
        };
        let mut probs = vec![clear(0); 32];
        probs[12..].iter_mut().for_each(|p| *p = clear(8));
        for starts in [&[12][..], &[10, 12], &[12, 14], &[10, 12, 14]] {
            let found = find(&probs, &[1.0; 32], starts);
            assert_eq!(found.iter().map(|c| c.bar).collect::<Vec<_>>(), vec![12], "{starts:?}: {found:?}");
        }
    }

    #[test]
    fn narrow_wins_are_no_change() {
        // Bars whose evidence barely leans either way: a change in the pass is dropped by the margin rule.
        let mut probs = vec![[1.0 / 24.0; 24]; 40];
        for p in probs.iter_mut().skip(20) {
            p[8] += 0.02; // E major, a hair ahead
            p[0] -= 0.02;
        }
        for p in probs.iter_mut().take(20) {
            p[0] += 0.02;
            p[8] -= 0.02;
        }
        assert_eq!(find(&probs, &[1.0; 40], &[]), vec![]);
        // The same split, won clearly, is a change.
        for p in probs.iter_mut().skip(20) {
            p[8] += 0.5;
            p[0] -= 0.04;
            let s: f64 = p.iter().sum();
            p.iter_mut().for_each(|v| *v /= s);
        }
        for p in probs.iter_mut().take(20) {
            p[0] += 0.5;
            let s: f64 = p.iter().sum();
            p.iter_mut().for_each(|v| *v /= s);
        }
        let found = find(&probs, &[1.0; 40], &[]);
        assert_eq!(found.iter().map(|c| (c.bar, c.from, c.key)).collect::<Vec<_>>(), vec![(20, 0, 8)]);
    }
}
