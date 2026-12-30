//! Tastr's analysis engine in Rust (docs/rust-engine.md): decoding, resampling, the shared signals and every
//! card stage (core, sections, tags, suggestions, views), built both natively and for WebAssembly, so the two
//! builds can be checked for identical output.

pub mod bench;
pub mod card;
pub mod chordnet;
pub mod consts;
pub mod cqt;
pub mod cues;
#[cfg(feature = "decode")]
pub mod decode;
mod detmath;
pub mod dj;
pub mod drums;
pub mod features;
pub mod grid;
pub mod json;
pub mod keychanges;
pub mod mix;
pub mod music;
pub mod np;
#[cfg(feature = "decode")]
pub mod opus;
pub mod resample;
pub mod rhythm;
pub mod segment;
pub mod spectral;
pub mod stages;
pub mod tempo_profile;
#[cfg(all(test, feature = "decode"))]
mod testaudio;

pub use features::Matrix;

pub const SR: u32 = 22050;

/// The crate version, so callers can tell which engine made a card.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Mono audio at 22,050 Hz from file bytes.
#[cfg(feature = "decode")]
pub fn load(bytes: Vec<u8>) -> Result<Vec<f32>, String> {
    let d = decode::decode(bytes)?;
    resample::try_resample(&d.samples, d.sr, SR)
}

/// Mono audio at 22,050 Hz from file bytes, with the loudness and mix measurements taken from the file's own
/// rate and channels (None if they changed part way through).
#[cfg(feature = "decode")]
pub fn load_mixed(bytes: Vec<u8>) -> Result<(Vec<f32>, Option<mix::Mix>), String> {
    let d = decode::decode(bytes)?;
    Ok((resample::try_resample(&d.samples, d.sr, SR)?, d.mix))
}

/// The file's rate, channels and length (decode::probe) as `{"rate", "channels", "seconds", "seeks"}` JSON:
/// `seeks` says whether decode_range seeks in it (Opus) for a stretch starting 2 s or more in.
#[cfg(feature = "decode")]
pub fn probe_json(bytes: Vec<u8>) -> Result<String, String> {
    let p = decode::probe(bytes)?;
    Ok(json::Json::obj()
        .with("rate", p.sr as i64)
        .with("channels", p.channels)
        .with("seconds", p.seconds)
        .with("seeks", p.seeks)
        .to_string())
}

/// The whole card for the audio. `beats_per_bar` (3 or 4) sets
/// the meter instead of detecting it. `drum_hits` are the optional drum model's hits (the server runs it).
pub fn analyze(y: Vec<f32>, beats_per_bar: Option<i64>, drum_hits: Option<drums::ModelHits>) -> card::Card {
    analyze_mixed(y, None, beats_per_bar, drum_hits)
}

/// As `analyze`, with the mix measurements `load_mixed` took from the file. Without them the mix stage measures
/// the mono 22,050 Hz audio instead (no width, nothing above 11 kHz).
pub fn analyze_mixed(
    y: Vec<f32>,
    mix: Option<mix::Mix>,
    beats_per_bar: Option<i64>,
    drum_hits: Option<drums::ModelHits>,
) -> card::Card {
    let mut ctx = stages::Ctx::new(y, beats_per_bar);
    ctx.drum_hits = drum_hits;
    ctx.mix = mix;
    stages::run(&mut ctx)
}

/// The card as TrackCard.to_dict() JSON; "source" is null (the caller knows the file).
pub fn card_json(y: Vec<f32>, beats_per_bar: Option<i64>, drum_hits: Option<drums::ModelHits>) -> String {
    analyze(y, beats_per_bar, drum_hits).to_json(json::Json::Null).to_string()
}

/// Drum model hits from a flat buffer: for each MODEL_LANES lane, its count n, then n onset seconds, then n
/// confidences. None for an empty buffer; an error if it is cut short.
pub fn parse_drum_hits(buf: &[f64]) -> Result<Option<drums::ModelHits>, String> {
    if buf.is_empty() {
        return Ok(None);
    }
    let mut hits: drums::ModelHits = Default::default();
    let mut i = 0;
    for lane in hits.iter_mut() {
        let n = *buf.get(i).ok_or("drum hits cut short")? as usize;
        let end = i + 1 + 2 * n;
        if end > buf.len() {
            return Err("drum hits cut short".into());
        }
        lane.0 = buf[i + 1..i + 1 + n].to_vec();
        lane.1 = buf[i + 1 + n..end].iter().map(|&c| c as f32).collect();
        i = end;
    }
    Ok(Some(hits))
}

