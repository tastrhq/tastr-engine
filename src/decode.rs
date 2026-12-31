//! Audio bytes in, mono f32 at the file's own rate out (symphonia), averaged over channels like librosa.to_mono.
//! On the way, the loudness and mix meter (mix.rs) measures the audio at its own rate and channels.
//!
//! Also: a stretch of the file at its own rate and channels (`decode_range`), and its rate, channels and length
//! without decoding it (`probe`). Opus, which symphonia demuxes but can't decode, goes through opus.rs.

use std::io::Cursor;
use std::sync::Arc;

use symphonia::core::audio::{layouts, Channels};
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_OPUS};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::TimeBase;

use crate::opus;

pub struct Decoded {
    pub samples: Vec<f32>,
    pub sr: u32,
    /// The loudness and mix measurements; None if the rate or channel count changed part way through.
    pub mix: Option<crate::mix::Mix>,
}

/// Audio at the file's own rate and channels.
pub struct Pcm {
    /// Interleaved frames.
    pub samples: Vec<f32>,
    pub sr: u32,
    pub channels: usize,
}

impl Pcm {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1)
    }
}

/// A file's rate, channels and length in seconds, read from the container without decoding the audio.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub sr: u32,
    pub channels: usize,
    pub seconds: f64,
    /// Whether `decode_range` seeks in this file (Opus) for a range starting SEEK_FROM seconds or more in, so a
    /// stretch far in costs about what one at the start does. Otherwise it decodes from the start of the file.
    pub seeks: bool,
}

pub fn decode(bytes: Vec<u8>) -> Result<Decoded, String> {
    past_id3_errors(bytes, decode_from)
}

/// The frames from `start` seconds to `end` seconds (to the end of the file if `end` is None), at the file's own
/// rate and channels, with the same trims as `decode` (MP3 gapless, the MP4 edit list, Opus pre-skip). Only the
/// range is kept while decoding, so a long file is never held whole. A range past the end gives no frames.
pub fn decode_range(bytes: Vec<u8>, start: f64, end: Option<f64>) -> Result<Pcm, String> {
    if !(start.is_finite() && start >= 0.0) || end.is_some_and(|e| !(e.is_finite() && e >= start)) {
        return Err(format!("bad range: {start} to {end:?}"));
    }
    past_id3_errors(bytes, |b| range_from(b, start, end))
}

/// The rate, channels and length of the file, from its packets' durations (no decoding), with the same trims
/// as `decode`. Within a packet or so of the decoded length.
pub fn probe(bytes: Vec<u8>) -> Result<Probe, String> {
    past_id3_errors(bytes, probe_from)
}

/// symphonia 0.5 refused a whole file whose ID3v2 tag has a compressed frame ("id3v2: compressed frames are not
/// supported"; some FMA MP3s). 0.6 skips such frames, so this is a safety net for any tag error it still raises.
/// Tags carry no audio, so then try again past them; files it reads already decode exactly as before.
fn past_id3_errors<T>(bytes: Vec<u8>, f: impl Fn(Vec<u8>) -> Result<T, String>) -> Result<T, String> {
    let id3 = id3v2_len(&bytes);
    let retry = (id3 > 0).then(|| bytes[id3..].to_vec());
    match f(bytes) {
        Err(e) if e.contains("id3v2") && retry.is_some() => f(retry.unwrap_or_default()),
        r => r,
    }
}

/// The length of the ID3v2 tags at the start of `b` (several can follow each other), 0 if none.
fn id3v2_len(b: &[u8]) -> usize {
    let mut at = 0;
    while b.len() >= at + 10 && &b[at..at + 3] == b"ID3" && b[at + 6..at + 10].iter().all(|&x| x < 0x80) {
        let size = b[at + 6..at + 10].iter().fold(0usize, |n, &x| (n << 7) | x as usize);
        let footer = if b[at + 5] & 0x10 != 0 { 10 } else { 0 };
        at += 10 + size + footer;
    }
    at.min(b.len())
}

/// A file opened for decoding its first audio track.
struct Source {
    format: Box<dyn FormatReader>,
    track_id: u32,
    params: AudioCodecParameters,
    /// The track's rate as the container states it (0 if it doesn't).
    sr: u32,
    time_base: Option<TimeBase>,
    /// Encoder delay and padding the container declares, in frames (MP3 gapless), which the decoder trims.
    gapless: u64,
    edit: Option<Mp4Edit>,
    /// Frames to trim from the end of an Opus track in Matroska/WebM, from the last block's DiscardPadding
    /// (symphonia reads the element but doesn't pass it on). 0 for everything else.
    end_pad: u64,
    /// With `end_pad`, the packet after the one `next` last gave (read ahead to know which packet is the last).
    ahead: Option<Result<Option<Packet>, String>>,
}

impl Source {
    fn open(bytes: Vec<u8>) -> Result<Source, String> {
        Source::open_shared(Shared(Arc::new(bytes)))
    }

