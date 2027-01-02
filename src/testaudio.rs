//! Tests only: Opus audio made at test time, so the repository holds no audio files. `opus-rs` (a dev-dependency)
//! encodes a signal, and the small writers here wrap its packets in Ogg (RFC 7845) and WebM (Matroska), the two
//! ways music sites send Opus.

use opus_rs::{Application, OpusEncoder};

pub const RATE: usize = 48_000;
/// 20 ms packets.
const FRAME: usize = 960;

/// `seconds` of interleaved test signal: a 440 Hz tone on the left (or the only) channel and 660 Hz on the right,
/// with a short burst of noise every half second so the music is not one steady tone.
pub fn signal(seconds: f64, channels: usize) -> Vec<f32> {
    let n = (seconds * RATE as f64) as usize;
    let mut seed = 12345u32;
    let mut out = Vec::with_capacity(n * channels);
    for i in 0..n {
        let t = i as f32 / RATE as f32;
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let noise = if i % 24_000 < 1_200 { ((seed >> 9) as f32 / (1 << 23) as f32 - 1.0) * 0.2 } else { 0.0 };
        for c in 0..channels {
            let f = if c == 0 { 440.0 } else { 660.0 };
            out.push(0.4 * (2.0 * std::f32::consts::PI * f * t).sin() + noise);
        }
    }
    out
}

/// Opus packets of the signal and the encoder's pre-skip, with silence after the signal to flush the encoder
/// (its lookahead), as encoders do.
pub fn encode(pcm: &[f32], channels: usize) -> (Vec<Vec<u8>>, usize) {
    encode_with(pcm, channels, FRAME, 96_000 * channels as i32)
}

/// As `encode`, with `frame` samples per packet (120 to 2880) at `bitrate` bits per second.
pub fn encode_with(pcm: &[f32], channels: usize, frame: usize, bitrate: i32) -> (Vec<Vec<u8>>, usize) {
    let mut enc = OpusEncoder::new(RATE as i32, channels, Application::Audio).expect("encoder");
    enc.bitrate_bps = bitrate;
    let pre_skip = enc.lookahead();
    let mut padded = pcm.to_vec();
    let frames = (pcm.len() / channels + pre_skip).div_ceil(frame) * frame;
    padded.resize(frames * channels, 0.0);
    let mut out = vec![0u8; 8000];
    let packets = padded
        .chunks(frame * channels)
        .map(|samples| {
            let n = enc.encode(samples, frame, &mut out).expect("encode");
            out[..n].to_vec()
        })
        .collect();
    (packets, pre_skip)
}

pub fn opus_head(channels: usize, pre_skip: usize) -> Vec<u8> {
    let mut b = b"OpusHead".to_vec();
    b.extend_from_slice(&[1, channels as u8]);
    b.extend_from_slice(&(pre_skip as u16).to_le_bytes());
    b.extend_from_slice(&(RATE as u32).to_le_bytes());
    b.extend_from_slice(&0i16.to_le_bytes());
    b.push(0);
    b
}

/// An Ogg Opus file: the two header pages, then one page per packet. The last page's granule position says
/// where the audio ends (`frames` after the pre-skip), so a decoder trims the padding.
pub fn ogg(packets: &[Vec<u8>], channels: usize, pre_skip: usize, frames: usize) -> Vec<u8> {
    let serial = 0x7461_7374;
    let mut out = Vec::new();
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&4u32.to_le_bytes());
    tags.extend_from_slice(b"test");
    tags.extend_from_slice(&0u32.to_le_bytes());
    ogg_page(&mut out, serial, 0, 0x02, 0, &opus_head(channels, pre_skip));
    ogg_page(&mut out, serial, 1, 0, 0, &tags);
    let mut decoded = 0;
    for (i, p) in packets.iter().enumerate() {
        let last = i + 1 == packets.len();
        decoded += crate::opus::packet_frames(p);
        // A granule position counts every decoded sample, pre-skip included.
        let granule = if last { pre_skip + frames } else { decoded };
        ogg_page(&mut out, serial, i as u32 + 2, if last { 0x04 } else { 0 }, granule as u64, p);
    }
    out
}

fn ogg_page(out: &mut Vec<u8>, serial: u32, seq: u32, flags: u8, granule: u64, packet: &[u8]) {
    let start = out.len();
    out.extend_from_slice(b"OggS");
    out.extend_from_slice(&[0, flags]);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC, filled in below
    let mut lacing = vec![255u8; packet.len() / 255];
    lacing.push((packet.len() % 255) as u8);
    out.push(lacing.len() as u8);
    out.extend_from_slice(&lacing);
    out.extend_from_slice(packet);
    let crc = ogg_crc(&out[start..]);
    out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
}

/// Ogg's CRC-32: polynomial 0x04c11db7, no reflection, starting from 0.
fn ogg_crc(b: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &byte in b {
        crc ^= (byte as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 { (crc << 1) ^ 0x04c1_1db7 } else { crc << 1 };
        }
    }
    crc
}

