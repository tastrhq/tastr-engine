//! Music-theory helpers shared by the stages, the key model and the confidence calibration.

use crate::consts;
use crate::features::Matrix;
use crate::np::{interp, pairwise_sum, round_dec};

pub const NOTE_NAMES: [&str; 12] = ["C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B"];
const MODE_ROTATION: [&str; 7] = ["Major", "Dorian", "Phrygian", "Lydian", "Mixolydian", "Minor", "Locrian"];
const ROMAN: [&str; 7] = ["I", "II", "III", "IV", "V", "VI", "VII"];
const KEY_INPUT_SCALE: f64 = 12.0;
/// The key's mode is flagged uncertain when the major and minor third are this close (`third_contrast`)...
pub const MODE_UNCERTAIN_THIRD: f64 = 0.15;
/// ...and the key model's top key is less than this far ahead of its parallel key (`KeyEstimate::mode_margin`).
/// Both picked on the FMA Keys and EDM key profiles; see docs/bench.md "Mode uncertain".
pub const MODE_UNCERTAIN_MARGIN: f64 = 0.2;

fn mode_steps(name: &str) -> Option<[i64; 7]> {
    Some(match name {
        "Major" => [0, 2, 4, 5, 7, 9, 11],
        "Dorian" => [0, 2, 3, 5, 7, 9, 10],
        "Phrygian" => [0, 1, 3, 5, 7, 8, 10],
        "Lydian" => [0, 2, 4, 6, 7, 9, 11],
        "Mixolydian" => [0, 2, 4, 5, 7, 9, 10],
        "Minor" => [0, 2, 3, 5, 7, 8, 10],
        "Locrian" => [0, 1, 3, 5, 6, 8, 10],
        _ => return None,
    })
}

pub fn note_name(pc: i64) -> &'static str {
    NOTE_NAMES[pc.rem_euclid(12) as usize]
}

pub fn note_index(name: &str) -> i64 {
    NOTE_NAMES.iter().position(|n| *n == name).unwrap_or(0) as i64
}

/// Camelot wheel code (8A = A minor, 8B = C major).
pub fn camelot(tonic: i64, mode: &str) -> String {
    let major_pc = if mode == "major" { tonic } else { (tonic + 3) % 12 };
    let n = (7 * major_pc + 8) % 12;
    format!("{}{}", if n == 0 { 12 } else { n }, if mode == "major" { "B" } else { "A" })
}

/// Mean of the per-frame normalised chroma (12 x frames).
pub fn key_profile(chroma: &Matrix) -> [f64; 12] {
    let t = chroma.cols;
    let mut sums = vec![0.0f64; t];
    for r in 0..12 {
        for (s, &v) in sums.iter_mut().zip(chroma.row(r)) {
            *s += v as f64;
        }
    }
    let mut out = [0.0f64; 12];
    for (r, o) in out.iter_mut().enumerate() {
        let row: Vec<f64> = chroma.row(r).iter().zip(&sums).map(|(&v, s)| v as f64 / (s + 1e-9)).collect();
        *o = if t == 0 { f64::NAN } else { pairwise_sum(&row) / t as f64 };
    }
    out
}

pub struct KeyEstimate {
    pub tonic: i64,
    pub mode: &'static str,
    pub confidence: f64,
    /// Top key probability minus its parallel key's (same tonic, other mode).
    pub mode_margin: f64,
    pub alternatives: Vec<(String, f64)>,
}

pub fn key_name(i: usize) -> String {
    format!("{} {}", note_name((i / 2) as i64), if i % 2 == 1 { "minor" } else { "major" })
}

/// The learned key model's probability for each of the 24 keys, index `2 * tonic + (1 for minor)`.
pub fn key_probs(profile: &[f64; 12]) -> [f64; 24] {
    let mut z = [0.0f64; 24];
    for (k, zk) in z.iter_mut().enumerate() {
        let mut acc = 0.0;
        for (w, p) in consts::KEY_WEIGHTS[k].iter().zip(profile) {
            acc += w * (KEY_INPUT_SCALE * p);
        }
        *zk = acc + consts::KEY_BIAS[k];
    }
    let zmax = z.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let e: Vec<f64> = z.iter().map(|v| libm::exp(v - zmax)).collect();
    let total = pairwise_sum(&e);
    let mut p = [0.0f64; 24];
    for (pk, v) in p.iter_mut().zip(&e) {
        *pk = v / total;
    }
    p
}