    /// Opens the file without copying it, so it can be opened again (a range that can't seek starts over).
    fn open_shared(bytes: Shared) -> Result<Source, String> {
        let edit = mp4_edit(bytes.as_ref());
        let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes.clone())), Default::default());
        let format = symphonia::default::get_probe()
            .probe(&Hint::new(), mss, FormatOptions::default(), MetadataOptions::default())
            .map_err(|e| format!("unrecognised audio: {e}"))?;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.as_ref().and_then(|c| c.audio()).is_some())
            .ok_or("no audio track")?;
        let track_id = track.id;
        let time_base = track.time_base;
        let gapless = track.delay.unwrap_or(0) as u64 + track.padding.unwrap_or(0) as u64;
        let mut params = track.codec_params.as_ref().and_then(|c| c.audio()).ok_or("no audio track")?.clone();
        if params.codec == CODEC_ID_AAC {
            if let Some(core) = params.extra_data.as_deref().and_then(aac_core_config) {
                // The container may state the HE-AAC output rate and channels; what is decoded is the core's.
                params.sample_rate = Some(core.sample_rate);
                params.channels = Some(core.channels);
                params.extra_data = Some(core.config.into_boxed_slice());
            }
        }
        let sr = if params.codec == CODEC_ID_OPUS { opus::RATE } else { params.sample_rate.unwrap_or(0) };
        if sr != 0 {
            crate::resample::check_rate(sr)?;
        }
        if params.codec == CODEC_ID_OPUS && edit.is_some() {
            // symphonia's MP4 reader loses the start of Opus tracks (checked against libopus); YouTube and the
            // other sites send Opus in WebM or Ogg, so refuse it rather than give audio that is off in time.
            return Err("unsupported codec: Opus in MP4".into());
        }
        let end_pad = if params.codec == CODEC_ID_OPUS { mkv_end_padding(bytes.as_ref(), track_id) } else { 0 };
        Ok(Source { format, track_id, params, sr, time_base, gapless, edit, end_pad, ahead: None })
    }

    fn codec(&self) -> Result<Codec, String> {
        if self.params.codec == CODEC_ID_OPUS {
            let head = opus::Head::parse(self.params.extra_data.as_deref().unwrap_or_default())?;
            return Ok(Codec::Opus(opus::Decoder::new(&head)?));
        }
        // Gapless trims the encoder delay and padding MP3 files declare, as libsndfile/mpg123 do. (0.6 moved the
        // switch from the format to the decoder; it is on by default, set here so it stays on.)
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&self.params, &AudioDecoderOptions::default().gapless(true))
            .map_err(|e| format!("unsupported codec: {e}"))?;
        Ok(Codec::Symphonia(decoder, Vec::new()))
    }

    /// The track's next packet, or None at the end. With `end_pad`, the last packet carries it as its end trim.
    fn next(&mut self) -> Result<Option<Packet>, String> {
        if self.end_pad == 0 {
            return self.read();
        }
        let Some(mut packet) = self.ahead.take().unwrap_or_else(|| self.read())? else { return Ok(None) };
        let ahead = self.read();
        if matches!(ahead, Ok(None)) {
            packet.trim_end = packet.trim_end.max(self.end_pad.into());
        }
        self.ahead = Some(ahead);
        Ok(Some(packet))
    }

    /// The track's next packet from the container, or None at the end.
    fn read(&mut self) -> Result<Option<Packet>, String> {
        loop {
            match self.format.next_packet() {
                Ok(Some(p)) if p.track_id == self.track_id => return Ok(Some(p)),
                Ok(Some(_)) => {}
                Ok(None) => return Ok(None),
                Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(Error::ResetRequired) => return Ok(None),
                Err(e) => return Err(format!("read error: {e}")),
            }
        }
    }

    /// Decodes every packet of the track in order, calling `each(interleaved frames, rate, channels)` for each
    /// non-empty one until the packets end or `each` returns false.
    fn each_block(&mut self, each: impl FnMut(&[f32], u32, usize) -> bool) -> Result<(), String> {
        let codec = self.codec()?;
        self.blocks_from(codec, None, each)
    }

    /// As `each_block`, with `codec` and starting with the packet `first` (if any) before the ones still to read.
    fn blocks_from(
        &mut self,
        mut codec: Codec,
        mut first: Option<Packet>,
        mut each: impl FnMut(&[f32], u32, usize) -> bool,
    ) -> Result<(), String> {
        loop {
            let packet = match first.take() {
                Some(p) => p,
                None => match self.next()? {
                    Some(p) => p,
                    None => break,
                },
            };
            #[cfg(test)]
            DECODED.with(|n| n.set(n.get() + 1));
            let more = match &mut codec {
                Codec::Symphonia(decoder, buf) => {
                    let audio = match decoder.decode(&packet) {
                        Ok(a) => a,
                        Err(Error::DecodeError(_)) => continue, // a damaged frame: skip it, as mpg123 does
                        Err(e) => return Err(format!("decode error: {e}")),
                    };
                    let sr = audio.spec().rate();
                    let channels = audio.spec().channels().count();
                    if channels == 0 || audio.frames() == 0 {
                        continue;
                    }
                    audio.copy_to_vec_interleaved(buf);
                    each(buf, sr, channels)
                }
                Codec::Opus(d) => {
                    // The last packet's end trim: Ogg's from the last page's granule position, Matroska's from
                    // the last block's DiscardPadding (see `next`).
                    let trim_end = usize::try_from(packet.trim_end.get()).unwrap_or(usize::MAX);
                    let channels = d.channels;
                    let frames = d.decode(&packet.data, trim_end);
                    if frames.is_empty() {
                        continue;
                    }
                    each(frames, opus::RATE, channels)
                }
            };
            if !more {
                break;
            }
        }
        Ok(())
    }

    /// For an Opus range from `start` seconds, finds where to start decoding without decoding what comes before:
    /// it reads the packets (cheap: a two-hour file's take well under a second) and counts their frames from each
    /// one's table of contents, exactly, up to the last packet that starts OPUS_PREROLL frames or more before
    /// `start`, so the decoder has settled by then. The container's timestamps aren't used: WebM's are whole
    /// milliseconds, so a seek by them can land a frame or two off.
    fn seek_opus(&mut self, start: f64) -> Result<Seek, String> {
        let head = opus::Head::parse(self.params.extra_data.as_deref().unwrap_or_default())?;
        let goal = ((start * opus::RATE as f64).round() as usize).saturating_sub(OPUS_PREROLL);
        let mut decoded = 0usize; // frames before this packet, pre-skip included
        while let Some(packet) = self.next()? {
            let n = opus::packet_frames(&packet.data);
            if n == 0 {
                // The decoder conceals a packet whose length it can't read for as long as the one before: not
                // worth reproducing here, so decode from the start.
                return Ok(Seek::NotHere);
            }
            if decoded + n > goal + head.pre_skip {
                if decoded < head.pre_skip {
                    return Ok(Seek::NotHere); // still in the pre-skip: nothing to save
                }
                // Past the start, so no pre-skip to drop: the frames before `start` that the decoder needs to
                // settle are dropped with the rest of what comes before the range.
                let decoder = opus::Decoder::new(&opus::Head { pre_skip: 0, ..head })?;
                return Ok(Seek::At(decoder, packet, decoded - head.pre_skip));
            }
            decoded += n;
        }
        Ok(Seek::Past(head.channels))
    }
}

/// Where an Opus range starts decoding.
enum Seek {
    /// With this fresh decoder, at this packet, whose first frame is this frame of the file.
    At(opus::Decoder, Packet, usize),
    /// The range starts after the last packet: no frames (the file's channels).
    Past(usize),
    /// Decode from the start of the file instead (the source has to be opened again).
    NotHere,
}