/// A WebM file as YouTube sends Opus: one track, a cluster every 250 packets, one SimpleBlock per packet.
pub fn webm(packets: &[Vec<u8>], channels: usize, pre_skip: usize) -> Vec<u8> {
    webm_with_head(packets, channels, &opus_head(channels, pre_skip))
}

/// As `webm`, with the end padding marked as ffmpeg's muxer does: the last packet in a BlockGroup whose
/// DiscardPadding is the frames past `frames` (after the pre-skip), in nanoseconds.
pub fn webm_trimmed(packets: &[Vec<u8>], channels: usize, pre_skip: usize, frames: usize) -> Vec<u8> {
    webm_from(packets, channels, &opus_head(channels, pre_skip), Some(frames))
}

/// As `webm`, with the given OpusHead as the track's codec private data.
pub fn webm_with_head(packets: &[Vec<u8>], channels: usize, head: &[u8]) -> Vec<u8> {
    webm_from(packets, channels, head, None)
}

fn webm_from(packets: &[Vec<u8>], channels: usize, head: &[u8], frames: Option<usize>) -> Vec<u8> {
    let pre_skip = u16::from_le_bytes([head[10], head[11]]) as u64;
    let header = el(
        0x1A45DFA3,
        &[
            el(0x4286, &uint(1)),
            el(0x42F7, &uint(1)),
            el(0x42F2, &uint(4)),
            el(0x42F3, &uint(8)),
            el(0x4282, b"webm"),
            el(0x4287, &uint(4)),
            el(0x4285, &uint(2)),
        ]
        .concat(),
    );
    let info = el(
        0x1549A966,
        &[el(0x2AD7B1, &uint(1_000_000)), el(0x4D80, b"tastr test"), el(0x5741, b"tastr test")].concat(),
    );
    let audio = el(0xE1, &[el(0xB5, &(RATE as f64).to_be_bytes()), el(0x9F, &uint(channels as u64))].concat());
    let entry = el(
        0xAE,
        &[
            el(0xD7, &uint(1)),
            el(0x73C5, &uint(1)),
            el(0x83, &uint(2)),
            el(0x86, b"A_OPUS"),
            el(0x63A2, head),
            el(0x56AA, &uint(pre_skip * 1_000_000_000 / RATE as u64)),
            el(0x56BB, &uint(80_000_000)),
            audio,
        ]
        .concat(),
    );
    let tracks = el(0x1654AE6B, &entry);
    let mut clusters = Vec::new();
    let mut at = 0; // samples
    for chunk in packets.chunks(250) {
        let start_ms = at * 1000 / RATE;
        let mut body = el(0xE7, &uint(start_ms as u64));
        for p in chunk {
            let mut block = vec![0x81]; // track 1
            block.extend_from_slice(&((at * 1000 / RATE - start_ms) as i16).to_be_bytes());
            at += crate::opus::packet_frames(p);
            block.push(0x80); // keyframe
            block.extend_from_slice(p);
            match frames {
                Some(frames) if std::ptr::eq(p, &packets[packets.len() - 1]) => {
                    let pad = at as u64 - pre_skip - frames as u64;
                    let ns = (pad * 1_000_000_000 + RATE as u64 / 2) / RATE as u64; // rounded, as av_rescale_q
                    let mut ns = uint(ns);
                    if ns[0] & 0x80 != 0 {
                        ns.insert(0, 0); // a signed integer
                    }
                    let group = [el(0xA1, &block), el(0x75A2, &ns)].concat();
                    body.extend(el(0xA0, &group));
                }
                _ => body.extend(el(0xA3, &block)),
            }
        }
        clusters.extend(el(0x1F43B675, &body));
    }
    let segment = el(0x18538067, &[info, tracks, clusters].concat());
    [header, segment].concat()
}

/// A Matroska element: its ID, an 8-byte size, the body.
fn el(id: u32, body: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = id.to_be_bytes().into_iter().skip_while(|&b| b == 0).collect();
    out.push(0x01);
    out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
    out.extend_from_slice(body);
    out
}

fn uint(v: u64) -> Vec<u8> {
    let b = v.to_be_bytes();
    let first = b.iter().position(|&x| x != 0).unwrap_or(7);
    b[first..].to_vec()
}

/// Mono samples at the engine's rate as a 16-bit WAV called `name` in the folder that `OPUS_FIXTURES` names.
pub fn write_wav_fixture(name: &str, y: &[f32]) {
    let dir = std::env::var("OPUS_FIXTURES").expect("OPUS_FIXTURES");
    std::fs::create_dir_all(&dir).unwrap();
    let data: Vec<u8> = y.iter().flat_map(|v| ((v * 32767.0) as i16).to_le_bytes()).collect();
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + data.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend([1, 0, 1, 0]); // PCM, mono
    wav.extend(crate::SR.to_le_bytes());
    wav.extend((2 * crate::SR).to_le_bytes());
    wav.extend([2, 0, 16, 0]);
    wav.extend(b"data");
    wav.extend((data.len() as u32).to_le_bytes());
    wav.extend(data);
    std::fs::write(format!("{dir}/{name}"), wav).unwrap();
}