/// The audio, its HPSS parts and every shared signal, by name (the names the Python engine's signals.py used).
pub fn signals(y: Vec<f32>) -> Vec<(&'static str, Matrix)> {
    let spec = spectral::stft(&y);
    let mag = spectral::magnitude(&spec, 1);
    let (harmonic, percussive) = spectral::hpss_from(&spec, &mag, y.len());
    let frames = spec.frames;
    drop(spec);
    let mut out = features::all(&y, &mag, frames, &percussive, SR as f64);
    let onset = out.iter().find(|(n, _)| *n == "onset_envelope").map(|(_, m)| m.data.clone()).unwrap_or_default();
    out.extend(rhythm_outputs(&onset, None));
    out.extend(chroma_outputs(&harmonic));
    out.splice(0..0, [("y", row(y)), ("harmonic", row(harmonic)), ("percussive", row(percussive))]);
    out
}

fn row(data: Vec<f32>) -> Matrix {
    Matrix { rows: 1, cols: data.len(), data }
}

fn frames_row(frames: &[usize]) -> Matrix {
    row(frames.iter().map(|&f| f as f32).collect())
}

/// What the core stage takes from the onset envelope: the 384-lag tempogram's mean (its periodicity check),
/// librosa's tempo and beats, the beats at `bpm` if given, and the onset frames. Frame numbers are stored as
/// floats (exact below 2^24).
pub fn rhythm_outputs(onset: &[f32], bpm: Option<f64>) -> Vec<(&'static str, Matrix)> {
    let (sr, hop) = (SR as f64, spectral::HOP);
    let n = onset.len();
    let tg = rhythm::tempogram(onset, 384);
    let mean = rhythm::tempogram_mean(&tg, 384, n);
    drop(tg);
    let (tempo, beats) = rhythm::beat_track(onset, sr, hop, None);
    let mut out = vec![
        ("tempogram_mean", row(mean.iter().map(|&v| v as f32).collect())),
        ("tempo", row(vec![tempo as f32])),
        ("beats", frames_row(&beats)),
        ("onsets", frames_row(&rhythm::onset_detect(onset, sr, hop))),
    ];
    if let Some(bpm) = bpm {
        out.push(("beats_at_bpm", frames_row(&rhythm::beat_track(onset, sr, hop, Some(bpm)).1)));
    }
    out
}

/// The harmonic part's tuning (in fractions of a 36-per-octave bin), its 12 x frames chroma and its
/// 36 x frames bass CQT.
pub fn chroma_outputs(harmonic: &[f32]) -> Vec<(&'static str, Matrix)> {
    let (sr, hop) = (SR as f64, spectral::HOP);
    vec![
        ("tuning", row(vec![cqt::estimate_tuning(harmonic, sr, 36) as f32])),
        ("chroma", cqt::chroma_cqt(harmonic, sr, hop)),
        ("bass_cqt", cqt::bass_cqt(harmonic, sr, hop)),
    ]
}

/// FNV-1a over the bits of each array: equal hashes mean bit-identical output.
pub fn fingerprint<'a>(arrays: impl IntoIterator<Item = &'a [f32]>) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for a in arrays {
        for v in a.iter() {
            for byte in v.to_bits().to_le_bytes() {
                h ^= byte as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
        }
    }
    h
}

/// A small C interface for the WebAssembly build: the page copies the file into memory from `tastr_alloc`,
/// calls `tastr_signals`, then reads each output through `tastr_out_name` / `_rows` / `_ptr` / `_len`.
pub mod ffi {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static OUT: RefCell<Vec<(&'static str, Matrix)>> = const { RefCell::new(Vec::new()) };
        static CARD: RefCell<String> = const { RefCell::new(String::new()) };
        /// The last tastr_decode_range's audio: interleaved frames, rate, channels.
        static PCM: RefCell<(Vec<f32>, u32, u32)> = const { RefCell::new((Vec::new(), 0, 0)) };
    }