#[cfg(test)]
thread_local! {
    /// Packets decoded on this thread, so tests can check that a range skipped the ones before it.
    static DECODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The file's bytes, shared between the times it is opened.
#[derive(Clone)]
struct Shared(Arc<Vec<u8>>);

impl AsRef<[u8]> for Shared {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// How many frames before a range an Opus decoder started part way through a stream begins (500 ms). RFC 7845
/// section 4.6 asks for at least 80 ms, but after 80 ms the test signal was still 6% of its peak off a decode
/// from the start, after 160 ms 0.4% and after 250 ms 0.02%; after 500 ms it was the same bits. Decoding 500 ms
/// costs little next to the stretch itself.
const OPUS_PREROLL: usize = 24_000;
/// A range starting earlier than this decodes from the start of the file (exactly like `decode`): seeking would
/// save little there.
pub const SEEK_FROM: f64 = 2.0;

/// What turns a track's packets into samples.
enum Codec {
    /// With the buffer each packet's frames are copied into.
    Symphonia(Box<dyn AudioDecoder>, Vec<f32>),
    Opus(opus::Decoder),
}

fn decode_from(bytes: Vec<u8>) -> Result<Decoded, String> {
    let mut src = Source::open(bytes)?;
    let (mut samples, sr, mix) = decode_mono(&mut src)?;
    if sr == 0 || samples.is_empty() {
        return Err("no audio decoded".into());
    }
    crate::resample::check_rate(sr)?;
    if let Some(e) = &src.edit {
        samples = e.apply(samples, sr);
    }
    Ok(Decoded { samples, sr, mix })
}

/// Every packet of the track, decoded and mixed to mono: (samples, sample rate, which starts as the container's,
/// the mix measurements). The meter sees the packets as decoded, before the M4A edit list trims the priming.
fn decode_mono(src: &mut Source) -> Result<(Vec<f32>, u32, Option<crate::mix::Mix>), String> {
    let mut sr = src.sr;
    let mut samples = Vec::new();
    let mut meter: Option<crate::mix::Meter> = None;
    let mut metering = true;
    src.each_block(|buf, rate, channels| {
        sr = rate;
        if metering {
            match &mut meter {
                Some(m) if m.sample_rate() == sr && m.channels() == channels => m.push(buf),
                Some(_) => {
                    meter = None;
                    metering = false;
                }
                None => {
                    meter = crate::mix::Meter::new(sr, channels);
                    match &mut meter {
                        Some(m) => m.push(buf),
                        None => metering = false,
                    }
                }
            }
        }
        push_mono(&mut samples, buf, channels);
        true
    })?;
    Ok((samples, sr, meter.map(|m| m.finish())))
}

fn range_from(bytes: Vec<u8>, start: f64, end: Option<f64>) -> Result<Pcm, String> {
    let bytes = Shared(Arc::new(bytes));
    let mut src = Source::open_shared(bytes.clone())?;
    if src.params.codec == CODEC_ID_OPUS && start >= SEEK_FROM {
        // A cut far into a long Opus file (a DJ mix) starts decoding near its start instead of decoding all before
        // it. The frames are then very close to, not the same bits as, the whole file's (the decoder starts fresh).
        match src.seek_opus(start)? {
            Seek::At(decoder, first, at) => {
                return keep_range(&mut src, Codec::Opus(decoder), Some(first), at, start, end);
            }
            Seek::Past(channels) => return Ok(Pcm { samples: Vec::new(), sr: opus::RATE, channels }),
            Seek::NotHere => src = Source::open_shared(bytes)?,
        }
    }
    let codec = src.codec()?;
    keep_range(&mut src, codec, None, 0, start, end)
}

/// Decodes from `first` (or the next packet), whose first frame is frame `at` of the file, keeping the frames from
/// `start` to `end` seconds.
fn keep_range(
    src: &mut Source,
    codec: Codec,
    first: Option<Packet>,
    mut at: usize,
    start: f64,
    end: Option<f64>,
) -> Result<Pcm, String> {
    let edit = src.edit.take();
    let mut out = Vec::new();
    let mut spec: Option<(u32, usize)> = None;
    let mut changed = false;
    // The frames to keep, [lo, hi), counted from the first decoded frame.
    let (mut lo, mut hi) = (0usize, usize::MAX);
    src.blocks_from(codec, first, |buf, rate, channels| {
        match spec {
            None => {
                spec = Some((rate, channels));
                let frames = |s: f64| (s * rate as f64).round() as usize;
                let (skip, keep) = edit.as_ref().map_or((0, usize::MAX), |e| e.frames(rate));
                lo = skip.saturating_add(frames(start));
                hi = skip.saturating_add(end.map_or(keep, |e| frames(e).min(keep)));
            }
            Some(s) if s != (rate, channels) => {
                changed = true;
                return false;
            }
            Some(_) => {}
        }
        let n = buf.len() / channels;
        let (a, b) = (lo.max(at), hi.min(at + n));
        if a < b {
            out.extend_from_slice(&buf[(a - at) * channels..(b - at) * channels]);
        }
        at += n;
        at < hi
    })?;
    if changed {
        return Err("the sample rate or channel count changes part way through".into());
    }
    let (sr, channels) = spec.ok_or("no audio decoded")?;
    crate::resample::check_rate(sr)?;
    Ok(Pcm { samples: out, sr, channels })
}

fn probe_from(bytes: Vec<u8>) -> Result<Probe, String> {
    let mut src = Source::open(bytes)?;
    let channels = src.params.channels.as_ref().map_or(0, |c| c.count());
    if src.sr == 0 || channels == 0 {
        return Err("no sample rate or channel count".into());
    }
    let opus = src.params.codec == CODEC_ID_OPUS;
    let pre_skip =
        if opus { opus::Head::parse(src.params.extra_data.as_deref().unwrap_or_default())?.pre_skip as u64 } else { 0 };
    // Opus counts samples at 48 kHz from each packet's table of contents (a Matroska track's time base is in
    // milliseconds, not samples). Everything else adds up the durations the demuxer gives its packets, in the
    // track's time base, and decodes only a packet that comes without one (Matroska gives none).
    let (mut units, mut frames) = (0u64, 0u64);
    let mut codec: Option<Box<dyn AudioDecoder>> = None;
    while let Some(packet) = src.next()? {
        if opus {
            let n = opus::packet_frames(&packet.data) as u64;
            frames += n - packet.trim_end.get().min(n);
        } else if packet.dur.get() > 0 {
            units = units.saturating_add(packet.dur.get());
        } else {
            if codec.is_none() {
                codec = match src.codec()? {
                    Codec::Symphonia(d, _) => Some(d),
                    Codec::Opus(_) => None,
                };
            }
            if let Some(Ok(audio)) = codec.as_mut().map(|d| d.decode(&packet)) {
                frames += audio.frames() as u64;
            }
        }
    }
    let mut seconds = frames.saturating_sub(pre_skip) as f64 / src.sr as f64;
    if units > 0 {
        let tb = src.time_base.ok_or("no time base")?;
        seconds += units.saturating_sub(src.gapless) as f64 * tb.numer.get() as f64 / tb.denom.get() as f64;
    }
    if let Some(e) = &src.edit {
        seconds = (seconds - e.skip as f64 / e.media_timescale as f64).clamp(0.0, e.seconds);
    }
    Ok(Probe { sr: src.sr, channels, seconds, seeks: opus })
}

/// The DiscardPadding of the last block of track `track` in a Matroska/WebM file, in Opus frames (48 kHz), or 0
/// if the file isn't Matroska, that block has none, or the walk meets anything it can't read (a cut-off file
/// keeps all its frames, as before). Walks only element headers: into the Segment and each Cluster, past
/// everything else by its size, so a file of hours takes a few milliseconds. Integer maths only.
fn mkv_end_padding(b: &[u8], track: u32) -> u64 {
    const SEGMENT: u32 = 0x1853_8067;
    const CLUSTER: u32 = 0x1F43_B675;
    const SIMPLE_BLOCK: u32 = 0xA3;
    const BLOCK_GROUP: u32 = 0xA0;
    const BLOCK: u32 = 0xA1;
    const DISCARD_PADDING: u32 = 0x75A2;
    if !b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return 0;
    }
    let track = u64::from(track);
    let (mut at, mut pad) = (0usize, 0i64);
    while at < b.len() {
        let Some((id, body, size)) = ebml_element(b, at) else { return 0 };
        if id == SEGMENT || id == CLUSTER {
            at = body; // walk into it, whether its size is known or not
            continue;
        }
        let Some(end) = size.and_then(|n| body.checked_add(n)).filter(|&e| e <= b.len()) else { return 0 };
        match id {
            SIMPLE_BLOCK if block_track(&b[body..end]) == Some(track) => pad = 0,
            BLOCK_GROUP => {
                let group = ebml_children(&b[..end], body);
                if group.iter().find(|c| c.0 == BLOCK).and_then(|c| block_track(c.1)) == Some(track) {
                    pad = group.iter().find(|c| c.0 == DISCARD_PADDING).map_or(0, |c| signed(c.1));
                }
            }
            _ => {}
        }
        at = end;
    }
    // Nanoseconds to frames, rounded (muxers round frames to nanoseconds, so this gives the frames back).
    let frames = (i128::from(pad.max(0)) * i128::from(opus::RATE) + 500_000_000) / 1_000_000_000;
    u64::try_from(frames).unwrap_or(0)
}

/// The child elements from `at` to the end of `b`, as (ID, body), up to the first one it can't read.
fn ebml_children(b: &[u8], mut at: usize) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    while let Some((id, body, Some(size))) = ebml_element(b, at) {
        let Some(end) = body.checked_add(size).filter(|&e| e <= b.len()) else { break };
        out.push((id, &b[body..end]));
        at = end;
    }
    out
}

