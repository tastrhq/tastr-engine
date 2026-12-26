//! What a DJ tool needs from a track, and nothing else: BPM, beats, downbeats, meter, key, energy, vibe tags,
//! sections and cue points.
//!
//! This is the API for using the engine from other Rust programs (docs/rust-engine.md, "Using the engine as a
//! library"). It runs only the core, sections and tags stages, so it skips the drum patterns and suggestions the
//! app's card also has. The answers are the same as the card's for the same audio.
//!
//! ```no_run
//! let pcm: Vec<f32> = vec![0.0; 44_100 * 2 * 30]; // 30 s of interleaved stereo at 44.1 kHz
//! let r = tastr_engine::dj::analyze_pcm(&pcm, 44_100, 2, &Default::default()).unwrap();
//! println!("{:?} BPM, key {:?}", r.bpm, r.key.map(|k| k.camelot));
//! ```
//!
//! The result may gain fields in later versions (it is `#[non_exhaustive]`), so read it by field name.

use crate::card::{Card, Key, Section};
pub use crate::cues::Cue;
use crate::grid::Grid;
pub use crate::grid::GridMode;
use crate::json::Json;
use crate::stages::{self, Ctx};
pub use crate::tempo_profile::{TempoChange, TempoPlateau, TempoProfile};
use crate::SR;

/// The stages a DJ result needs, in run order.
const STAGES: [&str; 3] = ["core", "sections", "tags"];

/// Choices for an analysis: `DjOptions::default()`, then the `with_*` methods for anything else.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct DjOptions {
    /// 3 or 4 to set the meter instead of detecting it. Other values are ignored.
    pub beats_per_bar: Option<i64>,
    /// `GridMode::Auto` (one tempo for a steady track, anchors where the tempo changes) or `GridMode::Constant`
    /// (one tempo and beat phase for the whole track).
    pub grid: GridMode,
}

impl DjOptions {
    /// Choose how the beats and grid treat the tempo (`GridMode`).
    pub fn with_grid(mut self, grid: GridMode) -> DjOptions {
        self.grid = grid;
        self
    }

    /// Set the meter (3 or 4) instead of detecting it.
    pub fn with_beats_per_bar(mut self, beats_per_bar: i64) -> DjOptions {
        self.beats_per_bar = Some(beats_per_bar);
        self
    }
}

/// The analysis of one track. Times are seconds from the start of the audio given.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DjResult {
    /// The engine's crate version.
    pub engine_version: &'static str,
    /// Length of the audio in seconds.
    pub duration: f64,
    /// Tempo in beats per minute, two decimals; None when the audio has no steady beat (or is silent).
    pub bpm: Option<f64>,
    /// The share of benchmark tracks with this tempo evidence whose BPM was right (0 to 1).
    pub bpm_likely_correct: Option<f64>,
    /// Half and double the BPM, the usual alternatives when a listener counts the beat differently.
    pub bpm_alternatives: Vec<f64>,
    /// Every beat as the tracker found it, on the analysis frame grid (about 23 ms steps at 22,050 Hz, hop 512).
    /// For a DJ grid use `grid`.
    pub beat_times: Vec<f64>,
    /// The first beat of every bar.
    pub downbeat_times: Vec<f64>,
    /// 3 or 4.
    pub beats_per_bar: i64,
    /// True when `beats_per_bar` came from `DjOptions`, false when it was detected.
    pub meter_set: bool,
    /// The key, None for silence or audio without pitch.
    pub key: Option<Key>,
    /// Song sections with rough labels ("intro", "verse", "drop", ...), start and end on bar lines.
    pub sections: Vec<Section>,
    /// Suggested DJ cue points in time order, at most 16: `start` (bar 1 after any silence at the start),
    /// `section` (every section start), `phrase`, `drop` and `mix_out`. Each sits on its bar's downbeat, moved
    /// onto `grid` when there is one. Empty without beats.
    pub cues: Vec<Cue>,
    /// Mean loudness in dB (RMS, not LUFS).
    pub loudness_db: Option<f64>,
    /// The beat grid to a fraction of a millisecond: tempo, first beat, first downbeat and an anchor wherever the
    /// tempo changes (see `grid.rs`). None when there are too few clear attacks.
    pub grid: Option<Grid>,
    /// Tempo stability, constant-grid drift and detected tempo changes (`tempo_profile.rs`). None when no tempo
    /// was found.
    pub tempo_profile: Option<TempoProfile>,
    /// How energetic the whole track is, 0 to 1 (loudness, onset rate, brightness and percussiveness; see
    /// docs/vibes.md). None when the core stage could not measure it.
    pub energy: Option<f64>,
    /// Vibe tags ("high energy", "dark", "house tempo", ...) with their scores (0 to 1), high to low; only tags
    /// scoring at least 0.2 are listed (docs/vibes.md).
    pub tags: Vec<(String, f64)>,
    /// Stages that failed, as (stage, message). Empty when everything ran.
    pub errors: Vec<(String, String)>,
}