    /// Decodes the `len` bytes at `ptr` and analyses them into a card. `beats_per_bar` is 3 or 4 to set the
    /// meter, 0 to detect it. Returns the card JSON's length in bytes (read it from `tastr_card_ptr`). If the
    /// audio could not be decoded it returns -(n + 1) instead, with the decoder's n-byte message at
    /// `tastr_card_ptr`.
    ///
    /// # Safety
    /// `ptr` must come from `tastr_alloc(len)` and hold `len` written bytes; it is freed here.
    #[cfg(feature = "decode")]
    #[no_mangle]
    pub unsafe extern "C" fn tastr_card(ptr: *mut u8, len: usize, beats_per_bar: i32) -> i32 {
        unsafe { tastr_card_hits(ptr, len, beats_per_bar, std::ptr::null(), 0) }
    }

    /// tastr_card with the optional drum model's hits: `hits_n` float64 values at `hits` (the caller keeps
    /// them), laid out as `parse_drum_hits` reads them; `hits_n` 0 for none. Malformed hits are an error, like
    /// audio that can't be decoded.
    ///
    /// # Safety
    /// As tastr_card; `hits` must point at `hits_n` readable float64 values (or `hits_n` be 0).
    #[cfg(feature = "decode")]
    #[no_mangle]
    pub unsafe extern "C" fn tastr_card_hits(
        ptr: *mut u8,
        len: usize,
        beats_per_bar: i32,
        hits: *const f64,
        hits_n: usize,
    ) -> i32 {
        guard(|| {
            let bytes = unsafe { Vec::from_raw_parts(ptr, len, len) };
            CARD.with(|c| c.borrow_mut().clear());
            let parsed = unsafe { read_hits(hits, hits_n) };
            match parsed.and_then(|h| load_mixed(bytes).map(|y| (y, h))) {
                Ok(((y, mix), h)) => {
                    finish(analyze_mixed(y, mix, meter(beats_per_bar), h).to_json(json::Json::Null).to_string())
                }
                Err(e) => fail(e),
            }
        })
    }

    /// The same from audio already decoded: `n` mono float32 samples at 22,050 Hz at `ptr`, which must come
    /// from `tastr_alloc(4 * n)` and is freed here. The server and the benchmarks use it to analyze audio they
    /// decoded themselves.
    ///
    /// # Safety
    /// `ptr` must come from `tastr_alloc(4 * n)` and hold `n` written floats.
    #[no_mangle]
    pub unsafe extern "C" fn tastr_card_f32(ptr: *mut u8, n: usize, beats_per_bar: i32) -> i32 {
        unsafe { tastr_card_f32_hits(ptr, n, beats_per_bar, std::ptr::null(), 0) }
    }

    /// tastr_card_f32 with the drum model's hits, as in tastr_card_hits.
    ///
    /// # Safety
    /// As tastr_card_f32 and tastr_card_hits.
    #[no_mangle]
    pub unsafe extern "C" fn tastr_card_f32_hits(
        ptr: *mut u8,
        n: usize,
        beats_per_bar: i32,
        hits: *const f64,
        hits_n: usize,
    ) -> i32 {
        guard(|| {
            let bytes = unsafe { Vec::from_raw_parts(ptr, 4 * n, 4 * n) };
            let y: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            drop(bytes);
            match unsafe { read_hits(hits, hits_n) } {
                Ok(h) => finish(card_json(y, meter(beats_per_bar), h)),
                Err(e) => fail(e),
            }
        })
    }

    /// The DJ analysis (dj.rs) of the `len` file bytes at `ptr`, as JSON; return value and buffer as tastr_card.
    ///
    /// # Safety
    /// As tastr_card.
    #[cfg(feature = "decode")]
    #[no_mangle]
    pub unsafe extern "C" fn tastr_dj(ptr: *mut u8, len: usize, beats_per_bar: i32) -> i32 {
        guard(|| {
            let bytes = unsafe { Vec::from_raw_parts(ptr, len, len) };
            match load(bytes) {
                Ok(y) => finish(dj_json(y, beats_per_bar)),
                Err(e) => fail(e),
            }
        })
    }