/// The EBML element at `at`: (its ID, where its body starts, its size, None if unknown).
fn ebml_element(b: &[u8], at: usize) -> Option<(u32, usize, Option<usize>)> {
    let first = *b.get(at)?;
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > 4 {
        return None;
    }
    let id = b.get(at..at + id_len)?.iter().fold(0u32, |n, &x| (n << 8) | x as u32);
    let (size, size_len) = vint(b.get(at + id_len..)?)?;
    let unknown = size == (1u64 << (7 * size_len)) - 1;
    let size = if unknown { None } else { Some(usize::try_from(size).ok()?) };
    Some((id, at + id_len + size_len, size))
}

/// An EBML variable-length integer at the start of `b`, marker bit removed: (value, its length in bytes).
fn vint(b: &[u8]) -> Option<(u64, usize)> {
    let first = *b.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let rest = b.get(1..len)?;
    let value = rest.iter().fold(u64::from(first) & (0xFF >> len), |n, &x| (n << 8) | u64::from(x));
    Some((value, len))
}

/// The track number a Matroska Block or SimpleBlock is for.
fn block_track(block: &[u8]) -> Option<u64> {
    vint(block).map(|(n, _)| n)
}

/// A big-endian signed integer of 1 to 8 bytes (0 otherwise).
fn signed(v: &[u8]) -> i64 {
    if v.is_empty() || v.len() > 8 {
        return 0;
    }
    let init = if v[0] & 0x80 != 0 { -1i64 } else { 0 };
    v.iter().fold(init, |n, &x| (n << 8) | i64::from(x))
}

/// Append interleaved frames as mono: np.mean over channels in float32, a left-to-right sum, then one division.
fn push_mono(out: &mut Vec<f32>, interleaved: &[f32], channels: usize) {
    let inv = channels as f32;
    for frame in interleaved.chunks_exact(channels) {
        let mut s = 0.0f32;
        for &v in frame {
            s += v;
        }
        out.push(if channels == 1 { s } else { s / inv });
    }
}

/// The first edit of an MP4's sound track: skip `skip` units of `media_timescale`, then play `seconds`.
/// For an AAC track whose AudioSpecificConfig says HE-AAC or HE-AAC v2 outright (object type 5 or 29, "explicit
/// hierarchical signalling", `mp4a.40.5` / `mp4a.40.29`), the config of the plain AAC-LC core inside it, which
/// symphonia decodes; it refuses the HE-AAC config itself ("aac too complex"). symphonia has no SBR, so the core
/// gives the audio at half the output rate without the top octave the SBR data rebuilds, exactly as it already
/// does for files that signal HE-AAC only inside the stream (implicit signalling). PS (v2) gives the mono core.
/// None for any other config, which is left as it is.
fn aac_core_config(asc: &[u8]) -> Option<AacCore> {
    let mut r = Bits { b: asc, at: 0 };
    let object_type = |r: &mut Bits| match r.take(5)? {
        31 => Some(32 + r.take(6)?),
        t => Some(t),
    };
    // The sampling frequency index, with its 24-bit rate when the index is the escape (15), as written.
    let rate = |r: &mut Bits| match r.take(4)? {
        15 => Some((15u32 << 24 | r.take(24)?, 28)),
        i => Some((i, 4)),
    };
    if !matches!(object_type(&mut r)?, 5 | 29) {
        return None;
    }
    let (core_rate, rate_bits) = rate(&mut r)?;
    let channels = r.take(4)?;
    let _output_rate = rate(&mut r)?;
    // The core must be AAC-LC with a GASpecificConfig of 1024-sample frames, no core coder and no extension.
    if object_type(&mut r)? != 2 || r.take(3)? != 0 {
        return None;
    }
    let layout = match channels {
        1 => layouts::CHANNEL_LAYOUT_MONO,
        2 => layouts::CHANNEL_LAYOUT_STEREO,
        _ => return None, // symphonia decodes at most two channels of AAC
    };
    let sample_rate = match core_rate {
        i if i >> 24 == 15 => i & 0xff_ffff,
        i => *AAC_RATES.get(i as usize)?,
    };
    let mut w = BitWriter::default();
    w.put(2, 5);
    w.put(core_rate, rate_bits);
    w.put(channels, 4);
    w.put(0, 3);
    Some(AacCore { config: w.finish(), sample_rate, channels: layout })
}

/// The MPEG-4 audio sampling frequencies by index (ISO/IEC 14496-3, 1.6.3.4).
const AAC_RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

/// The AAC-LC core of an HE-AAC track: its AudioSpecificConfig, rate and channels.
struct AacCore {
    config: Vec<u8>,
    sample_rate: u32,
    channels: Channels,
}

/// Reads bits most significant first.
struct Bits<'a> {
    b: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn take(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.b.get(self.at / 8)?;
            v = v << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Some(v)
    }
}

/// Writes bits most significant first, padding the last byte with zeros.
#[derive(Default)]
struct BitWriter {
    out: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    fn put(&mut self, v: u32, n: u32) {
        for i in (0..n).rev() {
            if self.bits.is_multiple_of(8) {
                self.out.push(0);
            }
            if v >> i & 1 == 1 {
                *self.out.last_mut().unwrap() |= 0x80 >> (self.bits % 8);
            }
            self.bits += 1;
        }
    }

    fn finish(self) -> Vec<u8> {
        self.out
    }
}

struct Mp4Edit {
    skip: u64,
    media_timescale: u64,
    seconds: f64,
}

impl Mp4Edit {
    /// The samples the edit plays. symphonia (0.5 and 0.6) ignores MP4 edit lists, which is where AAC files say how much
    /// priming to drop.
    fn apply(&self, samples: Vec<f32>, sr: u32) -> Vec<f32> {
        let (skip, keep) = self.frames(sr);
        let end = skip.saturating_add(keep).min(samples.len());
        samples[skip.min(end)..end].to_vec()
    }

    /// (frames to skip, frames to keep) at `sr`.
    fn frames(&self, sr: u32) -> (usize, usize) {
        let skip = ((self.skip as f64) * sr as f64 / self.media_timescale as f64).round() as usize;
        let keep = (self.seconds * sr as f64).round() as usize;
        (skip, keep)
    }
}