/// music.estimate_key: the learned key model's most likely key, with the next three as alternatives.
pub fn estimate_key(profile: &[f64; 12]) -> KeyEstimate {
    let p = key_probs(profile);
    let mut order: Vec<usize> = (0..24).collect();
    order.sort_by(|&a, &b| p[b].total_cmp(&p[a]));
    let (best, second) = (order[0], order[1]);
    let parallel = best ^ 1;
    KeyEstimate {
        tonic: (best / 2) as i64,
        mode: if best % 2 == 1 { "minor" } else { "major" },
        confidence: round_dec(p[best] - p[second], 3),
        mode_margin: p[best] - p[parallel],
        alternatives: order[1..4].iter().map(|&i| (key_name(i), round_dec(p[i], 3))).collect(),
    }
}

/// How clearly one third stands above the other above `tonic`: |major 3rd - minor 3rd| / (their sum), 0 when
/// both are equal (or silent), 1 when only one sounds. Power chords and minor-pentatonic riffs over a major key
/// leave it low.
pub fn third_contrast(profile: &[f64; 12], tonic: i64) -> f64 {
    let at = |i: i64| profile[(tonic + i).rem_euclid(12) as usize];
    let (maj, min) = (at(4), at(3));
    if maj + min <= 0.0 {
        return 0.0;
    }
    (maj - min).abs() / (maj + min)
}

/// Whether major or minor is a guess: the thirds don't say (`third_contrast`) and the key model barely prefers
/// this mode over the parallel one. The tonic can still be right.
pub fn mode_uncertain(profile: &[f64; 12], tonic: i64, mode_margin: f64) -> bool {
    third_contrast(profile, tonic) < MODE_UNCERTAIN_THIRD && mode_margin < MODE_UNCERTAIN_MARGIN
}

/// music.refine_mode: a modal flavour from the scale degrees that stand out.
pub fn refine_mode(profile: &[f64; 12], tonic: i64, mode: &str) -> &'static str {
    let mut p = [0.0f64; 12];
    for (i, v) in p.iter_mut().enumerate() {
        *v = profile[(i as i64 + tonic).rem_euclid(12) as usize];
    }
    let m = p.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let m = if m == 0.0 { 1.0 } else { m };
    for v in p.iter_mut() {
        *v /= m;
    }
    if mode == "minor" {
        if p[1] > p[2] * 1.1 && p[1] > 0.35 {
            return "Phrygian";
        }
        if p[9] > p[8] * 1.15 && p[9] > 0.35 {
            return "Dorian";
        }
        if p[11] > p[10] * 1.2 && p[11] > 0.4 {
            return "Harmonic Minor";
        }
        return "Minor";
    }
    if p[10] > p[11] * 1.15 && p[10] > 0.35 {
        return "Mixolydian";
    }
    if p[6] > p[5] * 1.15 && p[6] > 0.35 {
        return "Lydian";
    }
    "Major"
}

pub struct Chord {
    pub name: String,
    pub root: Option<i64>,
    pub quality: Option<&'static str>,
    pub score: f64,
}

fn templates() -> Vec<(String, i64, &'static str, [f64; 12])> {
    let mut out = Vec::new();
    for root in 0..12i64 {
        for (quality, iv) in [("maj", [0, 4, 7]), ("min", [0, 3, 7])] {
            let mut t = [0.0f64; 12];
            for (i, s) in iv.iter().enumerate() {
                t[((root + s) % 12) as usize] = if i == 0 { 1.2 } else { 1.0 };
            }
            let norm = libm::sqrt(t.iter().map(|v| v * v).sum::<f64>());
            for v in t.iter_mut() {
                *v /= norm;
            }
            let name = format!("{}{}", note_name(root), if quality == "maj" { "" } else { "m" });
            out.push((name, root, quality, t));
        }
    }
    out
}

