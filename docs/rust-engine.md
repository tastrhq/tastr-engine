# The Rust engine

> This write-up dates from when the engine lived inside the Tastr app's repository as `engine-rs/`. Paths that
> start with `tastr/` or `tests/`, and the `python` commands, belong to the app, which pins a commit of this
> repository and runs its own card tests against it. Here the crate is at the repository root.

A rewrite of the analysis engine in Rust (`engine-rs/`), so the server and the browser run the same code and
get the same numbers. The plan, its phases and the decisions behind it are in the plan doc (2026-10-31):
one crate built two ways (a native library for the server, WebAssembly for the page), phases P0 to P5 with a
gate at the end of each, and the Python engine kept as the reference until P5. Since P6 (2026-11-04) the Rust
engine is the only one: the Python engine is deleted, and the benchmarks and fitting scripts call Rust.

Decided so far: existing cards are left alone until someone re-analyzes them; Opus files, which symphonia
can't decode, were decoded by the server and analyzed by Rust from the samples until the engine read Opus itself
(2026-12-08, [Opus, ranges and probing](#opus-ranges-and-probing)).

## Status

| Phase | What | State |
|---|---|---|
| P0 | Decode, resample, STFT and HPSS; native and WebAssembly bit-identical | Done (below) |
| P1 | The other shared signals (mel, MFCC, RMS, onsets, filters, drum envelopes); speed and memory | Done (below) |
| P2 | CQT and chroma, beat tracker, tempogram, Ward clustering | Done (below) |
| P3 | The stages, and cards from Rust | Done (below) |
| P4 | Switch-over behind a flag, full benchmarks | Done (below) |
| P5 | Retire the Python engine from the analysis path | Done (below) |
| P6 | The remaining benches score Rust; the Python engine deleted | Done (below) |

## Layout

```
engine-rs/
  src/dj.rs          the library API for other programs: BPM, beats, downbeats, meter, key and sections from
                     interleaved PCM or a file, running only the core and sections stages (see "Using the
                     engine as a library")
  src/grid.rs        the DJ beat grid: each tracked beat moved onto its attack (an energy-ratio onset function at
                     sample resolution), a line fitted through them, more anchors where the tempo changes; the core
                     stage runs it and stores it in extras["core.grid"]. When the tempo profile has separate
                     tempos, each part gets its own line, and the change goes on the first beat of the new one:
                     the split where the beats before it are hit as usual for the old part and those after it as
                     usual for the new
  src/decode.rs      audio bytes -> mono f32 (symphonia: WAV, AIFF, FLAC, MP3, AAC/M4A, Apple Lossless, Ogg Vorbis,
                     and Opus in Ogg, WebM and Matroska through opus.rs), with the M4A edit list honoured
                     (symphonia ignores it), HE-AAC read through its AAC-LC core (aac_core_config), and
                     MP3s whose ID3v2 tag has a compressed frame read past the tag (symphonia 0.5 refused
                     them; 8 of FMA Keys' 695); decode_range (a stretch at the file's own rate and
                     channels) and probe (rate, channels, length without decoding)
  src/opus.rs        Opus packets -> f32 at 48 kHz (the opus-decoder crate), with OpusHead's pre-skip and gain
  src/resample.rs    our own rational-ratio Kaiser-sinc resampler, shaped like soxr HQ
  src/mix.rs         loudness (LUFS, loudness range, true peak) and mix measurements (third-octave balance,
                     stereo width) from the decoded file at its own rate and channels, fed packet by packet
  src/spectral.rs    STFT, inverse STFT and HPSS, step by step as librosa 1.0 does them
  src/features.rs    mel filter banks, power_to_db, MFCC, RMS, onset strength, spectral centroid, the kick- and
                     air-band flux, log mel, the drum lanes' band envelopes (Butterworth + sosfiltfilt), and
                     the whole-track band and sound-character scores
  src/cqt.rs         librosa's CQT (wavelet filters, one octave at a time), tuning estimate and CQT chroma; the
                     bass CQT
  src/rhythm.rs      the onset tempogram, librosa's tempo estimate, its dynamic-programming beat tracker and
                     onset peak picking
  src/segment.rs     librosa.segment.agglomerative: Ward clustering where only neighbouring bars may merge
  src/stages/        the card stages, one file each: core, sections, tags, suggestions, views, mix,
                     mixability; mod.rs holds the shared signals (Ctx) and runs the stages in order
  src/drums.rs       the drum lanes: semi-adaptive NMF, unmixing, kick/tom, snare/clap/perc and closed/open
                     hat; with the optional ADTOF drum model, the hits the server hands in (set_model)
  src/music.rs       key model, confidence calibration, modes, chord matching, roman numerals
  src/keychanges.rs  key changes within a track: the key model bar by bar, then a pass that picks one key
                     signature per stretch of at least 8 bars; the sections stage stores them
  src/chordnet.rs    the chord model (ChordMini's ChordNet, weights in src/models/chordmini.bin as half floats):
                     its CQT input, the forward pass in fixed-order f32, and Viterbi decoding onto beat cells
  src/card.rs        the card, written as the same JSON as TrackCard.to_dict(); src/json.rs is its writer
  src/consts.rs      the key model's weights and the calibration tables, the only copy; written by
                     tastr.engine.bench.train_key and calibrate (bench/consts_rs.py)
  src/np.rs          numpy's pairwise float sums, round-half-even, percentiles and friends, where results
                     depend on them
  src/detmath.rs     sin, cos, pow, ... for the whole binary, from the pure-Rust libm crate
  src/lib.rs         load(bytes), signals(y), analyze(y) and card_json(y); a small C interface for the
                     WebAssembly build (tastr_signals, tastr_card), the benchmarks (tastr_bench), and
                     decoding without a card (tastr_decode_range, tastr_probe)
  src/bench.rs       the steps the benchmarks call on their own inputs (spectrograms, chroma, drum loops)
  src/main.rs        `tastr-engine <file> [out dir]`: the native build as a command; writes every output as
                     <name>.f32 plus manifest.json ({name: [rows, cols]}). `rhythm`, `chroma` and `ward`
                     subcommands run one step on a .f32 input, to compare it with librosa on the same input;
                     `card <file> <out.json> [beats per bar]` writes the whole card; `dj <file> [beats
                     per bar]` prints the DJ result as JSON; `range <file> <start> <end|end> <out.f32>` and
                     `probe <file>` decode a stretch or read the length
  run-wasm.mjs       the same through the WebAssembly build, under Node
  .cargo/config.toml WebAssembly SIMD on (same bits, faster)
  tools/export_chordmini.py  rebuilds src/models/chordmini.bin from ChordMini's checkpoint (numpy only; the
                     file's format is in its docstring), so the chord weights can be checked against their source
tests/test_rust_engine.py   native vs WebAssembly bit for bit; every signal, beats, chroma and Ward vs librosa
                            (tests/librosa_ref.py); cards vs tests/golden/; the bench steps on synthetic inputs
tastr/engine/rust.py        the native library through ctypes (tastr_card, tastr_card_f32, tastr_bench), STAGES,
                            and where the WebAssembly build is and its id
tastr/engine/browser_card.py  checks a card the browser made (TASTR_BROWSER_ENGINE)
tastr/web/static/engine.js  the worker that runs the WebAssembly card in the page
tastr/cloud/rust_image.py   builds the native library into the Modal images
tests/test_rust_switch.py   the switch, the fallbacks, browser card checks, the upload path
```

Build both and run the tests:

```
cargo build --release
rustup target add wasm32-unknown-unknown
cargo build --release --lib --target wasm32-unknown-unknown
cargo test --release --lib
```

CI builds both on every pull request (about 50 s from clean, less with the cache); see [ci.md](ci.md).

## Using the engine as a library

Other Rust programs can run the engine on their own machine, for example a DJ tool that wants BPM, beats, key
and sections. `src/dj.rs` is the API for that (since 0.5.0); [README.md](../README.md) has the example and the
licence notes.

- **Add it** from crates.io (`tastr-engine = "0.13"`), or as a git dependency pinned to a tag: `tastr-engine = { git =
  "https://github.com/TastrHq/tastr-engine", tag = "v0.13.2" }`.
  Callers that decode audio themselves (ffmpeg, a DAW) can add `default-features = false` to leave out the
  `decode` feature and Symphonia.
- **Call it** with interleaved PCM at any rate and channel count, `dj::analyze_pcm(&samples, 44_100, 2,
  &DjOptions::default())`, or with file bytes, `dj::analyze_file(bytes, &opts)`. Channels are averaged and the
  audio resampled to 22,050 Hz, as for a card. `DjOptions::default().with_beats_per_bar(3)` sets the meter;
  `.with_grid(GridMode::Constant)` (since 0.6.1) keeps one tempo and beat phase for the whole track.
- **What comes back:** `DjResult` with the BPM (two decimals) and how likely it is right, the half and double
  alternatives, every beat and downbeat, the meter, the key (with Camelot and how likely it is right), the
  sections and the loudness, and since 0.6.0 `grid`, the DJ beat grid: BPM to three decimals, the first beat
  and first downbeat to a tenth of a millisecond, an anchor per tempo and how well the attacks fit it
  (`grid.rs`; [bench.md, DJ beat grid](bench.md#dj-beat-grid)), and suggested cue points. The card stores the same grid
  ([bench.md, The grid on the card](bench.md#the-grid-on-the-card)). The tracker's answers
  are the card's own for the same audio (a unit test checks). The struct is `#[non_exhaustive]`, so later
  versions can add fields without breaking callers.
- **Cue points** (`cues`, since 0.6.0; `src/cues.rs`): up to 16, each on a downbeat with its bar number, a kind
  and a 0 to 1 score. `start` is bar 1 after any silence at the start (Rekordbox's auto cue, but on the bar
  instead of the first beat). Every section start gets a `section` cue. `drop` is the biggest energy rise after
  a low stretch and `mix_out` the phrase start where the energy falls into the outro (or 32 bars from the end
  when it never does); both sit on the phrase grid, 4-bar steps counted from `start`, and stand for a section
  start within 2 bars of them. `phrase` cues mark other phrase starts where the energy changes, at least 8 bars
  from any other cue. In the DJ result they sit on `grid` (each moved to its nearest grid beat); the card has the tracker's times, in `extras["sections.cues"]`; the app doesn't show them. How well
  they match: [bench.md](bench.md#cue-points).
- **Energy and vibe tags** (since 0.6.1): `energy`, the whole track's energy from 0 to 1, and `tags`, the vibe
  tags scoring at least 0.2 with their scores, high to low. Both are the card's own (`core.energy`, `tags`; a
  unit test checks), and [vibes.md](vibes.md) says how they're made and how well they match listeners' labels.
  Each section already has its own `energy`.
- **From the command line:** `tastr-engine dj song.mp3` prints the same as JSON.
- **Limits:** `beat_times` sit on the analysis frame grid (hop 512 at 22,050 Hz, about 23 ms); use `grid` for
  DJ work. Downbeats (and so `first_downbeat`) are right on about two thirds of songs (GTZAN, see
  engine-report.md). The API may still change before 1.0; pin a tag.
- **Benchmarks** call it through the native library too (`tastr_dj`, `tastr_dj_f32`; `rust.dj_from_file`), so
  `tastr bench` scores the grid on every dataset with beat labels.
- **Speed:** it runs only the core, sections and tags stages (tags only applies rules to numbers the others made) and skips the bass CQT, which only the suggestions read.
  A 4-minute track took 4.4 s against 5.0 s for the whole card (one core, release build, 2026-11-21); most of
  the time is the shared signals (HPSS, CQT) both need.

## Key changes within a track

Since sections 0.3.0 the card lists the places where the key changes, in `extras["sections.key_changes"]`. Each
entry has the bar where the new key starts (`bar`, from 1), its time (`start`, in seconds), the new key (`key`,
such as "E major", and `camelot`), the key before it (`from`, `from_camelot`) and `score`, how clearly the change
won (0 to 1). The list is empty when the key holds or the track has no key. The card's own `core.key` stays the
key of the whole track. The DJ API doesn't return the changes yet.

`src/keychanges.rs` makes the list in four steps:

1. **Scores per bar.** The key model (`music::key_probs`) reads each bar's chroma. A bar whose harmonic part is
   20 dB below the loud bars', or that is at least 85% percussive, gives no evidence.
2. **One signature per stretch.** A key and its relative minor share a signature: one number on the Camelot
   wheel. A semi-Markov Viterbi pass picks the stretches. Each stretch is at least 8 bars long, each change costs
   6 nats of log probability, and the next signature must be at least two steps around the wheel away. A move to
   a neighbouring number (C major to G major) shares six of seven notes, so it doesn't count as a change.
3. **Clear wins only.** On each side of a change, the voiced bars must favour their own signature by at least
   0.25 in probability on average, and each side needs at least 4 voiced bars. Otherwise the weakest change is
   dropped, and the check runs again.
4. **Snap to sections.** A change within 2 bars of a section start moves onto it, unless the move would leave a
   stretch shorter than 8 bars or a change next to it no longer clear by the rules in step 3.

Within a signature, the key named is the one (major or relative minor) that the stretch's bars favour. The tuning
numbers were picked on synthetic chord tracks in the unit tests, on the cautious side: there is no labelled
key-change dataset to fit them on, and a missed change costs less than a false one.

## Intro and outro mixability

The `mixability` stage (`src/stages/mixability.rs`) measures how clean a track's two ends are to mix on. It reads the
mono signal and needs no other stage. Its result is `extras["mixability"]`:

| Field | What it says |
|---|---|
| `intro_beat`, `outro_beat` | How steady a kick the first and the last 16 s have, 0 to 1. It is the best autocorrelation of the attacks between 35 and 150 Hz at 80 to 150 BPM, lowered when the kick is weak or covers only part of the 16 s. From 0.5 up the beat is clean enough to mix on |
| `fade_in`, `fade_out` | The level ramps by at least 10 dB over at least 4 s at that end |
| `leading_silence_s`, `leading_silence` | Seconds before the first 50 ms louder than -50 dBFS, and whether that is more than 2 s |
| `mixed_cut` | Both ends start and stop at full level, as in a track cut out of a continuous mix |
| `intro_end_s`, `outro_start_s` | Where the track first is full and where it last stops being so; null when no 8 s stretch is full. Full means at least 40% of the level of the track's middle half and, if the middle has treble, at least 60% of its share of power above 4 kHz |
| `drop_s` | The first jump into a full stretch after at least 6 s that aren't full; null without one |
| `score` | 0 to 1: the two beats and the length (up to 6 minutes) add to it; a fade, a cut and leading silence take from it |

The thresholds were set on made-up audio and haven't been fitted on real tracks. The engine sees only the audio: a
program that knows the title can also treat "(Mixed)" in it as a cut.

## Opus, ranges and probing

Added 2026-12-08, so a program using the engine needs no ffmpeg for the formats music sites send.

- **Opus.** symphonia 0.6.1 demuxes Opus from Ogg and (with its `mkv` feature) WebM and Matroska, and hands
  out the packets with the stream's OpusHead header, but has no Opus decoder (a pure-Rust one is an open pull
  request there). `opus.rs` decodes the packets with the `opus-decoder` crate (pure Rust, no `unsafe`, MIT OR
  Apache-2.0) at 48 kHz, drops the header's pre-skip (symphonia leaves it to the decoder) and applies its output
  gain. The crate as published decodes at only about three times real time (54 s for a 3-minute stereo song,
  against 1.5 s for libopus): its inverse MDCT does a plain DFT and computes a sine and a cosine for every term.
  The engine's own builds use a copy in `vendor/opus-decoder` (`[patch.crates-io]` in `Cargo.toml`) with a real FFT
  there ([Opus speed](#opus-speed)): the same song decodes in about 0.7 s. crates.io ignores the patch, so a program
  that takes the engine from there gets the slower original. The copy also lets packets over 1500 bytes through (the crate refused them, though Opus
  limits only each frame, to 1275 bytes), and the engine refuses Opus with more than two channels, since the
  crate's multistream decoder doesn't parse Opus's self-delimiting framing. A packet the decoder refuses is
  concealed (its packet loss concealment, for as long as the packet's own TOC says), so the audio after it keeps its
  time. Ogg's last page trims the padding at the end. In WebM and Matroska the last block's `DiscardPadding` marks
  it; symphonia reads that element but doesn't pass it on, so `decode.rs` reads it itself (`mkv_end_padding`:
  a walk over element headers only, into the Segment and its Clusters and past everything else by size, a few
  milliseconds for an hour-long file) and trims it from the last packet. A file it can't walk to the end, such
  as one cut off part way, keeps its padding (at most one packet, 20 ms) as before. Opus in MP4 is refused: symphonia's MP4 reader lost the
  start of the track in a test file, and no site we fetch from sends it.
- **Checked against libopus** (ffmpeg 6.1.1 with `-c:a libopus`) on files ffmpeg made from tones, pink noise
  and beeps: stereo 24, 64, 128 and 160 kbit/s in WebM, Ogg and Matroska, mono 24 and 32 kbit/s, and SILK
  (VoIP mode) at 16 kbit/s. Every sample is within 3.05e-5 (one 16-bit step) of libopus, at the same offset; the
  lengths match exactly for Ogg, and for WebM and Matroska too since the end padding is trimmed (2026-12-16).
- **Native vs WebAssembly:** the decoded audio, the stretch from `range`, `probe` and the whole card were
  byte-identical on all those files, and on MP3, AAC, Vorbis (Ogg and WebM) and FLAC in Matroska.
  A second set of files (2026-12-31) found an exception: mono at 16 to 28 kbit/s in Opus's hybrid mode (SILK and CELT
  together) is up to 5% of full scale off libopus in some 20 ms packets, mostly at sharp attacks. Stereo and higher
  bitrates are within one step.
- **Files read before are unchanged:** the signals' fingerprint and the card for MP3 (44.1 and 48 kHz), AAC,
  Vorbis, FLAC and WAV are the same bits as before the change, so no stage version moved.
- **`decode_range(bytes, start, end)`** gives the frames from `start` to `end` seconds (or to the end) at the
  file's own rate and channels, interleaved, with the same trims as a whole decode (MP3 gapless, the M4A edit
  list, Opus pre-skip). It keeps only the range, so a stretch near the end of a three-hour file never holds the
  whole file. Other codecs decode from the start of the file (sample-exact; they decode fast enough that it costs
  little), and mixed down the range is exactly the samples `decode` gives.
- **Opus ranges seek.** Decoding Opus from the start cost about 2.4 s per minute of audio before the stretch
  when this was added (about 0.25 s since the FFT), so an Opus range that starts 2 s or more into the file reads the packets before it
  without decoding them, counting each one's frames from its table of contents (a 30-minute file's take about
  0.05 s), and starts a fresh decoder at the last packet 500 ms or more before the start. Those 500 ms let the
  decoder settle and are dropped with the rest before the start. RFC 7845 asks for at least 80 ms, but on the
  test signal 80 ms still left the samples 6% of the peak off a decode from the start, 160 ms 0.4%, 250 ms 0.02%
  and 500 ms none. Counting frames is exact in Ogg and WebM alike; a first try with symphonia's seek placed
  WebM stretches by the container's millisecond timestamps, and an ffmpeg-made file landed 1 ms off. If a
  packet's length can't be read, the range decodes from the start as before. A 30 s stretch near the end of a
  30-minute Opus file took 1.3 to 2.0 s instead of 85 to 96 s on a cloud machine, at most one 16-bit step
  (3.05e-5) from the decode from the start, and mostly the same bits. Ranges starting before 2 s still decode
  from the start and are the same bits as before.
- **`probe(bytes)`** adds up the packets' durations without decoding them: Opus from each packet's TOC byte,
  the rest from the demuxer's durations less MP3's declared delay and padding and the M4A edit, decoding only
  packets that come without a duration (Matroska's other codecs). It matched the decoded length exactly for
  WAV, FLAC, MP3, AAC and Ogg Opus, and was 7 ms short for Ogg Vorbis. It also says whether `decode_range` seeks in the file (`seeks`: true for
  Opus), so a caller can decode several stretches far apart one by one instead of in one long run.
- **Size:** the WebAssembly file grew from 7.31 MB to 7.73 MB (the Opus decoder, the Matroska demuxer and the
  new calls), release build.

### Opus speed

The decoder's inverse MDCT ran a plain DFT, whose work grows with the square of its size. A first patch (2026-12-08)
kept its sines and cosines in tables; the second (2026-12-31) replaced it with an f64 FFT from rustfft's scalar planner,
the one the rest of the engine uses. CPU seconds on a cloud machine for a 3-minute synthetic stereo track (Opus at
160 kbit/s, MP3 at 256 kbit/s), best of 2 or 3 runs:

| | Opus, tables | Opus, FFT | MP3 |
| --- | --- | --- | --- |
| Decode | 8.0 | 0.7 | 0.2 |
| Whole card | 15.9 | 6.6 | 7.4 |
| Decode, WebAssembly | 8.7 | 1.3 | |

- **Samples:** checked on 14 synthetic files (stereo and mono, 16 to 160 kbit/s, frames of 2.5 to 60 ms, Ogg, WebM and
  Matroska) and 8 pieces of real music at 160 kbit/s. At most 4.8% of samples moved, none by more than one 16-bit
  step. On the music the mean error against libopus fell from about 1.2e-6 to 1.1e-8.
- **Cards:** the waveform and spectrogram images change by a few bytes, and a few drum velocities, accents and
  energies by 0.001. One piece of music changed more: a tom hit went from 0.90 to 0.70 and a kick from 0.14 to 0.16.
  All 8 pieces now get the card that libopus's own decode gives, apart from a few bytes of the images; before, up to
  11 fields differed. So no stage version moved.
- **Native vs WebAssembly:** the whole decode, a stretch, the length and the card are the same bytes on all 22 files.

## How the two builds stay identical

- **One implementation of every maths function.** Rust's `f64::sin()` calls the C library: glibc on a Linux
  server, a Rust port of musl's maths in WebAssembly. They differ in the last bit now and then. symphonia's
  MP3, AAC and Vorbis decoders build tables with them, and the first P0 run had WAV and FLAC identical but MP3
  off by one rounding step in half the samples. `detmath.rs` now defines `sin`, `cos`, `pow`, `sincos` and the
  rest for the whole binary from the `libm` crate, so every caller, dependencies included, uses one version.
  The test checks the native build imports none of them from the system.
- **No run-time SIMD choice.** symphonia is built without its SIMD features, rustfft through its scalar
  planner, and the resampler is ours, because resampling crates pick AVX code on a server and none in a
  browser, and those round differently.
- **Fixed order of operations.** No parallel sums; the summation order is the same in both builds. Where a
  sum is worth vectorising (the resampler's dot product), it is written as eight explicit running sums added
  in a set order, so SIMD (on with `+simd128` for WebAssembly, SSE2 natively) can't change the result.
- **Checked, not assumed.** The test decodes WAV, MP3, AAC, Vorbis and FLAC through both builds and compares
  the bytes of the audio, harmonic and percussive parts.
- **Opus too.** The `opus-decoder` crate's float maths runs in a fixed order with no run-time SIMD choice, its
  sines and cosines come from `detmath.rs` like symphonia's, and it rounds its output to 16 bits. The tests
  workflow encodes Opus in Ogg and WebM at test time and compares the native and WebAssembly builds on it (the
  decoded stretch, the length and the whole card), byte for byte.

## What P0 measured (2026-10-31)

On a 4-CPU container, with synthetic tracks (a 124 BPM loop plus a noise floor, 44.1 and 48 kHz stereo),
Node 22 for WebAssembly:

- **Bit-identical:** WAV (16-bit, float), FLAC, MP3, AAC (M4A) and Ogg Vorbis, at 22.05, 44.1 and 48 kHz:
  every sample of the audio and both HPSS parts. Opus is refused ("unsupported codec"), as planned.
- **HPSS against the Python engine** on the same input audio: within 2e-7 of the peak (about 140 dB SNR),
  the same agreement as the browser's JavaScript HPSS.
- **Decoding and resampling against librosa.load:** same length and alignment for WAV, FLAC, MP3 and Vorbis;
  76 dB SNR overall, -110 dB or better below 10 kHz. The differences sit in the top kilohertz, where our
  filter and soxr's roll off differently. A first filter cut off at 95% had 54 dB; shaping it like soxr HQ
  (flat to 91.3% of Nyquist, 120 dB down at Nyquist) brought it to 76 dB.
- **AAC:** symphonia trims less of the encoder's padding than ffmpeg does, so our audio is 512 samples
  (23 ms) later and 512 longer than librosa's. To fix in P1 (honour the M4A's edit list).
- **The card:** analyzing a 63 s MP3 with the Rust audio and harmonic part (through the browser-signals path,
  so int16 on the way) gave the same BPM, key, energy, loudness, downbeats, sections and tags as the Python
  engine; one feature moved (swing confidence 0.764 to 0.766).
- **Speed, 3-minute track:** native 3.0 s single-threaded (decode 0.1 s, resample 1.1 s, HPSS 1.9 s), the
  Python engine about 3.4 s (load 0.4 s, HPSS 3.0 s). WebAssembly in Node 7.8 s. Our resampler is the slow
  part (about 360 taps an output sample against soxr's FFT method); then the median filters and the two
  inverse STFTs. All of it can go faster in P1 without changing results: the medians and STFT frames are
  independent of each other, so they can run on several threads without changing a bit.
- **Size:** the `.wasm` is 1.5 MB, 0.58 MB gzipped, before any size tuning.
- **Memory:** about 385 MB at peak for 3 minutes, native or WebAssembly, the same as the Python engine
  (about 130 MB a minute). The spike keeps whole spectrograms and several copies; streaming the STFT through
  the medians should cut this a lot, and that is what could lift the 12-minute upload cap.

The P0 gate (identical builds, measured speed, size and memory) is met. Speed and memory are no better than
Python yet, which P1 needs to change before the browser path is worth turning on.

## What P1 measured (2026-10-31)

Same machine and tracks as P0.

- **Every shared signal against the Python engine**, on the same audio: onset envelope, RMS, MFCC, spectral
  centroid, the 96-band percussive mel, kick-band and air-band flux, and the 128-band log mel all within
  5e-7 of their peak (float32 rounding: only summation order and the maths library differ). The drum band
  envelopes (dB) within 0.001 dB wherever the band is louder than -80 dB; near digital silence (-135 dB)
  HPSS's 1e-7 differences become up to 0.5 dB, which the burst and ring measures never look at.
- **Native vs WebAssembly:** every output bit-identical on WAV (16-bit and float), FLAC, MP3, AAC and Vorbis,
  at 22.05, 44.1 and 48 kHz, with WebAssembly SIMD on.
- **AAC:** decoding now reads the M4A's edit list (skip 1,024 priming samples, then play the stated length),
  so the audio lines up with the WAV it was encoded from to the sample and ends within 10 samples of it.
  librosa (through ffmpeg) keeps the padding at the end, so AAC tracks are now slightly shorter than the
  Python engine's.
- **The card:** analyzing the 63 s MP3 and AAC test tracks from the Rust audio and harmonic part gave the same
  BPM, key, downbeats, sections and tags; brightness moved by 0.002 on the AAC and swing confidence by 0.002.
- **Speed, 3-minute MP3, everything above:** native 2.9 s (decode and resample 0.5 s, signals 2.4 s), single
  threaded; WebAssembly in Node 4.9 s. The Python engine takes 5.3 s for the same signals (load 0.6 s, the
  signals 4.7 s), and its process peaked at 770 MB. The resampler went from 1.1 s to 0.4 s with the fixed-order lanes;
  WebAssembly SIMD took the browser build from 6.5 s to 4.9 s.
- **Memory, 3 minutes, everything above:** 200 MB at peak natively, 207 MB in WebAssembly (P0 was 385 MB for
  HPSS alone). HPSS now runs frame by frame after its time medians, inverse STFTs included, and the
  percussive part's mel spectrograms are made without keeping its STFT. That is about 67 MB a minute against
  the Python engine's 130, so the 12-minute upload cap could roughly double once the Rust engine is in use.
- **Size:** 1.7 MB `.wasm`, 0.64 MB gzipped.

Still to do for speed (none of it changes results): the median filters and STFT frames are independent of
each other and could run on several threads natively; the time medians could stream too, which would bring
memory down to a few spectrogram columns plus the audio.

## What P2 measured (2026-10-31)

Same machine as P0 and P1, plus 30 real tracks: a random sample of the Beatport EDM Key previews (Zenodo
1101082, read straight out of the zip with ranged requests, about 44 MB; not kept).

- **Tempo, beats and onsets:** given the same onset envelope, librosa's tempo, beat frames (with and without a
  given BPM, as core's 1.5x re-track uses) and onset frames come out identical on the synthetic tracks and on 12
  real ones; the 384-lag tempogram mean is within 3e-8. Getting there meant copying numpy's and numba's
  precision choices exactly: the onset normalisation uses numpy's float32 pairwise sums, the beat tracker's
  local score accumulates in float32 and its dynamic program in float64, and peak picking takes numba's float32
  mean and compares in float64. librosa's local score also skips one term at the window's end (its loop bound
  stops one short); ours does too.
- **Ward clustering:** the same section boundaries as `librosa.segment.agglomerative` on 300 random cases,
  including exact repeats, which test the tie-breaking (scikit-learn's heap order of (cost, i, j)).
- **Tuning, chroma and the bass CQT:** the same tuning estimate, chroma within 1e-4 (7e-6 on a real track), the
  bass CQT within 1e-4 of its peak in the top octave and 7e-4 in the lowest. What's left is the resampler:
  every octave below the top one is computed from audio halved (or, for the bass CQT, cut 16 times) by our
  soxr-shaped filter instead of soxr itself. The two differ only near each halved band's top, where no filter
  of the next octave reaches, so it shows up as small level differences, not different notes.
- **The cards:** all 30 tracks analyzed by the Python engine with librosa's chroma, bass CQT, tempo, beats,
  onsets and Ward swapped for the Rust steps gave exactly the same cards as the Python engine alone: every BPM,
  key, confidence, downbeat, section, tag and feature. So on this sample, key (MIREX 0.537, 24 scored tracks),
  tempo (15 with a Beatport BPM, 80% within 4%) and sections are unchanged, not merely within a point.
- **Speed, 3-minute track:** tuning, chroma and the bass CQT 1.24 s against librosa's 2.0 s; tempo, beats and
  onsets 0.2 s against 0.35 s. Everything so far (decode through chroma and beats) takes 3.9 s natively,
  single-threaded, against about 7.6 s for the same work in the Python engine; 8.1 s in WebAssembly under Node.
  Most of the CQT's time is resampling (our filter computes every tap; soxr uses FFTs), the first place to
  speed up, and it can do so without changing a bit.
- **Memory:** unchanged at about 200 MB at peak for 3 minutes; the CQT keeps only magnitudes.
- **Native vs WebAssembly:** every output, the new ones included, bit-identical on WAV, FLAC, MP3, AAC and
  Vorbis. Ward isn't in the WebAssembly outputs yet (it needs the bar features, which come in P3); it uses only
  float64 add, subtract, multiply and divide, which IEEE 754 makes identical everywhere.

How the card check ran: a scratch script replaced `librosa.feature.chroma_cqt`, `librosa.cqt` (the bass call),
`librosa.beat.beat_track`, `librosa.feature.tempogram`, `librosa.onset.onset_detect` and
`librosa.segment.agglomerative` with calls to the binary's step commands, then ran `tastr bench beatport-key`,
`tastr bench beatport-tempo` and `analyze_file` on the 30 tracks, with and without the swap. P3 moves the stages
themselves into Rust; the full benchmarks run at P4, on Modal as usual.

## What P3 measured (2026-10-31)

Same machine and the same 30 Beatport previews as P2, plus the synthetic tracks.

- **The cards, same audio in:** each track decoded once by the Python engine, then the identical samples
  analyzed by `run_pipeline` and by `tastr-engine card`. On all 30 tracks and on synthetic tracks at 128 and
  174 BPM the two cards are equal in every field: BPM, key, confidences, beats, downbeats, meter, sections and
  their letters and labels, tags and every vibe score, features, every suggestion's title, body and data
  (drum patterns and velocities, bass loops and per-section beats, chord loops), the energy series and the
  waveform. The one field that isn't byte-equal by design is the spectrogram PNG (deflated with miniz_oxide,
  not zlib); decoded, its pixels match except for 1 or 2 of 144,240 on 8 tracks, one 4-level step where the
  4096-point FFT's last bit tips a rounding.
- **The one difference found:** on a synthetic 90 BPM track, one beat lands a frame apart, which moves
  `swing_confidence` from 0.209 to 0.218. The track's tempo is exact in frames, so the regularised grid falls
  on x.5 frames and rounds either way depending on the last bit of the line fit (numpy's `polyfit` solves it
  with LAPACK's SVD, ours in closed form). Real tracks don't sit on exact halves; none of the 30 did.
- **The measured shift, Rust decoding too:** analyzing the MP3s end to end in Rust (our decoder and
  soxr-shaped resampler instead of librosa's) against the Python cards: BPM, key, meter and bass loops agree on
  30 of 30, scale and first downbeats on 29, sections on 28 (one boundary moved by 2 bars, one section's label
  changed between verse and breakdown), tags on 28, chord loops on 27, every drum lane's pattern on 20, and
  energy to the third decimal on 16 (the others off by 0.001 or 0.002). The drum patterns are the most
  sensitive: a step whose strength sits on the 0.5 or 0.72 cut-off flips between `.`, `o` and `x`.
- **Native vs WebAssembly:** the card JSON is byte-identical (WAV, MP3, FLAC, and the 30 tracks spot-checked).
- **Speed and memory, 3-minute MP3, whole card:** native 6.3 s single-threaded (decode 1.2 s, analysis
  5.1 s) against 7.3 s for the Python engine; WebAssembly under Node 10.0 s, with 207 MB of memory at the end
  (77 MB for a 1-minute track). The NMF behind the drum lanes is about 1 s of the native time.
- **The ADTOF drum model** (optional, server only, needs PyTorch) isn't ported: the server runs it on the file
  (`engine/__init__.py` `_drum_model_hits`) and passes its hits to `tastr_card_hits` / `tastr_card_f32_hits`.
  Rust then puts them into the kick, tom and closed-hat lanes and adds the cymbal lane, as `drums.model_lanes`
  does (P3 checked the two cards matched; tests/golden/ holds the card with model hits now). The browser never
  runs it.
  `TASTR_METER` isn't read: the caller passes the meter (`beats_per_bar`), as the browser will. (Since P5 no
  card reads it, so the setting is gone.)

How it was matched: the same precision choices as in P2, carried through the stages (numpy's float32 means
and pairwise sums where the Python arrays are float32, its float32 percentile, which keeps the index in
float64 and interpolates in float32, axis-0 means added row by row, Python's `round` to a decimal via the
shortest correctly rounded string). The NMF's matrix products are summed in a plain order rather than BLAS's,
which changes nothing visible after its float32 activations. P4 puts the Rust card behind a flag and runs the
full benchmarks on Modal.

## P4: the switch (2026-10-31)

Two flags, both off by default:

- **`TASTR_ENGINE=rust`** (server and Modal; or `options["engine"]`): `analyze_file` hands the whole analysis to
  the native library, which decodes the file and makes the card. The card says `extras["engine"] = "rust
  0.4.0"`. It falls back to Python, saying why in `extras["engine_fallback"]`, when the library isn't there,
  for a subset of stages (re-analysis of one part), with browser signals, with the drum model, and when the
  library can't decode the file (Opus). The Modal images build the library with Rust 1.97.0 in one step and
  drop the toolchain (`tastr/cloud/rust_image.py`); the server passes its `TASTR_ENGINE` to Modal with each job.
- **`TASTR_BROWSER_ENGINE=1`** (hosted): the page runs the WebAssembly build on the upload and sends the card; the
  server stores it after the checks in `browser_card.py` and skips Modal. The deploy workflow builds the wasm and
  the Worker serves it at `/engine/tastr_engine.wasm` (cached forever; the URL carries its hash).

Benchmarks: `tastr bench <name> --engine rust` (locally or `--remote` on Modal) runs every stage in Rust,
decoding the file itself; synthetic audio goes in as samples. The downbeat and Harmonix section benches work
from spectrograms rather than audio, so they keep the Python path; P3 showed those stages are identical given
the same input.

What the full benchmarks measured (2026-10-31, `modal run tastr/cloud/modal_app.py::run_branch --kind bench ... --engine rust`
from the P4 branch, every stage in Rust including decoding; no failed tracks):

| Bench | Tracks | Python | Rust |
|---|---|---|---|
| `giantsteps-key`, exact key | 599 | 0.599 | 0.606 (MIREX weighted 0.682) |
| `beatport-key`, exact key | 1,275 | 0.491 | 0.491 (MIREX weighted 0.587) |
| `beatport-tempo`, Acc1 / Acc2 | 774 | 0.897 / 0.930 | 0.897 / 0.930 |
| `giantsteps-tempo`, Acc1 / Acc2 | 43 | 0.744 / 0.907 | 0.744 / 0.907 |

Tempo is unchanged and key moves within the decoder's noise (GiantSteps up 4 tracks), so no retuning was
needed. Key errors on GiantSteps: 66 fifths, 27 parallel, 23 relative, 120 other; the fifths stay the biggest
miss. Wall time on 8 CPUs: 6 min for GiantSteps key, 13 min for Beatport key, 6 min for Beatport tempo. The
downbeat and Harmonix section benches start from spectrograms, not audio, so they don't exercise the switch;
P3 showed those stages give identical results on the same input.

## P5: Rust makes every card (2026-10-31)

`analyze_file` now hands every analysis to the Rust engine; `TASTR_ENGINE` defaults to `rust`, on your own
machine, the hosted server and Modal alike.

- **Formats Rust can't decode** (Opus): Python decodes the file (librosa, else ffmpeg) and Rust makes the card
  from those samples (`tastr_card_f32`). The card says `extras["decoded_by"] = "python"`.
- **The Python engine** (`tastr/engine/stages/`, `run_pipeline`; deleted in P6) stayed as the reference: the benchmarks score
  it with `--engine python`, and the spectrogram benches (downbeats, Harmonix sections), the fitting scripts and
  the stage tests call its stage code directly. Since TAS-47 (2026-11-01) it never makes an app card:
  `analyze_file` has no fallback and no stage subset (`tastr analyze --stages` is gone), `TASTR_ENGINE` only
  picks the benchmarks' engine, and without the library analysis fails with "the Rust engine library isn't
  built (cd engine-rs && cargo build --release)". `rust.STAGES` lists the stages and versions every Rust card
  runs, for servers without the native library (browser cards are checked against it), `tastr stages`, and the
  app's "from an older engine" flags (`rust.stale_stages`; `STAGE_NEWS` says what changed in a version).
  Tests that analyze through the app are marked `rust` and skip without the library (`tests/conftest.py`).
  The Python tags, suggestions and views stages are gone too (TAS-47, part 2): the Rust card is checked
  against stored cards in `tests/golden/` (rewrite them with `TASTR_UPDATE_GOLDEN=1` after a deliberate
  change and review the diff), the vibe rules have Rust unit tests (`cargo test --lib`, run in CI), and the
  vibe bench always runs on Rust. Until P6, a change to core, sections or the drum lanes went in both engines.
- **No DSP libraries in the base install** (TAS-47, part 3): scipy and librosa moved to the `engine` extra (the
  Python reference engine, the benchmarks, Opus decoding, and the audio the drum model and stems read), which
  `dev`, `drums` and `stems` pull in. The old Fly server image (`.[hosted,cloud]`) dropped them with numba and llvmlite,
  about 370 MB of installed packages; the Modal images keep them, pinned.
- **Browser signals are gone** (`TASTR_BROWSER_SIGNALS`, `signals.js`, `browser_signals.py`): they fed HPSS into
  the Python engine; the browser card (`TASTR_BROWSER_ENGINE`) replaces them. The upload's form field for the
  card is now `card`.
- **Memory**, peak RSS of the whole process for a synthetic track, 2026-10-31:

  | Length | Rust | Python |
  |---|---|---|
  | 3 min | 235 MB, 4.2 s | ~740 MB |
  | 10 min | 699 MB, 18 s | 1,551 MB, 37 s |
  | 20 min | 1,362 MB, 40 s | ~2.9 GB |

  About 66 MB per minute against Python's 130, so Modal's 2 GB `analyze` function could take tracks of about 25
  minutes. On the deployed function, 12 to 30-minute MP3s all analyzed (24 to 54 s), so `TASTR_MAX_MINUTES` is now
  25.
- **Local installs** need the library built once (`cd engine-rs && cargo build --release --lib`); without it
  analysis fails and says how to build it.

## P6: every bench scores Rust (2026-11-04)

The benches that still called the Python stage code now call the Rust engine through `tastr_bench` (one text
line naming the step plus a float64 buffer in, JSON out; `engine-rs/src/bench.rs` lists the steps, and
`rust.bench` wraps it):

- **Spectrogram benches** (Beat This! tempo, downbeats and meter; Harmonix sections): `tempo` takes the onset
  envelope and low-band flux rebuilt from the log-mel (still `tempo_spec.envelopes`, the bench's own adapter)
  and runs core's whole tempo logic (`core::tempo_from_envelopes`, which the card's core stage calls too);
  `downbeat_phase` and `meter` read core's beat cues from the log-mel; `sections` takes per-frame chroma,
  MFCC and RMS on the dataset's own hop and runs the stage's clustering and phrase snapping for each setting.
- **Key profiles** (`key_features`, `train_key`'s synthetic tracks): `key` gives the 12-bin profile from the
  harmonic part's chroma, and with `matrices=1` the chroma and bass CQT for the feature cache;
  `key_profile` gives the profile of a cached chroma.
- **Drum lanes** (`bench.drums`): `lane_activations` gives every lane at every frame (with the drum model's hits
  when it is on), and `drum_grid` the card's groove for loops at a known tempo.

Before the deletion, both engines ran each bench on a small subset on Modal (`modal run
tastr/cloud/modal_app.py --kind ... --engine python|rust --limit N` from the branch, 2026-11-04). On synthetic
inputs the two already agreed exactly for tempo, downbeats, meter and all 504 section settings, within 2e-7
for key profiles and 1.5e-5 for drum activations, with identical drum grids. On real data:

| Bench | Tracks | Python | Rust |
|---|---|---|---|
| Beat This! tempo (`hjdb`), Acc1 / Acc2 | 50 | 0.94 / 0.96 | 0.94 / 0.96 |
| Beat This! downbeats (`gtzan`), bar one right | 50 | 0.70 | 0.70 |
| Meter (Beat This! sets) | 50 | same guesses | same guesses |
| Harmonix sections, check F@3 s | 50 | 0.544 | 0.544 |
| IDMT-SMT-Drums, kick / snare / hat F | 10 | 0.989 / 0.957 / 0.991 | 0.989 / 0.957 / 0.991 |
| Key profiles (GiantSteps) | 20 | | within 6e-8; one track 3.7e-4, same key ranking |

So the Python engine went (P6, part 2): `tastr/engine/stages/`, `signals.py`, `drums.py`, `pipeline.py`,
`context.py`, `calibration.py`, the engine parts of `music.py` (the names and Camelot helpers stay, for
Strudel and the UI) and the second copies of the fitted constants (`key_model.py`, `calibration_table.py`).
`TASTR_ENGINE` and the benches' `--engine` and `--stages` options are gone with it. The fitted constants live
only in `engine-rs/src/consts.rs`: `train_key --write` and `calibrate --write` rewrite them there
(`bench/consts_rs.py`, which also reads the current key model back for `train_key`), then rebuild the engine.
The tests that checked Rust against the Python stages now check Rust against librosa (`tests/librosa_ref.py`,
the recipes the shared signals follow), against stored cards (`tests/golden/`) or against what synthetic
inputs hold (`tests/test_core.py`, `test_sections.py`, `test_drums.py`). Changing core, sections or the drum
lanes is now a change to Rust only.