fn be32(b: &[u8], i: usize) -> Option<u64> {
    b.get(i..i + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as u64)
}

fn be64(b: &[u8], i: usize) -> Option<u64> {
    b.get(i..i + 8).map(|s| u64::from_be_bytes(s.try_into().unwrap()))
}

/// The boxes directly inside `b`: (type, contents).
fn boxes(b: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= b.len() {
        let (mut size, mut head) = (be32(b, i).unwrap_or(0), 8usize);
        if size == 1 {
            size = be64(b, i + 8).unwrap_or(0);
            head = 16;
        } else if size == 0 {
            size = (b.len() - i) as u64;
        }
        // A damaged or hostile 64-bit size can be anything: stop at one that runs past the end, without letting
        // `i + size` wrap (or a u64 size truncate on a 32-bit target) into a range that passes the check.
        let end = usize::try_from(size).ok().and_then(|s| i.checked_add(s));
        let Some(end) = end.filter(|&e| size >= head as u64 && e <= b.len()) else {
            break;
        };
        out.push((&b[i + 4..i + 8], &b[i + head..end]));
        i = end;
    }
    out
}

fn child<'a>(b: &'a [u8], kind: &[u8]) -> Option<&'a [u8]> {
    boxes(b).into_iter().find(|(k, _)| *k == kind).map(|(_, c)| c)
}

/// The timescale field of an mvhd or mdhd box, version 0 or 1.
fn timescale(full: &[u8]) -> Option<u64> {
    if full.first()? == &1 {
        be32(full, 20)
    } else {
        be32(full, 12)
    }
}

fn mp4_edit(bytes: &[u8]) -> Option<Mp4Edit> {
    let (moov, movie_ts) = movie(bytes)?;
    let (trak, mdia) = sound_track(moov)?;
    let media_ts = timescale(child(mdia, b"mdhd")?)?;
    let (dur, skip) = first_edit(child(child(trak, b"edts")?, b"elst")?)?;
    if movie_ts == 0 || media_ts == 0 || skip == u32::MAX as u64 || skip == u64::MAX {
        return None; // an empty edit (a gap); leave the track as it is
    }
    // A segment duration of 0 plays the rest of the track: fragmented MP4s (SoundCloud's, for one) write it,
    // since the moov is written before the length is known (ISO/IEC 14496-12, 8.6.6). Infinity keeps every
    // frame after the skip: `frames` saturates it to usize::MAX and `probe` clamps to it.
    let seconds = if dur == 0 { f64::INFINITY } else { dur as f64 / movie_ts as f64 };
    Some(Mp4Edit { skip, media_timescale: media_ts, seconds })
}

/// An MP4's moov box and its movie timescale (None for anything that isn't an MP4).
fn movie(bytes: &[u8]) -> Option<(&[u8], u64)> {
    if bytes.get(4..8)? != b"ftyp" {
        return None;
    }
    let moov = child(bytes, b"moov")?;
    Some((moov, timescale(child(moov, b"mvhd")?)?))
}

/// The first sound trak in moov and its mdia box (None also when a trak before it has no mdia).
fn sound_track(moov: &[u8]) -> Option<(&[u8], &[u8])> {
    for (kind, trak) in boxes(moov) {
        if kind != b"trak" {
            continue;
        }
        let mdia = child(trak, b"mdia")?;
        if child(mdia, b"hdlr").and_then(|h| h.get(8..12)) == Some(b"soun") {
            return Some((trak, mdia));
        }
    }
    None
}