/// music.match_chord: the best major or minor triad for a chroma vector.
pub fn match_chord(v: &[f64; 12]) -> Chord {
    let norm = libm::sqrt(v.iter().map(|x| x * x).sum::<f64>());
    if norm == 0.0 {
        return Chord { name: "N".into(), root: None, quality: None, score: 0.0 };
    }
    let u: Vec<f64> = v.iter().map(|x| x / norm).collect();
    let mut best: Option<(f64, (String, i64, &'static str))> = None;
    for (name, root, quality, t) in templates() {
        let s: f64 = t.iter().zip(&u).map(|(a, b)| a * b).sum();
        if best.as_ref().is_none_or(|(bs, _)| s > *bs) {
            best = Some((s, (name, root, quality)));
        }
    }
    let (s, (name, root, quality)) = best.unwrap();
    Chord { name, root: Some(root), quality: Some(quality), score: round_dec(s, 3) }
}

pub fn scale_pcs(tonic: i64, scale: &str) -> Vec<i64> {
    let steps: [i64; 7] = if scale == "Harmonic Minor" {
        [0, 2, 3, 5, 7, 8, 11]
    } else {
        mode_steps(scale).unwrap_or_else(|| mode_steps(if scale == "major" { "Major" } else { "Minor" }).unwrap())
    };
    steps.iter().map(|s| (tonic + s).rem_euclid(12)).collect()
}

pub fn degree_of(pc: i64, tonic: i64, scale: &str) -> Option<usize> {
    scale_pcs(tonic, scale).iter().position(|&p| p == pc.rem_euclid(12))
}

pub fn roman_numeral(root: i64, quality: &str, tonic: i64, scale: &str) -> String {
    let base = match degree_of(root, tonic, scale) {
        Some(d) => ROMAN[d].to_string(),
        None => match (root - tonic).rem_euclid(12) {
            1 => "bII",
            3 => "bIII",
            6 => "#IV",
            8 => "bVI",
            10 => "bVII",
            11 => "VII",
            _ => "?",
        }
        .to_string(),
    };
    if quality == "maj" {
        base
    } else {
        base.to_lowercase()
    }
}

pub fn chord_scale(root: i64, quality: &str, tonic: i64, key_scale: &str) -> String {
    if mode_steps(key_scale).is_none() || degree_of(root, tonic, key_scale).is_none() {
        let mode = match quality {
            "maj" => "Mixolydian",
            "dim" => "Locrian", // the one mode with a diminished triad on its root
            _ => "Dorian",
        };
        return format!("{} {}", note_name(root), mode);
    }
    let major = mode_steps("Major").unwrap();
    let idx = MODE_ROTATION.iter().position(|m| *m == key_scale).unwrap();
    let major_tonic = (tonic - major[idx]).rem_euclid(12);
    let deg = major.iter().position(|&s| s == (root - major_tonic).rem_euclid(12)).unwrap();
    format!("{} {}", note_name(root), MODE_ROTATION[deg])
}

/// calibration.likely_correct: the calibrated chance an answer with this raw confidence is right.
pub fn likely_correct(kind: &str, raw: f64) -> f64 {
    let knots: &[(f64, f64)] = if kind == "bpm" { &consts::BPM_KNOTS } else { &consts::KEY_KNOTS };
    let xs: Vec<f64> = knots.iter().map(|k| k.0).collect();
    let ys: Vec<f64> = knots.iter().map(|k| k.1).collect();
    round_dec(interp(raw, &xs, &ys), 3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diminished_chords_get_a_scale_with_their_flat_fifth() {
        assert_eq!(chord_scale(1, "dim", 0, "Major"), "C# Locrian"); // outside the key
        assert_eq!(chord_scale(11, "dim", 0, "Major"), "B Locrian"); // vii in C major
    }

    /// A key profile with these pitch classes above `tonic` sounding, the rest faint.
    fn profile(tonic: i64, weights: &[(i64, f64)]) -> [f64; 12] {
        let mut p = [0.02f64; 12];
        for &(i, w) in weights {
            p[(tonic + i).rem_euclid(12) as usize] = w;
        }
        let s: f64 = p.iter().sum();
        p.map(|v| v / s)
    }

    #[test]
    fn third_contrast_is_low_without_a_third() {
        let power = profile(4, &[(0, 1.0), (7, 0.8)]);
        assert!(third_contrast(&power, 4) < 0.01);
        let major = profile(4, &[(0, 1.0), (4, 0.6), (7, 0.8)]);
        assert!(third_contrast(&major, 4) > 0.9);
        assert_eq!(third_contrast(&[0.0; 12], 0), 0.0);
    }

    #[test]
    fn mode_is_uncertain_only_when_the_thirds_and_the_model_both_waver() {
        for tonic in 0..12 {
            let triad = profile(tonic, &[(0, 1.0), (4, 0.6), (7, 0.8), (5, 0.3), (9, 0.3), (2, 0.3), (11, 0.3)]);
            let est = estimate_key(&triad);
            assert_eq!((est.tonic, est.mode), (tonic, "major"));
            // the parallel key is never ahead of the runner-up
            assert!(est.mode_margin >= est.confidence - 1e-3 && est.mode_margin <= 1.0);
            assert!(!mode_uncertain(&triad, est.tonic, est.mode_margin));
            assert!(!mode_uncertain(&triad, tonic, 0.0), "a clear third settles the mode");
            let power = profile(tonic, &[(0, 1.0), (7, 0.8), (3, 0.3), (4, 0.3), (10, 0.3)]);
            assert!(mode_uncertain(&power, tonic, 0.1));
            assert!(!mode_uncertain(&power, tonic, 0.5), "the model is sure enough");
        }
        assert!(!mode_uncertain(&[0.0; 12], 0, 1.0));
    }
}
