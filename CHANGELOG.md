# Changelog

Each release's notes are its section here: the release workflow refuses a version without one
([docs/ci.md](docs/ci.md#release)). Pull requests add their lines under `## Unreleased`; the release pull request
renames that heading to the new version ([When to release](docs/ci.md#when-to-release)).

## Unreleased

- A new `mixability` stage (0.1.0) says how clean a track's opening and closing are to mix on, in
  `extras["mixability"]`: how steady a kick the first and last 16 s have, fades, silence before the music, whether the
  track was cut out of a continuous mix, where the intro ends, where the outro starts, the drop, and a score from 0 to
  1 ([docs/rust-engine.md](docs/rust-engine.md#intro-and-outro-mixability)). The rest of the card is unchanged, and
  the library API in `src/dj.rs` doesn't run the stage.

## 0.13.2

- Opus decodes about 10 times faster: a 3-minute song in about 0.7 s instead of 8 s, and its whole card in less than
  half the time. The patched decoder in `vendor/opus-decoder` now uses a real FFT. Up to 5% of the samples move by one
  16-bit step, and the audio is closer to libopus than before. On an Opus track's card a few small numbers can change
  in the last digit and, rarely, a borderline drum hit. No stage version moves, and other formats are unchanged.
  Programs that take the engine from crates.io get the unpatched decoder, so they see no difference.

## 0.13.1

- Fragmented M4A files whose edit list gives a length of 0 decode in full. SoundCloud sends these; the engine
  read them as no audio at all, so the card failed and a decoded stretch came back empty.

## 0.13.0

- The `sections` stage (0.3.0) lists key changes within a track in `extras["sections.key_changes"]`: one entry per
  change, with `bar` (from 1), `start` (seconds), `key`, `camelot`, `from`, `from_camelot` and `score` (0 to 1). The
  list is empty when the key holds. A key and its relative minor count as one key, a move to a neighbouring key on
  the Camelot wheel doesn't count, each key lasts at least 8 bars, and a change within 2 bars of a section start
  moves onto it ([docs/rust-engine.md](docs/rust-engine.md#key-changes-within-a-track)). The card's own key and the
  rest of the card are unchanged. In Rust, `music::key_probs` gives the key model's 24 probabilities.

- The `sections` stage (0.3.1) checks a key change before it moves onto a section start: the move must leave both
  keys at least 8 bars long and every change next to it still clear, and a change already on a section start stays
  there.

- The `core` stage (0.13.0) follows a tempo change. On a track whose `core.tempo_profile` is `switch` or `set`:
  - each part gets its own beats, instead of beats that follow one tempo for the whole track;
  - `beat_times`, `downbeat_times`, `core.grid` and the profile's `changes` agree on where the new tempo starts;
  - `bpm` is the tempo of one of the parts: the one read over the whole track, or else the longest part's.

  More of these tracks are recognised too: up to 15 s of unsteady tempo between two steady parts now counts as the
  change itself. And a track with one tempo is rarely read as changing: where a rhythm made part of it read at 5/4,
  6/5 or 3/2 of its tempo, both parts now get the tempo that fits them both. Other tracks keep their card.

## 0.12.0

- The `core` stage (0.12.0) stores the DJ beat grid on the card, in `extras["core.grid"]`: `version` (1), `first_beat`,
  `first_downbeat` (null without downbeats), `beats_per_bar`, `anchors` (`{time, bpm}`, one per tempo), `fit_ms` and
  `beats_used`. It is the grid `dj` already returned, whose results are unchanged, except on a tightly cut loop
  (`core.loop_bars`): there the card keeps the exact grid that the loop's length gives, with bar 1 at 0 s. A track with
  too few clear attacks has no `core.grid`. The rest of the card is unchanged, and a card takes 1 to 2% longer. In
  Rust, `Card` has a new field, `grid`.

- The `tags` stage (0.4.0) renames a feel word in `extras["tags.feel"]`: `energy_shape` (`steady` or `swinging`, with
  `swing`) is now `dynamics` (`even` or `varied`, with `spread`). It has always measured how much a track's loudness
  rises and falls, and the old words read as timing. The scores and the edge between the words are unchanged. A
  reader of `energy_shape` needs to read `dynamics` instead.

## 0.11.0

- More files decode. An M4A whose header says HE-AAC or HE-AAC v2 outright (`mp4a.40.5`, `mp4a.40.29`; common
  for small, low bit rate songs) used to fail with "aac too complex": it now decodes its plain AAC-LC core, as the
  decoder already did when a file signals HE-AAC only inside the stream. symphonia has no SBR, so such a file is
  analysed at half its output rate without the top octave (HE-AAC v2 in mono), and `probe` gives the core's rate
  and channels. Apple Lossless (ALAC) in M4A and AIFF decode too (symphonia's `alac` and `aiff` features, same
  licence). No stage version changes: files that decoded before give the same results.

- The `core` stage (0.11.0) adds tempo-stability, constant-grid drift and tempo-change profiling in
  `extras["core.tempo_profile"]` and on `DjResult.tempo_profile` (`tempo_profile` in `tastr-engine dj` JSON).
  It estimates a local tempo curve every 3 s from 12 s windows clamped to 0.78–1.28x the global BPM (avoiding
  half/double-time, 3:2 and 4:3 false alarms), measures constant-grid phase drift across 16 s windows
  (`max_drift_ms`, `steady_share`), classifies each track as `"steady"`, `"switch"`, `"ramp"`, `"live"` or
  `"set"`, and reports detected transitions in `changes` (`{at_s, from_bpm, to_bpm, kind}`) and sustained
  steady stretches in `plateaus`. In `GridMode::Auto`, `dj` emits one fitted grid anchor per sustained
  plateau on `"switch"` and `"set"` tracks while keeping the existing single-anchor grid on `"steady"` tracks.

## 0.10.0

- Opus in WebM and Matroska now ends where the source does: the decoder trims the end padding that the last
  block's `DiscardPadding` marks (symphonia reads that element but doesn't pass it on). Such files used to keep up
  to one packet (20 ms) of padding at the end. `decode`, `decode_range` and `probe` all trim it, so a WebM Opus
  file's length now matches ffmpeg's exactly; cards of these files change slightly (the duration loses up to
  20 ms, and stage results that look at the last moments can move a little). No stage version changes: like the
  Opus decoder itself, this changes only Opus in WebM and Matroska. A file cut off part way, or one written without
  `DiscardPadding`, keeps its padding as before. Other formats are unchanged.

- The `core` stage (0.10.0) gives a tightly cut loop its exact tempo from its length: a clip that is a
  power-of-two number of bars (1 to 32) long at a tempo within 0.1 beat, over the whole clip, of the detected one,
  with every tracked beat within 0.1 beat of an even grid, takes that tempo on an even beat grid; when its beats also start at the top (within 0.15 beat), bar 1 is
  its first sample and the card's extras add `core.loop_bars`. A one-bar loop at 124 used to read 121.85 and a two-bar break at 92 read 184. Longer clips
  can move only by less than the detector's own error (0.16% on 16 bars), so full tracks are unchanged.
- The `core` stage (0.10.0) gives drum-only audio no key: at 85% percussive energy or more `key` is null and the
  extras say `core.key_skipped: "drums only"`. A drum loop or hi-hat clip used to get a key, often a confident one.
  No GiantSteps track comes near the cut-off (most percussive 0.74); 55 of 76 real drum recordings pass it.

## 0.9.0

- `decode_range` (and `tastr_decode_range`, the CLI's `range`) seeks in Opus files instead of decoding everything
  before the stretch: it counts the packets' frames without decoding them and starts decoding 500 ms before the
  stretch. A 30 s stretch near the end of a 30-minute file decodes in about 1.3–2 s instead of 85–96 s, and the
  cost no longer grows with how far in the stretch is. A seeked stretch (one starting 2 s or more into an Opus
  file) has the same frames at the same places as before, with samples at most one 16-bit step from a decode
  from the start (mostly the same bits). Other codecs, and Opus stretches starting earlier, are unchanged. Cards
  are unchanged.
- `probe` (and `tastr_probe`, the CLI's `probe`) adds `"seeks"`: true when `decode_range` seeks in the file (Opus),
  so a caller can decode stretches far apart one by one instead of in one run from the start.

- The `mix` stage (0.2.1) reads the tonal balance against a reference tilt of -1.7 dB per octave instead of the
  provisional -1.5: the median tilt of 430 finished masters, most of them dance and electronic
  ([docs/engine-report.md](docs/engine-report.md#mix-reference-tilt)). `balance_db` and the balance notes move
  with it, by up to 0.7 dB: the low region's median goes from -1.4 to -2.1 dB, the high region's from -2.3 to
  -1.6. `tilt_db_per_octave` and `bands_db` are unchanged.

## 0.8.0

- The `tags` stage (0.3.0) adds feel words in `extras["tags.feel"]`, apart from the vibe tags: `movement` scores
  for driving, stomping, bouncy, groovy, robotic and flowing, a `perceived_tempo` (slow, medium or fast, counting a
  half-time backbeat as half the BPM), an `energy_level` (low, medium or high) and an `energy_shape` (steady or
  swinging), with `measured` holding the numbers behind them. Read from the card's pulse clarity, tempo stability, swing, low end, loudness range, energy curve and
  the strength of each beat of the bar in the onset envelope ([docs/feel.md](docs/feel.md)). `card.tags` and
  `tags.vibe_scores` are unchanged.
- The decoder reads Opus, in Ogg (`.opus`, `.ogg`), WebM and Matroska (`.webm`, `.mka`), the format YouTube and
  SoundCloud send. symphonia demuxes it (now with its `mkv` feature) and the pure-Rust `opus-decoder` crate (MIT OR
  Apache-2.0) decodes it at 48 kHz, with the stream's pre-skip and output gain applied. Its samples are within one
  16-bit step of libopus and line up with it sample for sample, and the native and WebAssembly builds give the same
  bits. Opus in MP4 and Opus with more than two channels (surround) are refused. Files the engine read before decode
  exactly as before, so no stage version changes; Opus files now get cards from `load`, `tastr_card` and
  `analyze_file`, mix measurements included. The engine's own builds use a patched copy of the crate
  (`vendor/opus-decoder`) that decodes about 7.5 times faster with the same output: a 3-minute song in about 7 s.
  The WebAssembly file grows by about 0.4 MB.
- `decode::decode_range` and the C interface's `tastr_decode_range` decode a stretch of a file (from a start to an
  end in seconds) at its own rate and channels, with the same trims as a whole decode, keeping only that stretch
  while decoding. Read the samples with `tastr_pcm_ptr`, `tastr_pcm_rate` and `tastr_pcm_channels`;
  `tastr_pcm_free` lets them go. `decode::probe` and `tastr_probe` give a file's rate, channels and length from
  its packets without decoding it. The command line has `range` and `probe` to match.

- The `mix` stage (0.2.0) adds `note_items` beside `notes`: the same notes in the same order, each as
  `{kind, region, text}`, where `kind` is `loudness` (loudness and true peak), `balance` or `width` (width and
  phase) and `region` is the balance or width region the note is about (`low`, `low_mid`, `high_mid`, `high`), or
  null. `notes` is unchanged, so older readers keep working.
- The `card` command takes a raw `.f32` file (mono samples at 22,050 Hz) again, as `load` and the other commands do;
  0.7.0 read every input as an audio file. Cards are unchanged.

## 0.7.0

- A meter the caller sets (`DjOptions::with_beats_per_bar`, or `beats_per_bar` in `analyze` and the C interface)
  now holds for silent or beatless audio too. Before, the card and the DJ result fell back to 4 beats per bar with
  `meter_set: false` whenever no tempo was found. Core stage 0.9.1.
- Chords come from a chord model now, and change per beat instead of per bar. The suggestions stage runs
  ChordMini's ChordNet (MIT, 2.3 M parameters, stored as half floats in `src/models/chordmini.bin`, about 4.6 MB)
  over the track's CQT and decodes its frame guesses onto half beats of the card's beat grid. The harmony extras
  gain `beat_chords`: `[first beat, length in beats, chord]` per chord, on half-beat steps, with 7ths, 6ths, sus2,
  sus4, dim, half-diminished and aug (`null` where there is no chord). `bar_chords`, the progression, the Roman
  numerals and the section progressions now come from the same chords, reduced to major, minor or diminished
  triads per bar. On 40 GuitarSet comping takes, chords are right (major/minor) 68% of the time per bar, up from
  55%, and 76% with the per-beat chords; 70% with 7ths counted. A card takes about 40% longer natively and 30%
  longer in WebAssembly, and the WebAssembly file grows from 2.6 MB to 7.3 MB. Suggestions stage 0.6.0.
- Cards carry loudness and mix measurements in `extras["mix"]`, from a new `mix` stage (0.1.0) that reads the
  file at its own rate and channels: integrated loudness in LUFS, loudness range and true peak (ITU-R BS.1770-4,
  EBU R128), peak to loudness ratio, the long-term third-octave spectrum over the loud parts with its tilt and a
  four-region balance against a reference tilt, stereo width per region, left-right correlation and short notes
  ("Bass heavy by 3.1 dB", "Lows are wide"). [docs/audio-terms.md](docs/audio-terms.md#loudness-and-mix). The
  new `load_mixed` and `analyze_mixed` pass the measurements from the decoder to the card; `load`, `analyze` and
  `card_json` are unchanged, and a card from them measures the mono 22,050 Hz audio instead. Decoding takes about
  0.2 s longer per minute of stereo audio. Nothing else in a card changes.
- Damaged or hostile files no longer stop the program that runs the engine. An MP4 box whose 64-bit size ran past
  the end of the file could make the decoder panic, and a WAV header that declared a sample rate of billions of Hz
  made the resampler ask for over 100 GB; both are now errors like any file that can't be decoded.
- Sample rates must be between 1 kHz and 768 kHz, in files and in `dj::analyze_pcm`. `resample::try_resample`
  refuses those and any pair of rates whose filter would need more than 128 MB; `resample::resample` is unchanged.
- The C interface (`tastr_card`, `tastr_dj`, `tastr_bench`, `tastr_signals` and the rest) returns an error code
  with the message "engine panicked: ..." if anything inside panics, and the native library is built to unwind
  for that. Results don't change, and the WebAssembly build behaves as before.
- A fuzz target runs `load` on random bytes in CI (docs/ci.md#fuzzing).

## 0.6.2

- Cards carry eleven more scores, each from 0 to 1, in `features`: five frequency bands (`band_sub`, `band_bass`,
  `band_lowmid`, `band_mid`, `band_high`), each scored on its own against the rest of the spectrum, and `tonality`,
  `noise`, `complexity`, `attack`, `pitch_stability` and `temporal_centroid`
  ([docs/audio-terms.md](docs/audio-terms.md)). Core stage 0.9.0. Nothing else in a card changes.

## 0.6.1

- The beat grid stays on one phase through a steady track. The beat tracker could drift onto the off-beat for a
  stretch and back, which put DJ cues half a beat early for that stretch; now a nearly steady track gets one even
  grid on the phase most of its beats share. Core stage 0.8.0.
- `DjOptions::with_grid(GridMode::Constant)` keeps one tempo and phase for the whole track, like a DJ program's
  normal analysis; `GridMode::Auto` stays the default. The `dj` command takes `--constant`.
- `DjResult` carries the track's energy (0 to 1) and its vibe tags, and `tastr-engine dj` prints both.
- Releases also carry the engine as a library (`libtastr_engine` for Linux x86-64 and ARM, macOS on Apple silicon)
  and its WebAssembly build.

## 0.6.0

- First release on crates.io, with the `tastr-engine` program for macOS (Apple silicon) and Linux (x86-64, ARM).
