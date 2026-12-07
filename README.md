# oxideav-opus

[![CI](https://github.com/OxideAV/oxideav-opus/actions/workflows/ci.yml/badge.svg)](https://github.com/OxideAV/oxideav-opus/actions/workflows/ci.yml) [![crates.io](https://img.shields.io/crates/v/oxideav-opus.svg)](https://crates.io/crates/oxideav-opus) [![docs.rs](https://docs.rs/oxideav-opus/badge.svg)](https://docs.rs/oxideav-opus) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Pure-Rust Opus decoder and encoder (SILK, CELT and Hybrid) for the
[oxideav](https://github.com/OxideAV) framework. Written from the RFCs
only; no other codec source was consulted.

## Usage

```rust
use oxideav_opus::{Application, OpusDecoder, OpusEncoder};

let mut enc = OpusEncoder::new(1, Application::Audio, 64_000)?;
let mut dec = OpusDecoder::new();

let frame = [0i16; 960]; // 20 ms, mono, 48 kHz
let packet = enc.encode_frame(&frame)?;
let audio = dec.decode_packet(&packet)?;
assert_eq!(audio.pcm.len(), 960);
```

Through the framework, `register(ctx)` adds the `opus` codec with
decoder and encoder factories. The `OpusHead` payload magic is
registered too, so containers without a codec tag still find Opus
streams.

The framework integration is the default-on `registry` feature. To use
the codec on its own, with no dependencies at all:

```toml
oxideav-opus = { version = "0.1", default-features = false }
```

## Features

**Decoder**
- Every mode, bandwidth, frame size and frame-count code (RFC 6716 §3–§4),
  including self-delimited framing (Appendix B).
- Output at 48 kHz or any §4.2.9 rate (8 / 12 / 16 / 24 kHz).
- In-band FEC (`decode_packet_fec`), loss concealment (`conceal_loss`),
  DTX, and the §4.5 mode-transition machinery.
- RFC 7845: `OpusHead` and `OpusTags` parse/compose, channel mapping
  families 0 / 1 / 255, speaker positions, stereo downmix,
  `MultistreamDecoder`, pre-skip, output gain and seek pre-roll.
- RFC 8486 Ambisonics: families 2 and 3, including the family-3
  demixing matrix.
- Float output straight from the synthesis (`decode_packet_f32`): no
  16-bit rounding, no clipping.
- Output formats via the registry: S16 (default), S32, F32, F64, packed
  or planar.
- Soft clipping of 16-bit output beyond full scale (on by default;
  `set_soft_clip(false)`, or the registry option `soft-clip=false`, gives
  the reference decoder's hard saturation).
- RFC 8251 updates, including the optional phase-inversion disable.

**Encoder**
- One streaming `OpusEncoder` over SILK-only, Hybrid and CELT-only
  arms. Mode and bandwidth are chosen automatically from bitrate,
  application and a speech/music signal analyser, or forced.
- 6–510 kb/s at any packet duration from 2.5 to 60 ms; VBR, constrained
  VBR and hard CBR (every packet exactly bitrate × duration); in-band FEC with a packet-loss knob; DTX; complexity 0–10.
- RFC 6716 Figure 18 mode transitions with redundant CELT frames.
- Input S16 or float (`encode_frame_f32`). The registry encoder also
  accepts S8/U8/S24/S32/F64 and planar layouts at 8–48 kHz.
- Registry packets are all keyframes, timed in 1/48000 units, with
  `OpusHead` extradata. Durations sum to pre-skip + source length.

**Packet tools**: TOC parse/compose, frame packing and padding
(`compose_packet*`), RFC 7845 §4.1 gap-repair packets.

## Measured

Validation uses only black-box tool runs, never their source: `ffmpeg`
(its `libopus` encoder and decoder, and its own Opus encoder and
decoder) and the RFC 6716 Appendix A reference decoder, built with and
without the RFC 8251 changes. `opusenc` / `opusdec` / `opusinfo` were
not available for this round: `libopus` through `ffmpeg` stands in for
them (float output, like `opusdec --no-dither`), and the Appendix A
decoder checks acceptance and final range.

| check | result |
| --- | --- |
| SILK decode vs the RFC 6716 Appendix A reference decoder | bit-exact |
| CELT / Hybrid decode vs the reference decoder | 88–104 dB / 71–105 dB SNR (float noise floor) |
| §6 conformance corpus: final range on every packet | 1 785 / 1 785 packets |
| §6 conformance corpus: quality `Q ≥ 0`, 5 rates × mono/stereo | 120 / 120 cells |
| Third-party streams (1 514 from `ffmpeg -c:a libopus` / `-c:a opus`) decode without error | 1 514 / 1 514 |
| … final range equal to the reference decoder's on every packet | 1 495 / 1 495 single-stream (607 396 packets) |
| … and match the `libopus` decode (`Q ≥ 0`, SNR ≥ 40 dB) | 1 478 / 1 514 |
| Our streams (1 334 non-empty) accepted by `libopus` and `ffmpeg`, no warning, sample-exact length | 1 334 / 1 334 |
| … accepted by the reference decoder, final range equal on every packet | 1 338 / 1 338 (509 247 packets) |
| … and decoded identically by `libopus` (`Q ≥ 0`, SNR ≥ 40 dB) | 1 250 / 1 338 |

Clips under 10 ms, where `Q` is undefined, count when bit-identical.
Most mismatches are decodes that exceed 16-bit full scale: a pure sine
sweep at 6–32 kb/s (18 third-party streams, 29 of ours) and 13
two-channel MDCT-layer streams of ours at 6–12 kb/s. Decoders clip
these differently (the RFC leaves clipping open). With hard clipping
this crate matches the RFC 8251 reference decoder at 86–104 dB on all
60. Of the rest, 42 of ours use DTX (comfort noise and concealment,
which no specification defines), 4 are empty sources the tools refuse,
and on 3 third-party 6 kb/s streams `libopus` departs from the RFC 8251
reference decoder, which this crate matches bit for bit. Fifteen are
open: hard-CBR `libopus` streams at 16–24 kb/s that switch from Hybrid
to CELT-only, where the 20 ms block at the switch differs from both
reference decoders.

Every packet the encoder emits passes RFC 6716 §3 (R1–R7) across the
mode × bandwidth × duration × rate matrix, and the Appendix A reference
decoder agrees on the final range of all 4 118 range-coded packets of
`tests/encoder_final_range.rs`.

Encoder quality against the source, in hard CBR next to `libopus`
(`ffmpeg -c:a libopus -vbr off`, standing in for `opusenc --hard-cbr`)
at equal rate. Each cell is the mean of ten 10 s synthetic clips (five
signals × mono / stereo), each encoded at four input gains (×0.992 to
×1.004, which moves single cells by 0.1–0.3 dB) and decoded by
`libopus`. Noise-to-mask is a waveform-error proxy (lower is better):

| kb/s | segmental SNR (dB) ours / libopus | log-spectral distortion (dB) ours / libopus | noise-to-mask (dB) ours / libopus |
| --- | --- | --- | --- |
| 8 | 5.7 / 6.3 | 9.5 / 13.7 | 12.9 / 12.1 |
| 16 | 12.1 / 8.1 | 3.3 / 5.0 | 10.5 / 11.5 |
| 32 | 16.5 / 13.4 | 2.2 / 3.9 | 6.4 / 8.8 |
| 64 | 20.5 / 16.4 | 1.5 / 2.8 | 1.3 / 4.5 |
| 128 | 25.7 / 19.1 | 1.1 / 2.2 | -4.5 / 0.0 |

These are objective measures, not listening tests. `libopus` is
perceptually tuned, so a better number here does not mean better sound.
This crate is behind at 8 kb/s on segmental SNR and on noise-to-mask
(12.9 against 12.1 dB), and on noise-to-mask for stereo music at
12–16 kb/s (11.4 / 10.2 dB against 10.9 / 7.6 dB). Per signal it is
also behind on one-channel speech at 8–12 kb/s, which it codes in SILK
(segmental SNR 6.9 / 10.1 dB against 11.7 / 13.9 dB, log-spectral
distortion 9.7 / 7.1 dB against 9.3 / 5.1 dB), and on the one-channel
click signal at 8–12 kb/s (segmental SNR 11.3 / 13.5 dB against
15.9 / 21.5 dB). From 16 kb/s both encoders code one-channel speech in
CELT; there this crate leads on segmental SNR (16.6–20.4 against
11.2–13.5 dB) and stays within 0.3 dB on log-spectral distortion.

The stereo cells above are all CELT-only. For SILK / Hybrid, the same
setup runs with `application=voip` (the signal analyser on, the
default) against `-application voip`. Above 24 kb/s both encoders code
music in CELT, so the table stops there. Segmental SNR, log-spectral
distortion and noise-to-mask (dB) over all ten clips, then segmental
SNR per clip, ours / libopus:

| kb/s | seg-SNR, all ten | LSD, all ten | NMR, all ten | speech 1 ch | speech 2 ch | music 1 ch | music 2 ch |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 8 | 3.8 / 3.6 | 14.6 / 13.6 | 12.3 / 12.0 | 6.4 / 9.5 | 2.8 / 4.5 | 1.7 / 0.0 | 1.7 / 0.1 |
| 12 | 5.4 / 4.6 | 12.8 / 9.0 | 11.7 / 12.5 | 9.3 / 10.9 | 4.0 / 5.3 | 4.2 / 1.8 | 5.6 / 1.6 |
| 16 | 7.4 / 4.4 | 12.3 / 5.5 | 10.4 / 13.0 | 12.1 / 10.8 | 6.4 / 5.4 | 7.4 / 2.1 | 9.5 / 1.9 |
| 20 | 7.6 / 4.9 | 10.0 / 5.1 | 10.2 / 13.0 | 11.8 / 11.2 | 6.3 / 6.3 | 8.2 / 2.5 | 9.3 / 2.3 |
| 24 | 8.2 / 5.0 | 7.9 / 4.9 | 10.1 / 12.8 | 12.8 / 11.4 | 7.1 / 7.4 | 9.9 / 2.7 | 11.8 / 0.3 |

The packet TOCs differ. Both are NB SILK at 8 kb/s. Above that
`libopus` codes WB SILK at 12 kb/s and FB Hybrid at 16–24 kb/s (SWB
Hybrid for most of the low-level clip), with stereo input coded as one
channel up to 16 kb/s. This crate codes every signal on the same
SILK / Hybrid ladder up to 24 kb/s (in `Voip` the analyser's music
verdict only takes effect from 28 kb/s): one channel NB at 8 kb/s, MB
at 12–16 kb/s, WB at 20 kb/s and FB Hybrid at 24 kb/s (SWB once the
analyser finds no content above 12 kHz); two coded channels NB at
12–16 kb/s and MB at 20–24 kb/s, Hybrid from 36 kb/s. It leads on
segmental SNR from 8 kb/s, most on music (stereo 9.3–11.8 against
0.3–2.3 dB at 16–24 kb/s), and on noise-to-mask at 12–24 kb/s
(10.1–11.7 against 12.5–13.0 dB). It is behind on log-spectral
distortion at every rate, which tracks its narrower coded band (the
noise clip in two-channel SILK keeps 22–28 dB against `libopus`'s
3–4 dB at 16–24 kb/s), on mono speech at 8–12 kb/s (6.4 / 9.3 against
9.5 / 10.9 dB) and on stereo speech at 8, 12 and 24 kb/s. On this
matrix a wider SILK band trades more segmental SNR and noise-to-mask
than it gains in log-spectral distortion, so the ladder stays narrow;
stereo speech now gains from 20 to 24 kb/s (6.3 → 7.1 dB) where it
used to lose.

Speed (`cargo bench --bench codec_speed`, single thread, × real time;
x86-64 Linux, median of three runs on a shared machine, which spread by
under 2 %):

| mode | channels | kb/s | encode | decode |
| --- | --- | --- | --- | --- |
| SILK | 1 | 16 | 46 | 1 502 |
| Hybrid | 1 | 32 | 45 | 534 |
| CELT | 1 | 64 | 254 | 598 |
| CELT | 2 | 128 | 165 | 324 |

Not covered: the official `testvector01..12` set (not among the staged
documents), decoding under simulated loss compared against a tool, and
third-party DTX streams (`ffmpeg`'s `libopus` wrapper has no DTX
switch).

## Stability

The documented API grows without breaking changes: errors, status
enums and result structs are `#[non_exhaustive]`. Enums that mirror
fixed bitstream fields (`Mode`, `Bandwidth`, …) are exhaustive.
`#[doc(hidden)]` modules (`celt_*`, `silk_*`, …) exist for tests and
fuzzing and are not part of the API. With the `registry` feature,
`oxideav-core` is a public dependency (re-exported as
`oxideav_opus::oxideav_core`). CI runs
`cargo-semver-checks` on every change.

## Clean-room sources

- RFC 6716 (Opus), including its Appendix A reference listing, used as
  the decode-exactness oracle
- RFC 8251 (Opus updates)
- RFC 7587 (RTP payload) and RFC 7845 (Ogg encapsulation)
- RFC 8486 (Ambisonics in Ogg Opus)
- `opusdec` / `opusenc` as black-box validators (binaries only)

History by round is in [`CHANGELOG.md`](CHANGELOG.md).

## License

MIT. See [`LICENSE`](LICENSE).