/// Analyze interleaved PCM: `samples` holds `channels` values per frame at `sample_rate` Hz, in -1..1.
/// Channels are averaged and the audio resampled to the engine's 22,050 Hz first.
pub fn analyze_pcm(samples: &[f32], sample_rate: u32, channels: u16, opts: &DjOptions) -> Result<DjResult, String> {
    if sample_rate == 0 {
        return Err("sample rate must be above 0".into());
    }
    if channels == 0 {
        return Err("channels must be at least 1".into());
    }
    let ch = channels as usize;
    if !samples.len().is_multiple_of(ch) {
        return Err(format!("{} samples is not a whole number of {ch}-channel frames", samples.len()));
    }
    let mono: Vec<f32> = if ch == 1 {
        samples.to_vec()
    } else {
        samples.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect()
    };
    Ok(analyze_mono(crate::resample::try_resample(&mono, sample_rate, SR)?, opts))
}

/// Analyze an audio file's bytes (WAV, MP3, FLAC, Ogg Vorbis, AAC/M4A, ...), decoded by the engine.
#[cfg(feature = "decode")]
pub fn analyze_file(bytes: Vec<u8>, opts: &DjOptions) -> Result<DjResult, String> {
    Ok(analyze_mono(crate::load(bytes)?, opts))
}

/// Analyze mono audio already at the engine's rate (`tastr_engine::SR`, 22,050 Hz).
pub fn analyze_mono(y: Vec<f32>, opts: &DjOptions) -> DjResult {
    let mut ctx = Ctx::with_bass(y, opts.beats_per_bar, false);
    ctx.grid_mode = opts.grid;
    from_card(stages::run_only(&mut ctx, &STAGES))
}

/// The cues moved onto the grid: each to the nearest grid beat of the tempo stretch it falls in (the last anchor
/// at or before it, with half a beat of slack). Without a grid they keep the tracker's times.
fn on_grid(mut cues: Vec<Cue>, grid: Option<&Grid>) -> Vec<Cue> {
    let Some(g) = grid.filter(|g| !g.anchors.is_empty()) else {
        return cues;
    };
    for c in &mut cues {
        let a = g.anchors.iter().rev().find(|a| a.time <= c.time_s + 30.0 / a.bpm).unwrap_or(&g.anchors[0]);
        let period = 60.0 / a.bpm;
        let k = crate::np::round_half_even((c.time_s - a.time) / period);
        c.time_s = crate::np::round_dec(a.time + k * period, 4);
    }
    cues
}

fn from_card(card: Card) -> DjResult {
    let alternatives = match card.extras.get("core.bpm_alternatives") {
        Some(Json::Arr(v)) => v.iter().filter_map(|j| if let Json::Num(n) = j { Some(*n) } else { None }).collect(),
        _ => Vec::new(),
    };
    let c = card.core;
    DjResult {
        engine_version: crate::VERSION,
        duration: card.duration,
        bpm: c.bpm,
        bpm_likely_correct: c.bpm_likely_correct,
        bpm_alternatives: alternatives,
        beat_times: c.beat_times,
        downbeat_times: c.downbeat_times,
        beats_per_bar: c.beats_per_bar,
        meter_set: c.meter_set,
        key: c.key,
        sections: card.sections,
        cues: on_grid(card.cues, card.grid.as_ref()),
        loudness_db: c.loudness_db,
        grid: card.grid,
        tempo_profile: card.tempo_profile,
        energy: c.energy,
        tags: card.tags,
        errors: card.errors,
    }
}