    /// Decodes the `len` file bytes at `ptr` from `start` seconds to `end` seconds (to the end of the file if `end`
    /// is negative), at the file's own rate and channels (decode::decode_range). Returns the number of frames;
    /// read the interleaved float32 samples (frames x channels of them) from `tastr_pcm_ptr` and the rate and
    /// channels from `tastr_pcm_rate` and `tastr_pcm_channels`, until the next call; `tastr_pcm_free` lets the
    /// memory go. An error returns -(n + 1) with an n-byte message at `tastr_card_ptr`, as tastr_card.
    ///
    /// # Safety
    /// As tastr_card.
    #[cfg(feature = "decode")]
    #[no_mangle]
    pub unsafe extern "C" fn tastr_decode_range(ptr: *mut u8, len: usize, start: f64, end: f64) -> i32 {
        guard(|| {
            let bytes = unsafe { Vec::from_raw_parts(ptr, len, len) };
            tastr_pcm_free();
            let end = (end >= 0.0).then_some(end);
            match decode::decode_range(bytes, start, end) {
                Ok(pcm) => match i32::try_from(pcm.frames()) {
                    Ok(n) => {
                        PCM.with(|p| *p.borrow_mut() = (pcm.samples, pcm.sr, pcm.channels as u32));
                        n
                    }
                    Err(_) => fail("range too long: decode it in parts".into()),
                },
                Err(e) => fail(e),
            }
        })
    }

    /// The samples of the last tastr_decode_range.
    #[no_mangle]
    pub extern "C" fn tastr_pcm_ptr() -> *const f32 {
        PCM.with(|p| p.borrow().0.as_ptr())
    }

    #[no_mangle]
    pub extern "C" fn tastr_pcm_rate() -> u32 {
        PCM.with(|p| p.borrow().1)
    }

    #[no_mangle]
    pub extern "C" fn tastr_pcm_channels() -> u32 {
        PCM.with(|p| p.borrow().2)
    }

    /// Lets the last tastr_decode_range's samples go.
    #[no_mangle]
    pub extern "C" fn tastr_pcm_free() {
        PCM.with(|p| *p.borrow_mut() = (Vec::new(), 0, 0));
    }

    /// The rate, channels and length of the `len` file bytes at `ptr` (decode::probe), without decoding the
    /// audio, as `{"rate", "channels", "seconds", "seeks"}` JSON (lib::probe_json); return value and buffer as tastr_card.
    ///
    /// # Safety
    /// As tastr_card.
    #[cfg(feature = "decode")]
    #[no_mangle]
    pub unsafe extern "C" fn tastr_probe(ptr: *mut u8, len: usize) -> i32 {
        guard(|| {
            let bytes = unsafe { Vec::from_raw_parts(ptr, len, len) };
            match probe_json(bytes) {
                Ok(j) => finish(j),
                Err(e) => fail(e),
            }
        })
    }

    /// The same from `n` mono float32 samples at 22,050 Hz, as tastr_card_f32.
    ///
    /// # Safety
    /// As tastr_card_f32.
    #[no_mangle]
    pub unsafe extern "C" fn tastr_dj_f32(ptr: *mut u8, n: usize, beats_per_bar: i32) -> i32 {
        guard(|| {
            let bytes = unsafe { Vec::from_raw_parts(ptr, 4 * n, 4 * n) };
            let y: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            drop(bytes);
            finish(dj_json(y, beats_per_bar))
        })
    }

    fn dj_json(y: Vec<f32>, beats_per_bar: i32) -> String {
        let mut opts = dj::DjOptions::default();
        if let Some(m) = meter(beats_per_bar) {
            opts = opts.with_beats_per_bar(m);
        }
        let mut out = String::new();
        dj::analyze_mono(y, &opts).to_json().write(&mut out);
        out
    }

