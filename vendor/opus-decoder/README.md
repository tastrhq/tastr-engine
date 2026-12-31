# opus-decoder 0.1.1, patched

A copy of [opus-decoder](https://crates.io/crates/opus-decoder) 0.1.1 (Tadeusz Wójcik,
[Rusopus](https://github.com/TadeuszWolfGang/Rusopus), MIT OR Apache-2.0, see `LICENSE-MIT` and `LICENSE-APACHE`),
which the engine uses to decode Opus. `Cargo.toml` at the top of this repository puts it in place of the crates.io
copy with `[patch.crates-io]`; a program that takes the engine from crates.io gets the unpatched crate, which
gives the same output to within one 16-bit step, about 70 times more slowly.

Two changes. In `src/celt/kiss_fft.rs`: `flat_fft_forward`, the transform inside the inverse MDCT, was a plain DFT, whose
work grows with the square of the size, and it computed a sine and a cosine for every term: a 3-minute stereo song took
54 s. It is now a real FFT: [rustfft](https://crates.io/crates/rustfft), which the engine already uses, in f64 as
the DFT was, with one plan per size and thread. The song decodes in about 0.7 s. At most one sample in 20 differs from
the plain DFT's, by one 16-bit step, and the output is closer to libopus, since the FFT rounds less. The plan comes from
rustfft's scalar planner, which never picks code by CPU, so native and WebAssembly builds still give the same bits.

Also in `src/packet.rs`: a packet over 1500 bytes (a network MTU) was refused, though Opus only limits each frame
to 1275 bytes, so a packet of several frames at a high bitrate (60 ms at 256 kbit/s is about 1920 bytes) failed to
decode. It now checks each frame against 1275 bytes, as RFC 6716 says, and allows packets of up to 48 such frames.

Not fixed here: the multistream (surround) decoder splits packets without parsing Opus's self-delimiting framing
(RFC 6716 appendix B), so the engine refuses Opus with more than one stream instead of using it.

Drop this copy once a release of the crate has these fixes.