impl DjResult {
    /// The result as JSON (the `tastr-engine dj` command prints this).
    pub fn to_json(&self) -> Json {
        let key = self.key.as_ref().map_or(Json::Null, |k| {
            Json::obj()
                .with("tonic", k.tonic)
                .with("name", format!("{} {}", crate::music::NOTE_NAMES[k.tonic as usize % 12], k.mode))
                .with("mode", k.mode)
                .with("camelot", k.camelot.clone())
                .with("likely_correct", k.likely_correct)
                .with("mode_uncertain", k.mode_uncertain)
        });
        let sections: Vec<Json> = self
            .sections
            .iter()
            .map(|s| {
                Json::obj()
                    .with("start", s.start)
                    .with("end", s.end)
                    .with("label", s.label.clone())
                    .with("start_bar", s.start_bar)
                    .with("end_bar", s.end_bar)
                    .with("energy", s.energy)
            })
            .collect();
        Json::obj()
            .with("engine", "tastr-engine")
            .with("engine_version", self.engine_version)
            .with("duration", self.duration)
            .with("bpm", self.bpm)
            .with("bpm_likely_correct", self.bpm_likely_correct)
            .with("bpm_alternatives", self.bpm_alternatives.clone())
            .with("beats_per_bar", self.beats_per_bar)
            .with("meter_set", self.meter_set)
            .with("key", key)
            .with("loudness_db", self.loudness_db)
            .with("energy", self.energy)
            .with(
                "tags",
                Json::Arr(
                    self.tags.iter().map(|(t, s)| Json::obj().with("tag", t.clone()).with("score", *s)).collect(),
                ),
            )
            .with("beat_times", self.beat_times.clone())
            .with("grid", self.grid.as_ref().map_or(Json::Null, Grid::json))
            .with("tempo_profile", self.tempo_profile.as_ref().map_or(Json::Null, TempoProfile::to_json))
            .with("downbeat_times", self.downbeat_times.clone())
            .with("sections", Json::Arr(sections))
            .with("cues", Json::Arr(self.cues.iter().map(Cue::json).collect()))
            .with("errors", Json::Obj(self.errors.iter().map(|(k, m)| (k.clone(), Json::from(m.clone()))).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kick-like click on every beat (accented on bar 1) over an A minor triad, `seconds` long.
    fn click_track(sr: u32, bpm: f64, offset: f64, seconds: f64) -> Vec<f32> {
        let n = (sr as f64 * seconds) as usize;
        let mut y = vec![0.0f32; n];
        let period = 60.0 / bpm;
        let len = (sr as f64 * 0.045) as usize;
        let mut k = 0;
        loop {
            let start = ((offset + k as f64 * period) * sr as f64) as usize;
            if start + len >= n {
                break;
            }
            let gain = if k % 4 == 0 { 1.0 } else { 0.6 };
            for i in 0..len {
                let t = i as f64 / sr as f64;
                y[start + i] += (gain * (-t / 0.007).exp() * (2.0 * std::f64::consts::PI * 60.0 * t).sin()) as f32;
            }
            k += 1;
        }
        for (i, v) in y.iter_mut().enumerate() {
            let t = i as f64 / sr as f64;
            let pad: f64 = [220.0, 261.63, 329.63].iter().map(|f| (2.0 * std::f64::consts::PI * f * t).sin()).sum();
            *v = 0.6 * *v + (0.05 * pad) as f32;
        }
        y
    }

    fn stereo(y: &[f32]) -> Vec<f32> {
        y.iter().flat_map(|&v| [v, v]).collect()
    }

    #[test]
    fn click_track_bpm_key_and_downbeats() {
        let y = click_track(44_100, 124.0, 0.25, 40.0);
        let r = analyze_pcm(&stereo(&y), 44_100, 2, &DjOptions::default()).unwrap();
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert!((r.bpm.unwrap() - 124.0).abs() < 0.5, "bpm {:?}", r.bpm);
        assert_eq!(r.key.as_ref().unwrap().camelot, "8A");
        assert_eq!(r.beats_per_bar, 4);
        // Beats land on the clicks within one analysis frame (plus the onset peak's lead), and downbeats are
        // every fourth beat. Which click is bar 1 isn't checked: the downbeat finder listens for changes in
        // timbre and bass, which a click track doesn't have.
        let beat = 60.0 / 124.0;
        for &t in &r.beat_times[..8] {
            let k = ((t - 0.25) / beat).round();
            assert!((t - (0.25 + k * beat)).abs() < 0.03, "beat {t}");
        }
        let first = r.beat_times.iter().position(|&t| t == r.downbeat_times[0]).unwrap();
        for (i, &t) in r.downbeat_times.iter().take(6).enumerate() {
            assert_eq!(t, r.beat_times[first + 4 * i]);
        }
        // The grid finds the clicks themselves: first beat 0.25 s, 124 BPM, one anchor.
        let g = r.grid.as_ref().unwrap();
        assert!((g.first_beat - 0.25).abs() < 0.002, "{g:?}");
        assert!((g.bpm - 124.0).abs() < 0.01 && g.anchors.len() == 1, "{g:?}");
        let fd = g.first_downbeat.unwrap();
        assert!(((fd - 0.25) / beat - libm::round((fd - 0.25) / beat)).abs() < 0.01, "{g:?}");
        assert!(!r.sections.is_empty());
        assert!((r.duration - 40.0).abs() < 0.01);
        assert_eq!(r.bpm_alternatives.len(), 2);
    }

    #[test]
    fn mono_stereo_and_sample_rates_agree() {
        let a = analyze_pcm(&click_track(44_100, 128.0, 0.1, 30.0), 44_100, 1, &DjOptions::default()).unwrap();
        let b = analyze_pcm(&stereo(&click_track(44_100, 128.0, 0.1, 30.0)), 44_100, 2, &DjOptions::default()).unwrap();
        let c = analyze_pcm(&click_track(48_000, 128.0, 0.1, 30.0), 48_000, 1, &DjOptions::default()).unwrap();
        assert_eq!(a.bpm, b.bpm);
        assert_eq!(a.beat_times, b.beat_times);
        for r in [&b, &c] {
            assert!((r.bpm.unwrap() - a.bpm.unwrap()).abs() < 0.5);
            assert_eq!(r.key.as_ref().map(|k| k.camelot.clone()), a.key.as_ref().map(|k| k.camelot.clone()));
        }
        let frame = crate::stages::HOP as f64 / SR as f64;
        for (x, y) in a.downbeat_times.iter().zip(&c.downbeat_times).take(5) {
            assert!((x - y).abs() <= frame + 1e-3, "{x} vs {y}");
        }
    }

    #[test]
    fn same_answers_as_the_card() {
        let y = crate::resample::resample(&click_track(44_100, 124.0, 0.25, 30.0), 44_100, SR);
        let card = crate::analyze(y.clone(), None, None);
        let r = analyze_mono(y, &DjOptions::default());
        assert_eq!(r.bpm, card.core.bpm);
        assert_eq!(r.beat_times, card.core.beat_times);
        assert_eq!(r.downbeat_times, card.core.downbeat_times);
        assert_eq!(r.key.map(|k| k.camelot), card.core.key.map(|k| k.camelot));
        assert_eq!(
            r.sections.iter().map(|s| s.start).collect::<Vec<_>>(),
            card.sections.iter().map(|s| s.start).collect::<Vec<_>>()
        );
        // Energy and vibe tags come from the same stages as the card's, so they match it too.
        assert!(r.energy.is_some());
        assert_eq!(r.energy, card.core.energy);
        assert!(!r.tags.is_empty());
        assert_eq!(r.tags, card.tags);
    }

    #[test]
    fn meter_option_and_bad_input() {
        let y = click_track(44_100, 124.0, 0.25, 20.0);
        let opts = DjOptions::default().with_beats_per_bar(3);
        let r = analyze_pcm(&y, 44_100, 1, &opts).unwrap();
        assert_eq!(r.beats_per_bar, 3);
        assert!(r.meter_set);
        assert!(analyze_pcm(&y, 0, 1, &opts).is_err());
        assert!(analyze_pcm(&y, 44_100, 0, &opts).is_err());
        assert!(analyze_pcm(&[0.0; 3], 44_100, 2, &opts).is_err());
    }

    #[test]
    fn meter_option_holds_without_a_tempo() {
        // Silence, and a steady tone with no beat: no tempo is found, but a meter the caller set is kept.
        let silent = vec![0.0f32; 44_100 * 5];
        let tone: Vec<f32> =
            (0..44_100 * 5).map(|i| 0.3 * (i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin()).collect();
        for y in [&silent, &tone] {
            for m in [3, 4] {
                let r = analyze_pcm(y, 44_100, 1, &DjOptions::default().with_beats_per_bar(m)).unwrap();
                assert_eq!((r.beats_per_bar, r.meter_set), (m, true));
            }
            let r = analyze_pcm(y, 44_100, 1, &DjOptions::default()).unwrap();
            assert_eq!((r.beats_per_bar, r.meter_set), (4, false));
        }
    }

    #[test]
    fn silence_has_no_tempo_or_key() {
        let r = analyze_pcm(&vec![0.0; 44_100 * 12], 44_100, 1, &DjOptions::default()).unwrap();
        assert_eq!(r.bpm, None);
        assert!(r.key.is_none());
        assert!(r.beat_times.is_empty());
    }

    /// 2.3 s of silence, then 16 bars of soft hats and a pad, 32 bars with a kick on every beat, 16 bars of pad
    /// again, at 124 BPM: (audio at 44.1 kHz, bar length in seconds).
    fn intro_drop_outro() -> (Vec<f32>, f64) {
        let sr = 44_100.0;
        let beat = 60.0 / 124.0;
        let lead = 2.3;
        let n = ((lead + 64.0 * 4.0 * beat + 1.0) * sr) as usize;
        let mut y = vec![0.0f32; n];
        let two_pi = 2.0 * std::f64::consts::PI;
        for b in 0..64 * 4 {
            let t0 = lead + b as f64 * beat;
            let loud = (64..192).contains(&b);
            let start = (t0 * sr) as usize;
            for i in 0..(0.06 * sr) as usize {
                let t = i as f64 / sr;
                let kick = if loud { (-t / 0.02).exp() * (two_pi * 55.0 * t).sin() } else { 0.0 };
                // a short high tick as the hat, off a cheap deterministic hash so it sounds noisy
                let h = ((i as u64).wrapping_mul(2_654_435_761) % 1000) as f64 / 500.0 - 1.0;
                let hat = 0.15 * (-t / 0.005).exp() * h;
                y[start + i] += (kick * if b % 4 == 0 { 1.0 } else { 0.8 } + hat) as f32;
            }
        }
        let first = (lead * sr) as usize;
        for (i, v) in y.iter_mut().enumerate().skip(first) {
            let t = i as f64 / sr;
            let pad: f64 = [220.0, 261.63, 329.63].iter().map(|f| (two_pi * f * t).sin()).sum();
            *v = 0.6 * *v + (0.04 * pad) as f32;
        }
        (y, 4.0 * beat)
    }

    #[test]
    fn cues_on_a_track_with_an_intro_a_drop_and_an_outro() {
        let (y, bar) = intro_drop_outro();
        // The meter is set: with no accents in the intro the detector hears 3/4, which isn't what this checks.
        let r = analyze_pcm(&y, 44_100, 1, &DjOptions::default().with_beats_per_bar(4)).unwrap();
        assert!(!r.cues.is_empty() && r.cues.len() <= crate::cues::MAX_CUES, "{:?}", r.cues);
        let start = &r.cues[0];
        assert_eq!(start.kind, "start");
        assert!(start.time_s >= 2.3 - bar / 8.0 && start.time_s < 2.3 + bar, "{start:?}");
        let near = |kind: &str, t: f64| r.cues.iter().any(|c| c.kind == kind && (c.time_s - t).abs() <= bar / 2.0);
        assert!(near("drop", 2.3 + 16.0 * bar), "{:?}", r.cues);
        assert!(near("mix_out", 2.3 + 48.0 * bar), "{:?}", r.cues);
        for w in r.cues.windows(2) {
            assert!(w[1].time_s > w[0].time_s);
        }
        // On the grid: each cue is its bar's downbeat moved onto a grid beat, near the sound itself.
        let g = r.grid.as_ref().unwrap();
        for c in &r.cues {
            let db = r.downbeat_times[c.bar as usize - 1];
            assert!((c.time_s - db).abs() < 0.035, "{c:?} is far from its downbeat {db}");
            let a = g.anchors.iter().rev().find(|a| a.time <= c.time_s + 0.1).unwrap_or(&g.anchors[0]);
            let k = (c.time_s - a.time) / (60.0 / a.bpm);
            assert!((k - k.round()).abs() < 1e-3, "{c:?} is not on a grid beat");
            let beats = (c.time_s - 2.3) / (bar / 4.0);
            // (Within 30 ms: on this synthetic the soft hats let the fitted tempo drift ~20 ms by the end.)
            assert!((beats - beats.round()).abs() * bar / 4.0 < 0.03, "{c:?} is off the beat");
        }
        // The card keeps the tracker's times; bars and kinds are the same.
        let card = crate::analyze(crate::resample::resample(&y, 44_100, SR), Some(4), None);
        let same = |cs: &[Cue]| cs.iter().map(|c| (c.bar, c.kind)).collect::<Vec<_>>();
        assert_eq!(same(&card.cues), same(&r.cues));
        assert!(card.cues.iter().all(|c| card.core.downbeat_times.contains(&c.time_s)));
        let mut s = String::new();
        card.extras.write(&mut s);
        assert!(s.contains("\"sections.cues\""), "{s}");
    }

    #[test]
    fn json_has_the_fields() {
        let r = analyze_pcm(&click_track(44_100, 124.0, 0.25, 20.0), 44_100, 1, &DjOptions::default()).unwrap();
        let mut s = String::new();
        r.to_json().write(&mut s);
        for k in [
            "\"bpm\"",
            "\"beat_times\"",
            "\"downbeat_times\"",
            "\"8A\"",
            "\"A minor\"",
            "\"sections\"",
            "\"first_beat\"",
            "\"cues\"",
        ] {
            assert!(s.contains(k), "{k} missing from {s}");
        }
        let energy = format!("\"energy\": {:?}", r.energy.unwrap());
        assert!(s.contains(&energy), "{energy} missing from {s}");
        let (tag, score) = &r.tags[0];
        let tag = format!("{{\"tag\": \"{tag}\", \"score\": {score:?}}}");
        assert!(s.contains(&tag), "{tag} missing from {s}");
        assert!(s.contains("\"tempo_profile\""), "tempo_profile missing from {s}");
    }

    /// Synthesises a mono kick click track at engine SR (22,050 Hz) with hits at `times` (seconds) and optional
    /// syncopated hi-hat / perc pulses at `extra`.
    fn synth_beats_mono(times: &[f64], extra: &[f64], seconds: f64) -> Vec<f32> {
        let sr = SR as f64;
        let n = (sr * seconds) as usize;
        let mut y = vec![0.0f32; n];
        let kick_len = (0.045 * sr) as usize;
        for (k, &t0) in times.iter().enumerate() {
            let start = libm::round(t0 * sr) as usize;
            if start + kick_len >= n {
                break;
            }
            let gain = if k % 4 == 0 { 1.0 } else { 0.7 };
            for i in 0..kick_len {
                let t = i as f64 / sr;
                y[start + i] +=
                    (gain * libm::exp(-t / 0.008) * libm::sin(2.0 * std::f64::consts::PI * 65.0 * t)) as f32;
            }
        }
        let hat_len = (0.018 * sr) as usize;
        for &t0 in extra {
            let start = libm::round(t0 * sr) as usize;
            if start + hat_len >= n {
                break;
            }
            for i in 0..hat_len {
                let t = i as f64 / sr;
                let h = ((i as u64).wrapping_mul(2_654_435_761) % 1000) as f64 / 500.0 - 1.0;
                y[start + i] += (0.35 * libm::exp(-t / 0.004) * h) as f32;
            }
        }
        y
    }

    #[test]
    fn tempo_profile_steady_and_short_tracks() {
        // Steady 124 BPM (60 s): steady, < 15 ms drift, no changes, 1 grid anchor, present in card.extras.
        let p = 60.0 / 124.0;
        let beats: Vec<f64> = (0..).map(|k| 0.25 + k as f64 * p).take_while(|&t| t < 59.5).collect();
        let y = synth_beats_mono(&beats, &[], 60.0);
        let card = crate::analyze(y.clone(), Some(4), None);
        assert!(card.extras.get("core.tempo_profile").is_some());
        let r = analyze_mono(y, &DjOptions::default().with_beats_per_bar(4));
        let tp = r.tempo_profile.as_ref().unwrap();
        assert_eq!(tp.kind, "steady", "{tp:?}");
        assert!(tp.max_drift_ms < 15.0, "{tp:?}");
        assert!(tp.changes.is_empty(), "{tp:?}");
        let g = r.grid.as_ref().unwrap();
        assert_eq!(g.anchors.len(), 1, "{g:?}");
        assert!((g.bpm - 124.0).abs() < 0.05, "{g:?}");

        // Short track (< 20 s): graceful "steady" without panic.
        let short_beats: Vec<f64> = (0..).map(|k| 0.2 + k as f64 * p).take_while(|&t| t < 11.5).collect();
        let r_short = analyze_mono(synth_beats_mono(&short_beats, &[], 12.0), &DjOptions::default());
        let tp_short = r_short.tempo_profile.as_ref().unwrap();
        assert_eq!(tp_short.kind, "steady", "{tp_short:?}");
        assert!(tp_short.changes.is_empty());
    }

    #[test]
    fn tempo_profile_switch_emits_two_grid_anchors() {
        let mut beats = Vec::new();
        let mut t = 0.25;
        while t < 134.0 {
            beats.push(t);
            t += 60.0 / 120.0;
        }
        let switch_at = t;
        while t < 200.0 {
            beats.push(t);
            t += 60.0 / 126.0;
        }
        let y = synth_beats_mono(&beats, &[], 201.0);
        let r = analyze_mono(y.clone(), &DjOptions::default().with_beats_per_bar(4));
        let tp = r.tempo_profile.as_ref().unwrap();
        assert_eq!(tp.kind, "switch", "{tp:?}");
        assert!(tp.max_drift_ms > 60.0, "{tp:?}");
        assert_eq!(tp.changes.len(), 1, "{tp:?}");
        let c = &tp.changes[0];
        assert_eq!(c.kind, "switch");
        assert!((c.at_s - switch_at).abs() < 2.5, "{c:?} vs {switch_at}");
        assert!((c.from_bpm - 120.0).abs() < 0.8, "{c:?}");
        assert!((c.to_bpm - 126.0).abs() < 0.8, "{c:?}");
        let g = r.grid.as_ref().unwrap();
        assert_eq!(g.anchors.len(), 2, "{g:?}");
        assert!((g.anchors[0].bpm - 120.0).abs() < 0.1, "{g:?}");
        assert!((g.anchors[1].bpm - 126.0).abs() < 0.1, "{g:?}");
        assert!((g.anchors[1].time - switch_at).abs() < 2.5, "{g:?} vs {switch_at}");

        // GridMode::Constant still forces 1 anchor while tempo_profile still reports the switch.
        let rc = analyze_mono(y, &DjOptions::default().with_beats_per_bar(4).with_grid(GridMode::Constant));
        assert_eq!(rc.grid.as_ref().unwrap().anchors.len(), 1);
        assert_eq!(rc.tempo_profile.as_ref().unwrap().kind, "switch");
    }

    #[test]
    fn tempo_profile_ramp_live_set_and_syncopation() {
        // 1. Gradual ramp 118 -> 128 BPM over 90 s.
        let mut ramp_beats = Vec::new();
        let mut t = 0.25;
        while t < 90.0 {
            ramp_beats.push(t);
            let bpm = 118.0 + 10.0 * (t / 90.0);
            t += 60.0 / bpm;
        }
        let r_ramp =
            analyze_mono(synth_beats_mono(&ramp_beats, &[], 91.0), &DjOptions::default().with_beats_per_bar(4));
        let tp_ramp = r_ramp.tempo_profile.as_ref().unwrap();
        assert_eq!(tp_ramp.kind, "ramp", "{tp_ramp:?}");
        assert!(tp_ramp.max_drift_ms > 60.0, "{tp_ramp:?}");

        // 2. Live drifting track (human tempo wander +-3% sinusoidal).
        let mut live_beats = Vec::new();
        let mut t = 0.25;
        while t < 110.0 {
            live_beats.push(t);
            let bpm = 120.0 * (1.0 + 0.03 * libm::sin(2.0 * std::f64::consts::PI * t / 40.0));
            t += 60.0 / bpm;
        }
        let r_live =
            analyze_mono(synth_beats_mono(&live_beats, &[], 111.0), &DjOptions::default().with_beats_per_bar(4));
        let tp_live = r_live.tempo_profile.as_ref().unwrap();
        assert_eq!(tp_live.kind, "live", "{tp_live:?}");
        assert!(tp_live.max_drift_ms > 60.0, "{tp_live:?}");

        // 3. Multi-switch medley / set (120 -> 128 -> 115 BPM).
        let mut set_beats = Vec::new();
        let mut t = 0.25;
        for &(bpm, end_s) in &[(120.0, 42.0), (128.0, 84.0), (115.0, 126.0)] {
            while t < end_s {
                set_beats.push(t);
                t += 60.0 / bpm;
            }
        }
        let r_set = analyze_mono(synth_beats_mono(&set_beats, &[], 127.0), &DjOptions::default().with_beats_per_bar(4));
        let tp_set = r_set.tempo_profile.as_ref().unwrap();
        assert_eq!(tp_set.kind, "set", "{tp_set:?}");
        assert!(tp_set.changes.len() >= 2, "{tp_set:?}");
        let g_set = r_set.grid.as_ref().unwrap();
        assert_eq!(g_set.anchors.len(), 3, "{g_set:?}");
        assert!((g_set.anchors[0].bpm - 120.0).abs() < 0.1, "{g_set:?}");
        assert!((g_set.anchors[1].bpm - 128.0).abs() < 0.1, "{g_set:?}");
        assert!((g_set.anchors[2].bpm - 115.0).abs() < 0.1, "{g_set:?}");

        // 4. Dotted-eighth (4:3) and triplet (3:2) syncopation on a steady 120 BPM track remains "steady".
        let mut steady_beats = Vec::new();
        let mut t = 0.25;
        while t < 80.0 {
            steady_beats.push(t);
            t += 60.0 / 120.0;
        }
        let mut extra = Vec::new();
        let mut t = 20.25;
        while t < 50.0 {
            extra.push(t);
            t += 60.0 / 160.0; // 4:3 dotted eighths
        }
        let mut t = 50.25;
        while t < 80.0 {
            extra.push(t);
            t += 60.0 / 180.0; // 3:2 triplets
        }
        let r_sync =
            analyze_mono(synth_beats_mono(&steady_beats, &extra, 81.0), &DjOptions::default().with_beats_per_bar(4));
        let tp_sync = r_sync.tempo_profile.as_ref().unwrap();
        assert_eq!(tp_sync.kind, "steady", "{tp_sync:?}");
        assert!(tp_sync.max_drift_ms < 15.0, "{tp_sync:?}");
        assert_eq!(r_sync.grid.as_ref().unwrap().anchors.len(), 1);
    }

    /// The grid as the card stores it.
    fn stored(card: &Card) -> String {
        let mut s = String::new();
        if let Some(g) = card.extras.get("core.grid") {
            g.write(&mut s);
        }
        s
    }

    #[test]
    fn the_card_stores_the_grid_the_dj_result_has() {
        let p = 60.0 / 124.0;
        let steady: Vec<f64> = (0..).map(|k| 0.31 + k as f64 * p).take_while(|&t| t < 44.0).collect();
        for y in [synth_beats_mono(&steady, &[], 45.0), tempo_change()] {
            let card = crate::analyze(y.clone(), Some(4), None);
            let r = analyze_mono(y, &DjOptions::default().with_beats_per_bar(4));
            let g = r.grid.as_ref().unwrap();
            assert_eq!(card.grid.as_ref(), Some(g));
            let mut want = String::new();
            g.stored_json(4).write(&mut want);
            assert_eq!(stored(&card), want);
            assert!(want.starts_with("{\"version\": 1, \"first_beat\": "), "{want}");
        }
    }

    #[test]
    fn a_loop_stores_its_exact_grid() {
        // Four bars at 124 cut to the sample, every hit 12 ms late: the attacks would move the grid off the loop point.
        let p = 60.0 / 124.0;
        let beats: Vec<f64> = (0..16).map(|k| 0.012 + k as f64 * p).collect();
        let card = crate::analyze(synth_beats_mono(&beats, &[], 16.0 * p), Some(4), None);
        assert!(card.extras.get("core.loop_bars").is_some());
        assert!(card.grid.as_ref().unwrap().first_beat > 0.008, "{:?}", card.grid);
        let s = stored(&card);
        assert!(s.contains("\"first_beat\": 0.0, \"first_downbeat\": 0.0,"), "{s}");
        assert!(s.contains("\"anchors\": [{\"time\": 0.0, \"bpm\": 124.0}]"), "{s}");
    }

    #[test]
    fn no_grid_is_stored_without_clear_attacks() {
        let n = SR as usize * 15;
        let tone = |i: usize| (0.2 * (std::f64::consts::TAU * 220.0 * i as f64 / SR as f64).sin()) as f32;
        for y in [vec![0.0; n], (0..n).map(tone).collect()] {
            let card = crate::analyze(y, None, None);
            assert!(card.grid.is_none() && card.extras.get("core.grid").is_none(), "{:?}", card.grid);
        }
    }

    /// 120 BPM for 70 s, then 126 to 110 s.
    fn tempo_change() -> Vec<f32> {
        let (mut beats, mut t) = (Vec::new(), 0.25);
        while t < 109.0 {
            beats.push(t);
            t += 60.0 / if t < 70.0 { 120.0 } else { 126.0 };
        }
        synth_beats_mono(&beats, &[], 110.0)
    }

    /// A track whose stored grid has two anchors, as 16-bit WAV, for the native and WebAssembly comparison
    /// (.github/workflows/test.yml).
    #[test]
    #[ignore]
    fn write_tempo_change_fixture() {
        let dir = std::env::var("OPUS_FIXTURES").expect("OPUS_FIXTURES");
        std::fs::create_dir_all(&dir).unwrap();
        let data: Vec<u8> = tempo_change().iter().flat_map(|v| ((v * 32767.0) as i16).to_le_bytes()).collect();
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + data.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend([1, 0, 1, 0]); // PCM, mono
        wav.extend(SR.to_le_bytes());
        wav.extend((2 * SR).to_le_bytes());
        wav.extend([2, 0, 16, 0]);
        wav.extend(b"data");
        wav.extend((data.len() as u32).to_le_bytes());
        wav.extend(data);
        std::fs::write(format!("{dir}/tempo-change.wav"), wav).unwrap();
    }
}