/// The first entry of an elst box: (segment duration in movie units, media time), version 0 or 1.
fn first_edit(elst: &[u8]) -> Option<(u64, u64)> {
    if be32(elst, 4)? < 1 {
        return None;
    }
    if elst.first()? == &1 {
        Some((be64(elst, 8)?, be64(elst, 16)?))
    } else {
        Some((be32(elst, 8)?, be32(elst, 12)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 16-bit mono WAV header declaring `rate` Hz, then `n` silent samples.
    fn wav(rate: u32, n: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + 2 * n).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes()); // PCM
        b.extend_from_slice(&1u16.to_le_bytes()); // mono
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&rate.wrapping_mul(2).to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(2 * n).to_le_bytes());
        b.resize(b.len() + 2 * n as usize, 0);
        b
    }

    /// 100 bytes: an ftyp box, then a box whose 64-bit size makes `offset + size` wrap past zero.
    fn wrapping_mp4() -> Vec<u8> {
        let mut b = vec![0, 0, 0, 16];
        b.extend_from_slice(b"ftypM4A \0\0\0\0");
        b.extend_from_slice(&[0, 0, 0, 1]);
        b.extend_from_slice(b"moov");
        b.extend_from_slice(&u64::MAX.to_be_bytes());
        b.resize(100, 0);
        b
    }

    #[test]
    fn a_box_size_that_wraps_stops_the_walk() {
        let b = wrapping_mp4();
        assert_eq!(boxes(&b).len(), 1);
        assert!(mp4_edit(&b).is_none());
        assert!(decode(b).is_err());
        // Any size past the end, 32- or 64-bit, ends the walk too.
        for big in [u64::MAX - 15, u64::MAX - 16, 1 << 40, 85, 101] {
            let mut b = wrapping_mp4();
            b[24..32].copy_from_slice(&big.to_be_bytes());
            assert_eq!(boxes(&b).len(), 1, "size {big}");
        }
    }

    #[test]
    fn boxes_still_read_well_formed_files() {
        let mut b = wrapping_mp4();
        b[24..32].copy_from_slice(&84u64.to_be_bytes()); // exactly to the end
        let found = boxes(&b);
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].0, b"moov");
        assert_eq!(found[1].1.len(), 84 - 16);
    }

    /// An MP4's boxes down to the sound track's edit list: (segment duration, media time), mvhd timescale 1000,
    /// mdhd timescale 44100.
    fn mp4_with_edit(dur: u32, skip: u32) -> Vec<u8> {
        fn bx(kind: &[u8], body: &[u8]) -> Vec<u8> {
            let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(kind);
            b.extend_from_slice(body);
            b
        }
        let mut mvhd = vec![0u8; 100];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let mut mdhd = vec![0u8; 24];
        mdhd[12..16].copy_from_slice(&44100u32.to_be_bytes());
        let mut hdlr = vec![0u8; 24];
        hdlr[8..12].copy_from_slice(b"soun");
        let mut elst = vec![0, 0, 0, 0, 0, 0, 0, 1];
        elst.extend_from_slice(&dur.to_be_bytes());
        elst.extend_from_slice(&skip.to_be_bytes());
        elst.extend_from_slice(&[0, 1, 0, 0]);
        let mdia = bx(b"mdia", &[bx(b"mdhd", &mdhd), bx(b"hdlr", &hdlr)].concat());
        let trak = bx(b"trak", &[bx(b"edts", &bx(b"elst", &elst)), mdia].concat());
        let mut b = bx(b"ftyp", b"iso5\0\0\0\0iso5");
        b.extend(bx(b"moov", &[bx(b"mvhd", &mvhd), trak].concat()));
        b
    }

    #[test]
    fn an_edit_of_zero_length_plays_to_the_end() {
        // Fragmented MP4s write a segment duration of 0: the skip still applies and nothing is cut at the end.
        let e = mp4_edit(&mp4_with_edit(0, 2048)).expect("an edit");
        let (skip, keep) = e.frames(44100);
        assert_eq!(skip, 2048);
        assert_eq!(keep, usize::MAX);
        assert_eq!(e.apply(vec![0.5; 10_000], 44100).len(), 10_000 - 2048);
        // An edit with a length still cuts there.
        let e = mp4_edit(&mp4_with_edit(100, 2048)).expect("an edit");
        assert_eq!(e.frames(44100), (2048, 4410));
        assert_eq!(e.apply(vec![0.5; 10_000], 44100).len(), 4410);
    }

    #[test]
    fn sample_rates_outside_the_range_are_refused() {
        for rate in [4_000_000_000, 768_001, 999] {
            let e = decode(wav(rate, 4000)).err().unwrap_or_default();
            assert!(e.contains("sample rate"), "{rate}: {e}");
        }
        for rate in [8_000, 44_100, 768_000] {
            let d = decode(wav(rate, 4000)).unwrap();
            assert_eq!((d.sr, d.samples.len()), (rate, 4000));
        }
    }

    #[test]
    fn he_aac_configs_become_their_aac_lc_core() {
        // HE-AAC: core 22.05 kHz stereo, output 44.1 kHz, core AAC-LC. -> AAC-LC 22.05 kHz stereo.
        let core = aac_core_config(&[0x2B, 0x92, 0x08, 0x00]).unwrap();
        assert_eq!((core.config, core.sample_rate, core.channels.count()), (vec![0x13, 0x90], 22_050, 2));
        // HE-AAC v2 (PS): the core is mono.
        let core = aac_core_config(&[0xEB, 0x8A, 0x08, 0x00]).unwrap();
        assert_eq!((core.config, core.sample_rate, core.channels.count()), (vec![0x13, 0x88], 22_050, 1));
        // An escaped core rate is written back as it was: 5 | 15 + 20000 | 2 | 4 | 2 | 000.
        let mut w = BitWriter::default();
        for (v, n) in [(5, 5), (15, 4), (20_000, 24), (2, 4), (4, 4), (2, 5), (0, 3)] {
            w.put(v, n);
        }
        let core = aac_core_config(&w.finish()).unwrap();
        let mut want = BitWriter::default();
        for (v, n) in [(2, 5), (15, 4), (20_000, 24), (2, 4), (0, 3)] {
            want.put(v, n);
        }
        assert_eq!((core.config, core.sample_rate), (want.finish(), 20_000));
    }

    #[test]
    fn other_aac_configs_are_left_alone() {
        for asc in [
            &[0x13, 0x90][..],             // AAC-LC already
            &[0x2B, 0x92, 0x08][..],       // HE-AAC cut short
            &[0x2B, 0x92, 0x18, 0x00][..], // core is AAC Main, not LC
            &[0x2B, 0x92, 0x08, 0x80][..], // core with 960-sample frames
            &[0x2B, 0xB2, 0x08, 0x00][..], // 6 channels: more than symphonia decodes
            &[][..],
        ] {
            assert!(aac_core_config(asc).is_none(), "{asc:02x?}");
        }
    }

    #[test]
    fn symphonia_decodes_the_core_of_an_he_aac_track() {
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_AAC).with_sample_rate(44_100).with_extra_data(vec![0x2B, 0x92, 0x08, 0x00].into());
        let make = |p: &AudioCodecParameters| {
            symphonia::default::get_codecs().make_audio_decoder(p, &AudioDecoderOptions::default()).map(|_| ())
        };
        let e = make(&params).unwrap_err().to_string();
        assert!(e.contains("too complex"), "{e}");
        let core = aac_core_config(params.extra_data.as_deref().unwrap()).unwrap();
        params.with_sample_rate(core.sample_rate).with_channels(core.channels).with_extra_data(core.config.into());
        make(&params).unwrap();
    }

    /// 16-bit mono AIFF at 44.1 kHz of `pcm`.
    fn aiff(pcm: &[i16]) -> Vec<u8> {
        let data = 8 + 2 * pcm.len() as u32;
        let mut b = b"FORM".to_vec();
        b.extend_from_slice(&(4 + 26 + 8 + data).to_be_bytes());
        b.extend_from_slice(b"AIFFCOMM");
        b.extend_from_slice(&18u32.to_be_bytes());
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&(pcm.len() as u32).to_be_bytes());
        b.extend_from_slice(&16u16.to_be_bytes());
        b.extend_from_slice(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]); // 44100 as an 80-bit float
        b.extend_from_slice(b"SSND");
        b.extend_from_slice(&data.to_be_bytes());
        b.extend_from_slice(&[0; 8]);
        for s in pcm {
            b.extend_from_slice(&s.to_be_bytes());
        }
        b
    }

    #[test]
    fn aiff_decodes() {
        let pcm: Vec<i16> = (0..4410).map(|i| ((i as f32 * 0.05).sin() * 8000.0) as i16).collect();
        let d = decode(aiff(&pcm)).unwrap();
        assert_eq!((d.sr, d.samples.len()), (44_100, pcm.len()));
        for (got, want) in d.samples.iter().zip(&pcm) {
            assert!((got - *want as f32 / 32768.0).abs() < 1e-6);
        }
    }

    #[test]
    fn a_huge_sample_rate_is_an_error_from_load() {
        assert!(crate::load(wav(4_000_000_000, 4000)).is_err());
    }

    use crate::testaudio as ta;

    /// Two seconds of the test signal, in Ogg and in WebM, with the source samples.
    fn opus_files(channels: usize) -> (Vec<f32>, Vec<u8>, Vec<u8>) {
        let pcm = ta::signal(2.0, channels);
        let (packets, pre_skip) = ta::encode(&pcm, channels);
        let frames = pcm.len() / channels;
        (
            pcm.clone(),
            ta::ogg(&packets, channels, pre_skip, frames),
            ta::webm_trimmed(&packets, channels, pre_skip, frames),
        )
    }

    /// The error of `got` against `want` shifted by `lag` frames, relative to `want`'s level, past the first 20 ms.
    fn error_at(got: &[f32], want: &[f32], channels: usize, lag: isize) -> f64 {
        let (mut err, mut level) = (0.0f64, 0.0f64);
        let frames = (got.len().min(want.len()) / channels) as isize;
        for f in 960..frames - 960 {
            for c in 0..channels as isize {
                let w = want[((f + lag) * channels as isize + c) as usize] as f64;
                let g = got[(f * channels as isize + c) as usize] as f64;
                err += (g - w).powi(2);
                level += w.powi(2);
            }
        }
        (err / level).sqrt()
    }

    #[test]
    fn webm_end_padding_is_trimmed_only_when_the_file_reads_to_its_end() {
        let pcm = ta::signal(2.0, 2);
        let (packets, pre_skip) = ta::encode(&pcm, 2);
        let full: usize = packets.iter().map(|p| opus::packet_frames(p)).sum::<usize>() - pre_skip;
        let webm = ta::webm_trimmed(&packets, 2, pre_skip, 96_000);
        assert_eq!(mkv_end_padding(&webm, 1), (full - 96_000) as u64);
        assert_eq!(mkv_end_padding(&webm, 2), 0, "another track's block");
        assert_eq!(decode(webm.clone()).unwrap().samples.len(), 96_000);
        assert_eq!(probe(webm.clone()).unwrap().seconds, 2.0);
        // A range far enough in to seek ends at the same frame.
        assert_eq!(decode_range(webm.clone(), 1.5, None).unwrap().frames(), 24_000);
        assert_eq!(decode_range(webm.clone(), 2.5, None).unwrap().frames(), 0);
        // Cut off in the last block: the walk can't reach the end, so nothing is trimmed (and nothing breaks).
        let cut = webm[..webm.len() - 3].to_vec();
        assert_eq!(mkv_end_padding(&cut, 1), 0);
        // Written without DiscardPadding: the padding stays, as before.
        assert_eq!(decode(ta::webm(&packets, 2, pre_skip)).unwrap().samples.len(), full);
        // Not Matroska, or junk where an element should be.
        assert_eq!(mkv_end_padding(&ta::ogg(&packets, 2, pre_skip, 96_000), 1), 0);
        let mut junk = webm.clone();
        junk.extend_from_slice(&[0x00, 0x00]);
        assert_eq!(mkv_end_padding(&junk, 1), 0);
    }

    #[test]
    fn ebml_reads_ids_sizes_and_signed_values() {
        assert_eq!(ebml_element(&[0xA3, 0x81, 0], 0), Some((0xA3, 2, Some(1))));
        assert_eq!(
            ebml_element(&[0x1F, 0x43, 0xB6, 0x75, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], 0),
            Some((0x1F43_B675, 12, None))
        );
        assert_eq!(ebml_element(&[0x00, 0x81], 0), None);
        assert_eq!(ebml_element(&[0x75, 0xA2], 0), None);
        assert_eq!(signed(&[0x00, 0xCD, 0xFE, 0x60]), 13_500_000);
        assert_eq!(signed(&[0xFF, 0x38]), -200);
        assert_eq!(signed(&[]), 0);
    }

    #[test]
    fn opus_in_ogg_and_webm_decodes_in_time_with_the_source() {
        for channels in [1, 2] {
            let (pcm, ogg, webm) = opus_files(channels);
            for (name, file) in [("ogg", ogg), ("webm", webm)] {
                let d = decode_range(file, 0.0, None).unwrap();
                assert_eq!((d.sr, d.channels), (48_000, channels), "{name}");
                // Ogg's last page trims the padding, WebM's last block its DiscardPadding.
                assert_eq!(d.frames(), 96_000, "{name}");
                // Pre-skip dropped: the audio lines up with the source, and not 312 frames either way.
                let e = error_at(&d.samples, &pcm, channels, 0);
                assert!(e < 0.1, "{name} {channels}: error {e}");
                for lag in [-312, -48, 48, 312] {
                    assert!(error_at(&d.samples, &pcm, channels, lag) > 2.0 * e, "{name} lag {lag}");
                }
            }
        }
    }

    #[test]
    fn opus_goes_through_load_and_the_mix_meter() {
        let (_, ogg, webm) = opus_files(2);
        for file in [ogg, webm] {
            let d = decode(file.clone()).unwrap();
            assert_eq!(d.sr, 48_000);
            assert!(d.mix.is_some());
            let y = crate::load(file).unwrap();
            assert!((y.len() as i64 - 44_100).abs() <= 450, "{}", y.len());
        }
    }

    #[test]
    fn a_range_is_the_same_frames_as_the_whole_file() {
        let (_, ogg, webm) = opus_files(2);
        let mut tone = wav(8_000, 16_000);
        for (i, v) in tone[44..].as_chunks_mut::<2>().0.iter_mut().enumerate() {
            v.copy_from_slice(&((i % 100) as i16 * 300).to_le_bytes());
        }
        for file in [ogg, webm, tone] {
            let whole = decode_range(file.clone(), 0.0, None).unwrap();
            let (sr, ch) = (whole.sr as usize, whole.channels);
            let part = decode_range(file.clone(), 0.5, Some(1.25)).unwrap();
            assert_eq!(part.samples, whole.samples[sr / 2 * ch..sr * 5 / 4 * ch]);
            let tail = decode_range(file.clone(), 1.5, None).unwrap();
            assert_eq!(tail.samples, whole.samples[sr * 3 / 2 * ch..]);
            assert_eq!(decode_range(file.clone(), 9.0, Some(10.0)).unwrap().frames(), 0);
            // The mono decode `load` uses is the same audio, mixed down.
            let mono = decode(file.clone()).unwrap().samples;
            let mut mixed = Vec::new();
            push_mono(&mut mixed, &whole.samples, ch);
            assert_eq!(mono, mixed);
            for (start, end) in [(-1.0, None), (2.0, Some(1.0)), (f64::NAN, None), (0.0, Some(f64::INFINITY))] {
                assert!(decode_range(file.clone(), start, end).is_err(), "{start} {end:?}");
            }
        }
    }

    /// The decoded packets `f` takes.
    fn packets_decoded<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let before = DECODED.with(|n| n.get());
        let r = f();
        (r, DECODED.with(|n| n.get()) - before)
    }

    /// The largest difference between `got` and `want`, relative to `want`'s peak.
    fn worst(got: &[f32], want: &[f32]) -> f32 {
        let peak = want.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        got.iter().zip(want).fold(0.0f32, |m, (g, w)| m.max((g - w).abs())) / peak
    }

    #[test]
    fn an_opus_range_far_in_seeks_and_is_close_to_the_whole_decode() {
        for channels in [1, 2] {
            let pcm = ta::signal(12.0, channels);
            let (packets, pre_skip) = ta::encode(&pcm, channels);
            let files = [
                ("ogg", ta::ogg(&packets, channels, pre_skip, 12 * 48_000)),
                ("webm", ta::webm(&packets, channels, pre_skip)),
            ];
            for (name, file) in files {
                let whole = decode_range(file.clone(), 0.0, None).unwrap();
                let ch = channels;
                for (start, end) in [(7.3, Some(9.05)), (2.0, Some(2.5)), (10.0, None), (11.99, Some(30.0))] {
                    let (part, n) = packets_decoded(|| decode_range(file.clone(), start, end).unwrap());
                    let (a, b) = (
                        (start * 48_000.0).round() as usize,
                        end.map_or(whole.frames(), |e| ((e * 48_000.0).round() as usize).min(whole.frames())),
                    );
                    let want = &whole.samples[a * ch..b * ch];
                    assert_eq!(part.frames(), b - a, "{name} {start}");
                    // The decoder starts fresh 500+ ms before the range, so it has settled by then: very close to the
                    // whole decode, not the same bits.
                    let w = worst(&part.samples, want);
                    assert!(w < 0.005, "{name} {channels} {start}: worst {w}");
                    // Only the packets from the pre-roll on (500 to 520 ms before the range, 20 ms each) are decoded.
                    let span = end.map_or(12.0, |e: f64| e.min(12.0)) - start;
                    let most = ((span + 0.52) / 0.02).ceil() as usize + 2;
                    assert!(n <= most, "{name} {start}: {n} packets, want at most {most}");
                }
            }
        }
    }

    #[test]
    fn an_opus_range_after_a_packet_of_unknown_length_decodes_from_the_start() {
        let pcm = ta::signal(12.0, 2);
        let (mut packets, pre_skip) = ta::encode(&pcm, 2);
        // Code 3 with a frame count of 0: no length to count, so the range can't tell where it is without decoding.
        packets[100] = vec![(30 << 3) | 3, 0];
        for file in [ta::ogg(&packets, 2, pre_skip, 12 * 48_000), ta::webm(&packets, 2, pre_skip)] {
            let whole = decode_range(file.clone(), 0.0, None).unwrap();
            let (part, n) = packets_decoded(|| decode_range(file, 7.3, Some(8.0)).unwrap());
            assert_eq!(part.samples, whole.samples[(7.3 * 48_000.0f64).round() as usize * 2..8 * 48_000 * 2]);
            assert!(n >= 400, "{n}");
        }
    }

    #[test]
    fn an_opus_range_past_the_end_is_empty_without_decoding() {
        let (_, ogg, webm) = opus_files(2);
        for file in [ogg, webm] {
            let (part, n) = packets_decoded(|| decode_range(file, 5.0, Some(6.0)).unwrap());
            assert_eq!((part.frames(), part.sr, part.channels, n), (0, 48_000, 2, 0));
        }
    }

    #[test]
    fn a_range_near_the_start_is_exact() {
        let (_, ogg, webm) = opus_files(2);
        for file in [ogg, webm] {
            let whole = decode_range(file.clone(), 0.0, None).unwrap();
            let part = decode_range(file, 1.9, None).unwrap();
            assert_eq!(part.samples, whole.samples[(1.9 * 48_000.0f64).round() as usize * 2..]);
        }
    }

    #[test]
    fn probe_reads_the_length_without_decoding() {
        let (_, ogg, webm) = opus_files(2);
        let p = probe(ogg).unwrap();
        assert_eq!((p.sr, p.channels, p.seconds, p.seeks), (48_000, 2, 2.0, true));
        let p = probe(webm).unwrap();
        assert_eq!((p.sr, p.channels), (48_000, 2));
        assert!((2.0..=2.02).contains(&p.seconds), "{}", p.seconds);
        assert_eq!(probe(wav(8_000, 12_000)).unwrap(), Probe { sr: 8_000, channels: 1, seconds: 1.5, seeks: false });
        assert!(probe(b"not audio at all".to_vec()).is_err());
    }

    #[test]
    fn a_damaged_opus_packet_is_concealed_and_keeps_the_time() {
        let pcm = ta::signal(2.0, 2);
        let (mut packets, pre_skip) = ta::encode(&pcm, 2);
        let good = decode_range(ta::ogg(&packets, 2, pre_skip, 96_000), 0.0, None).unwrap();
        // Two 10 ms CELT frames of equal size (code 1) need an even number of bytes after the TOC byte. The
        // packet's length is still 20 ms, so the demuxer's timing stays as it was.
        packets[50] = vec![(30 << 3) | 1, 1, 2, 3];
        let bad = decode_range(ta::ogg(&packets, 2, pre_skip, 96_000), 0.0, None).unwrap();
        assert_eq!(bad.frames(), good.frames());
        assert_eq!(bad.samples[..48 * 960 * 2], good.samples[..48 * 960 * 2]);
    }

    #[test]
    fn a_damaged_short_packet_is_concealed_for_its_own_length() {
        let pcm = ta::signal(2.0, 2);
        let (mut packets, pre_skip) = ta::encode(&pcm, 2);
        let good = decode_range(ta::webm(&packets, 2, pre_skip), 0.0, None).unwrap();
        // 10 ms (two 5 ms frames) where 20 ms packets came before; the decoder refuses it (odd payload).
        packets[50] = vec![(29 << 3) | 1, 1, 2, 3];
        let bad = decode_range(ta::webm(&packets, 2, pre_skip), 0.0, None).unwrap();
        assert_eq!(bad.frames(), good.frames() - 480);
        assert_eq!(bad.samples[..48 * 960 * 2], good.samples[..48 * 960 * 2]);
    }

    #[test]
    fn packets_over_1500_bytes_decode() {
        // 60 ms packets at 400 kbit/s are about 3,000 bytes: three frames, each under Opus's 1,275-byte limit.
        let pcm = ta::signal(2.0, 2);
        let (packets, pre_skip) = ta::encode_with(&pcm, 2, 2880, 400_000);
        assert!(packets.iter().any(|p| p.len() > 1500), "{}", packets.iter().map(Vec::len).max().unwrap_or(0));
        for file in [ta::ogg(&packets, 2, pre_skip, 96_000), ta::webm(&packets, 2, pre_skip)] {
            let d = decode_range(file, 0.0, None).unwrap();
            let e = error_at(&d.samples, &pcm, 2, 0);
            assert!(e < 0.1, "error {e}");
        }
    }

    #[test]
    fn surround_opus_is_refused() {
        let pcm = ta::signal(0.5, 2);
        let (packets, _) = ta::encode(&pcm, 2);
        let mut head = ta::opus_head(2, 312);
        head[9] = 6;
        head[18] = 1;
        head.extend_from_slice(&[4, 2, 0, 4, 1, 2, 3, 5]);
        let e = decode(ta::webm_with_head(&packets, 6, &head)).err().unwrap_or_default();
        assert!(e.contains("more than two channels"), "{e}");
    }

    #[test]
    fn a_bad_opus_header_is_an_error() {
        let pcm = ta::signal(0.5, 2);
        let (packets, _) = ta::encode(&pcm, 2);
        // Three channels in mapping family 0. symphonia's Ogg reader refuses that header itself; its Matroska
        // reader passes it on to ours.
        assert!(decode(ta::ogg(&packets, 3, 312, 24_000)).is_err());
        let e = decode(ta::webm(&packets, 3, 312)).err().unwrap_or_default();
        assert!(e.contains("more than two channels"), "{e}");
        let mut head = ta::opus_head(2, 312);
        head[8] = 0x10; // a version this decoder doesn't know
        let e = decode(ta::webm_with_head(&packets, 2, &head)).err().unwrap_or_default();
        assert!(e.contains("bad Opus header"), "{e}");
    }

    /// Writes the test Opus files to $OPUS_FIXTURES, for the workflow that compares the native and WebAssembly
    /// builds on them (.github/workflows/test.yml).
    #[test]
    #[ignore]
    fn write_opus_fixtures() {
        let dir = std::env::var("OPUS_FIXTURES").expect("OPUS_FIXTURES");
        std::fs::create_dir_all(&dir).unwrap();
        for channels in [1, 2] {
            let pcm = ta::signal(12.0, channels);
            let (packets, pre_skip) = ta::encode(&pcm, channels);
            let frames = pcm.len() / channels;
            std::fs::write(format!("{dir}/test-{channels}.opus"), ta::ogg(&packets, channels, pre_skip, frames))
                .unwrap();
            std::fs::write(
                format!("{dir}/test-{channels}.webm"),
                ta::webm_trimmed(&packets, channels, pre_skip, frames),
            )
            .unwrap();
        }
    }
}
