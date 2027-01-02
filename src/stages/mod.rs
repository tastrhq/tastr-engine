//! The pipeline stages: core, sections, tags, suggestions, views, mix and mixability, run in that
//! order over one shared set of signals, each writing its part of the card.

pub mod core;
pub mod feel;
pub mod mix;
pub mod mixability;
pub mod sections;
pub mod suggestions;
pub mod tags;
pub mod views;

use crate::card::Card;
use crate::features::{self, Matrix};
use crate::{cqt, spectral};

pub const HOP: usize = spectral::HOP;

/// Everything the stages read, computed once.
pub struct Ctx {
    pub y: Vec<f32>,
    pub sr: f64,
    pub harmonic: Vec<f32>,
    pub percussive: Vec<f32>,
    /// |STFT| of the mix, frames x 1025, by frame.
    pub mag: Vec<f32>,
    pub frames: usize,
    pub onset: Vec<f32>,
    pub rms: Vec<f32>,
    pub mfcc: Matrix,
    pub centroid: Vec<f32>,
    pub mel_perc: Matrix,
    pub mel_perc_freqs: Vec<f64>,
    pub low_flux: Vec<f32>,
    pub air_flux: Vec<f32>,
    pub log_mel: Matrix,
    pub log_mel_freqs: Vec<f64>,
    pub env_mid: Vec<f32>,
    pub env_air: Vec<f32>,
    pub chroma: Matrix,
    pub bass_cqt: Matrix,
    pub tempogram: Option<Vec<f64>>,
    /// The optional drum model's hits, run by the server (engine/adt.py); None for the built-in lanes only.
    pub drum_hits: Option<crate::drums::ModelHits>,
    /// With the drum model, take the open-hat lane from its hi-hats (drums::MODEL_OPEN_HATS; the bench flips it).
    pub model_open_hats: bool,
    /// Caller's meter (3 or 4) instead of detecting it.
    pub beats_per_bar: Option<i64>,
    /// `GridMode::Constant` lays the beats on one even grid for the whole track (core stage).
    pub grid_mode: crate::grid::GridMode,
    /// The loudness and mix measurements from the decoded file (mix.rs); the mix stage measures `y` without them.
    pub mix: Option<crate::mix::Mix>,
}

impl Ctx {
    pub fn new(y: Vec<f32>, beats_per_bar: Option<i64>) -> Ctx {
        Ctx::with_bass(y, beats_per_bar, true)
    }

    /// As `new`; `bass` false leaves `bass_cqt` empty, for callers that skip the suggestions stage (its only
    /// reader).
    pub fn with_bass(y: Vec<f32>, beats_per_bar: Option<i64>, bass: bool) -> Ctx {
        let sr = crate::SR as f64;
        let spec = spectral::stft(&y);
        let mag = spectral::magnitude(&spec, 1);
        let (harmonic, percussive) = spectral::hpss_from(&spec, &mag, y.len());
        let frames = spec.frames;
        drop(spec);
        let mut sig = features::all(&y, &mag, frames, &percussive, sr);
        let mut take = |name: &str| {
            let i = sig.iter().position(|(n, _)| *n == name).expect("signal");
            sig.swap_remove(i).1
        };
        let onset = take("onset_envelope").data;
        let rms = take("rms").data;
        let mfcc = take("mfcc");
        let centroid = take("centroid").data;
        let mel_perc = take("mel_percussive");
        let low_flux = take("low_band_flux").data;
        let air_flux = take("air_flux").data;
        let log_mel = take("log_mel");
        let env_mid = take("envelope_mid").data;
        let env_air = take("envelope_air").data;
        let nyq = sr / 2.0;
        let lm = features::mel_frequencies(130, 30.0, 11000.0f64.min(nyq));
        let chroma = cqt::chroma_cqt(&harmonic, sr, HOP);
        let bass_cqt =
            if bass { cqt::bass_cqt(&harmonic, sr, HOP) } else { Matrix { rows: 0, cols: 0, data: Vec::new() } };
        Ctx {
            sr,
            harmonic,
            percussive,
            mag,
            frames,
            onset,
            rms,
            mfcc,
            centroid,
            mel_perc,
            mel_perc_freqs: features::mel_frequencies(96, 0.0, nyq),
            low_flux,
            air_flux,
            log_mel,
            log_mel_freqs: lm[1..lm.len() - 1].to_vec(),
            env_mid,
            env_air,
            chroma,
            bass_cqt,
            tempogram: None,
            drum_hits: None,
            model_open_hats: crate::drums::MODEL_OPEN_HATS,
            beats_per_bar,
            grid_mode: Default::default(),
            mix: None,
            y,
        }
    }
}

type StageFn = fn(&mut Ctx, &mut Card) -> Result<(), String>;

/// The stages in run order: (name, version, required stages, run).
const STAGES: [(&str, &str, &[&str], StageFn); 7] = [
    ("core", "0.13.0", &[], core::run),
    ("sections", "0.3.1", &["core"], sections::run),
    ("tags", "0.4.0", &["core", "sections"], tags::run),
    ("suggestions", "0.6.0", &["core", "sections", "tags"], suggestions::run),
    ("views", "0.2.0", &[], views::run),
    ("mix", "0.2.1", &[], mix::run),
    ("mixability", "0.1.0", &[], mixability::run),
];

/// Every stage over the audio; a failing stage is recorded in card.errors and the stages that
/// need it are skipped.
pub fn run(ctx: &mut Ctx) -> Card {
    run_only(ctx, &STAGES.map(|s| s.0))
}

/// The named stages only, in the usual order, with the same error handling as `run`.
pub fn run_only(ctx: &mut Ctx, only: &[&str]) -> Card {
    let mut card = Card {
        duration: crate::np::round_dec(ctx.y.len() as f64 / ctx.sr, 3),
        sample_rate: ctx.sr as i64,
        extras: crate::json::Json::obj(),
        ..Default::default()
    };
    for (name, version, requires, f) in STAGES {
        if !only.contains(&name) {
            continue;
        }
        let failed: Vec<&str> = requires
            .iter()
            .filter(|d| card.errors.iter().any(|(e, _)| e == *d) || !card.stages_run.iter().any(|(s, _)| s == *d))
            .cloned()
            .collect();
        if !failed.is_empty() {
            let list = failed.iter().map(|d| format!("'{d}'")).collect::<Vec<_>>().join(", ");
            card.errors.push((name.into(), format!("skipped: required stage(s) [{list}] did not complete")));
            continue;
        }
        match f(ctx, &mut card) {
            Ok(()) => card.stages_run.push((name.into(), version.into())),
            Err(e) => card.errors.push((name.into(), e)),
        }
    }
    card
}
