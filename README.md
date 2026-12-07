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

Validation uses only black-box tool runs (`opusdec`, `opusenc`,
`ffmpeg`), never their source.

| check | result |
| --- | --- |
| SILK decode vs the RFC 6716 Appendix A reference decoder | bit-exact |
| CELT / Hybrid decode vs the reference decoder | 88–108 dB / ~71 dB SNR (float noise floor) |
| §6 conformance corpus: final range on every packet | 1 785 / 1 785 packets |
| §6 conformance corpus: quality `Q ≥ 0`, 5 rates × mono/stereo | 120 / 120 cells |
| Third-party streams (1 538 from `opusenc` / `ffmpeg`) decode without error | 1 538 / 1 538 |
| … and match the reference decode (`Q ≥ 0`, SNR ≥ 40 dB) | 1 439 / 1 538 |
| Our streams (1 832 non-empty) accepted by `opusdec`, `libopus`, `opusinfo`, sample-exact length | 1 832 / 1 832 |
| … and decoded identically by the reference (`Q ≥ 0`, SNR ≥ 40 dB) | 1 707 / 1 840 |

Most mismatches come from concealed audio, which no specification
defines (empty frames, DTX comfort noise). Fifteen are a pure sine
sweep at 6–16 kb/s whose decode exceeds 16-bit full scale: decoders
clip it differently (the RFC leaves clipping open). With hard clipping
this crate matches the RFC 8251 reference decoder at about 100 dB on
those streams.

Every packet the encoder emits passes RFC 6716 §3 (R1–R7) across the
mode × bandwidth × duration × rate matrix, and the Appendix A reference
decoder agrees on the final range of 4 800 sampled packets.

Encoder quality against the source, in hard CBR next to `opusenc` at
equal rate (mean of ten 10 s synthetic clips, decoded by `opusdec`):

| kb/s | segmental SNR (dB) ours / opusenc | log-spectral distortion (dB) ours / opusenc |
| --- | --- | --- |
| 8 | 4.4 / 6.1 | 9.7 / 13.6 |
| 16 | 9.7 / 8.0 | 4.1 / 5.0 |
| 32 | 15.5 / 12.8 | 2.7 / 3.9 |
| 64 | 19.0 / 15.3 | 2.2 / 3.1 |
| 128 | 23.2 / 17.7 | 1.9 / 2.7 |

These are objective measures, not listening tests. `opusenc` is
perceptually tuned, so a better number here does not mean better sound.
This crate is behind at 8 kb/s, and on noise-to-mask for stereo music at
12–16 kb/s.

Speed (`cargo bench --bench codec_speed`, single thread, × real time):

| mode | channels | kb/s | encode | decode |
| --- | --- | --- | --- | --- |
| SILK | 1 | 16 | 49 | 1 625 |
| Hybrid | 1 | 32 | 54 | 684 |
| CELT | 1 | 64 | 267 | 700 |
| CELT | 2 | 128 | 154 | 352 |

Not covered: the official `testvector01..12` set (not among the staged
documents), and decoding under simulated loss compared against a tool.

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