    /// One benchmark step (bench.rs): `line_len` bytes of UTF-8 at `line` (`<op> key=value ...`) and `n` float64
    /// values at `data`, both kept by the caller. Returns the answer's JSON length (read it from
    /// `tastr_card_ptr`), or -(n + 1) with an n-byte error message there.
    ///
    /// # Safety
    /// `line` must point at `line_len` readable bytes and `data` at `n` readable float64 values (or `n` be 0).
    #[no_mangle]
    pub unsafe extern "C" fn tastr_bench(line: *const u8, line_len: usize, data: *const f64, n: usize) -> i32 {
        guard(|| {
            let line = unsafe { std::slice::from_raw_parts(line, line_len) };
            let data: &[f64] =
                if n == 0 || data.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(data, n) } };
            let res = std::str::from_utf8(line).map_err(|e| e.to_string()).and_then(|l| bench::call(l, data));
            match res {
                Ok(j) => finish(j.to_string()),
                Err(e) => fail(e),
            }
        })
    }

    /// Keeps `e` for `tastr_card_ptr` and returns -(its length + 1), the C interface's error code.
    fn fail(e: String) -> i32 {
        let n = e.len() as i32;
        CARD.with(|c| *c.borrow_mut() = e);
        -(n + 1)
    }

    /// Runs `f`, turning a panic into an error return instead of letting it unwind into the caller (undefined
    /// behaviour across `extern "C"`, an abort in practice). The native library is built with `panic = "unwind"`
    /// for this; the WebAssembly target always aborts on a panic, so there it changes nothing.
    #[cfg(test)]
    pub(crate) fn guard_for_tests(f: impl FnOnce() -> i32) -> i32 {
        guard(f)
    }

    fn guard(f: impl FnOnce() -> i32) -> i32 {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|p| {
            let what = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown".into());
            fail(format!("engine panicked: {what}"))
        })
    }

    fn meter(beats_per_bar: i32) -> Option<i64> {
        if beats_per_bar > 0 {
            Some(beats_per_bar as i64)
        } else {
            None
        }
    }

    fn finish(s: String) -> i32 {
        let n = s.len() as i32;
        CARD.with(|c| *c.borrow_mut() = s);
        n
    }

    /// # Safety
    /// `hits` must point at `n` readable float64 values, or `n` be 0.
    unsafe fn read_hits(hits: *const f64, n: usize) -> Result<Option<drums::ModelHits>, String> {
        if n == 0 || hits.is_null() {
            return Ok(None);
        }
        parse_drum_hits(unsafe { std::slice::from_raw_parts(hits, n) })
    }

    /// The crate version (engine-rs/Cargo.toml), as UTF-8 at the returned pointer; its length from
    /// `tastr_version_len`.
    #[no_mangle]
    pub extern "C" fn tastr_version() -> *const u8 {
        VERSION.as_ptr()
    }

    #[no_mangle]
    pub extern "C" fn tastr_version_len() -> usize {
        VERSION.len()
    }

    #[no_mangle]
    pub extern "C" fn tastr_card_ptr() -> *const u8 {
        CARD.with(|c| c.borrow().as_ptr())
    }

    #[no_mangle]
    pub extern "C" fn tastr_alloc(len: usize) -> *mut u8 {
        let mut v = Vec::<u8>::with_capacity(len);
        let p = v.as_mut_ptr();
        std::mem::forget(v);
        p
    }

    /// Decodes the `len` bytes at `ptr` and computes every signal. Returns how many outputs there are, or -1 if
    /// the audio could not be decoded.
    ///
    /// # Safety
    /// `ptr` must come from `tastr_alloc(len)` and hold `len` written bytes; it is freed here.
    #[cfg(feature = "decode")]
    #[no_mangle]
    pub unsafe extern "C" fn tastr_signals(ptr: *mut u8, len: usize) -> i32 {
        guard(|| {
            let bytes = unsafe { Vec::from_raw_parts(ptr, len, len) };
            OUT.with(|o| o.borrow_mut().clear());
            match load(bytes) {
                Ok(y) => {
                    let out = signals(y);
                    let n = out.len() as i32;
                    OUT.with(|o| *o.borrow_mut() = out);
                    n
                }
                Err(e) => fail(e),
            }
        })
    }

    fn with<T>(i: usize, f: impl Fn(&(&'static str, Matrix)) -> T, empty: T) -> T {
        OUT.with(|o| o.borrow().get(i).map_or(empty, f))
    }

    #[no_mangle]
    pub extern "C" fn tastr_out_name(i: usize) -> *const u8 {
        with(i, |(n, _)| n.as_ptr(), std::ptr::null())
    }

    #[no_mangle]
    pub extern "C" fn tastr_out_name_len(i: usize) -> usize {
        with(i, |(n, _)| n.len(), 0)
    }

    #[no_mangle]
    pub extern "C" fn tastr_out_rows(i: usize) -> usize {
        with(i, |(_, m)| m.rows, 0)
    }

    #[no_mangle]
    pub extern "C" fn tastr_out_ptr(i: usize) -> *const f32 {
        with(i, |(_, m)| m.data.as_ptr(), std::ptr::null())
    }

    #[no_mangle]
    pub extern "C" fn tastr_out_len(i: usize) -> usize {
        with(i, |(_, m)| m.data.len(), 0)
    }
}

#[cfg(test)]
mod tests {
    use super::ffi::*;

    #[test]
    fn a_panic_inside_the_c_interface_is_an_error_code() {
        // A drum-hit buffer can't panic, so call the guard the exported functions use through tastr_bench with
        // a line no op accepts (an ordinary error), then through a closure that panics.
        let line = b"no-such-op";
        let n = unsafe { tastr_bench(line.as_ptr(), line.len(), std::ptr::null(), 0) };
        assert!(n < 0);
        let n = super::ffi::guard_for_tests(|| panic!("boom"));
        assert!(n < 0);
        let msg = unsafe { std::slice::from_raw_parts(tastr_card_ptr(), (-n - 1) as usize) };
        assert_eq!(std::str::from_utf8(msg).unwrap(), "engine panicked: boom");
    }

    /// Copies `b` into memory from tastr_alloc, as a caller does.
    #[cfg(feature = "decode")]
    fn alloc(b: &[u8]) -> *mut u8 {
        let ptr = tastr_alloc(b.len());
        unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), ptr, b.len()) };
        ptr
    }

    #[cfg(feature = "decode")]
    fn message(n: i32) -> String {
        let s =
            unsafe { std::slice::from_raw_parts(tastr_card_ptr(), if n < 0 { (-n - 1) as usize } else { n as usize }) };
        String::from_utf8(s.to_vec()).unwrap()
    }

    #[cfg(feature = "decode")]
    #[test]
    fn the_c_interface_decodes_a_range_and_probes() {
        use crate::testaudio as ta;
        let pcm = ta::signal(2.0, 2);
        let (packets, pre_skip) = ta::encode(&pcm, 2);
        let ogg = ta::ogg(&packets, 2, pre_skip, 96_000);
        let n = unsafe { tastr_decode_range(alloc(&ogg), ogg.len(), 0.5, 1.0) };
        assert_eq!(n, 24_000);
        assert_eq!((tastr_pcm_rate(), tastr_pcm_channels()), (48_000, 2));
        let got = unsafe { std::slice::from_raw_parts(tastr_pcm_ptr(), 2 * n as usize) }.to_vec();
        let want = crate::decode::decode_range(ogg.clone(), 0.5, Some(1.0)).unwrap();
        assert_eq!(got, want.samples);
        // A negative end reads to the end of the file.
        assert_eq!(unsafe { tastr_decode_range(alloc(&ogg), ogg.len(), 1.5, -1.0) }, 24_000);
        tastr_pcm_free();
        assert_eq!((tastr_pcm_rate(), tastr_pcm_channels()), (0, 0));

        let n = unsafe { tastr_probe(alloc(&ogg), ogg.len()) };
        assert_eq!(message(n), r#"{"rate": 48000, "channels": 2, "seconds": 2.0, "seeks": true}"#);

        let junk = b"not audio".to_vec();
        let n = unsafe { tastr_decode_range(alloc(&junk), junk.len(), 0.0, -1.0) };
        assert!(n < 0 && message(n).starts_with("unrecognised audio"), "{}", message(n));
        assert!(unsafe { tastr_probe(alloc(&junk), junk.len()) } < 0);
        let n = unsafe { tastr_decode_range(alloc(&ogg), ogg.len(), 1.0, 0.5) };
        assert!(n < 0 && message(n).starts_with("bad range"), "{}", message(n));
    }

    #[cfg(feature = "decode")]
    #[test]
    fn a_malformed_mp4_is_an_error_code_not_an_abort() {
        let mut b = vec![0, 0, 0, 16];
        b.extend_from_slice(b"ftypM4A \0\0\0\0");
        b.extend_from_slice(&[0, 0, 0, 1]);
        b.extend_from_slice(b"moov");
        b.extend_from_slice(&u64::MAX.to_be_bytes());
        b.resize(100, 0);
        let len = b.len();
        let ptr = tastr_alloc(len);
        unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), ptr, len) };
        assert!(unsafe { tastr_card(ptr, len, 0) } < 0);
    }
}
