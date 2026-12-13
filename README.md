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
  The registry decoder uses 48 kHz packet durations to trim final
  padding before applying pre-skip (RFC 7845 §4.4).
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
| Decode vs the RFC 6716 Appendix A reference decoder (RFC 8251 applied, float build), SILK / CELT / Hybrid, hard clipping | bit-exact |
| … on the third-party corpus below | 1 495 / 1 495 single-stream streams |
| … under packet loss, plain and in-band FEC (loss sweeps over 3 corpora, 48 / 24 / 16 / 8 kHz, mono / stereo output) | 29 056 / 29 056 variants each |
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
this crate matches the RFC 8251 reference decoder bit for bit on all
60. Of the rest, 42 of ours use DTX (comfort noise and concealment,
which no specification defines), 4 are empty sources the tools refuse,
and on 3 third-party 6 kb/s streams `libopus` departs from the RFC 8251
reference decoder, which this crate matches bit for bit. The
`libopus` comparison counts above predate the decoder's move to the
listing's single-precision arithmetic and transition handling; against
the Appendix A decoder every one of these streams is now bit-exact.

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
| 8 | 6.2 / 6.3 | 9.7 / 13.7 | 12.6 / 12.1 |
| 16 | 12.0 / 8.1 | 3.2 / 5.0 | 10.5 / 11.5 |
| 32 | 16.4 / 13.4 | 2.1 / 3.9 | 6.4 / 8.8 |
| 64 | 20.4 / 16.4 | 1.3 / 2.8 | 1.3 / 4.5 |
| 128 | 25.3 / 19.1 | 1.0 / 2.2 | -5.1 / 0.0 |

These are objective measures, not listening tests. `libopus` is
perceptually tuned, so a better number here does not mean better sound.
This crate is behind at 8 kb/s on segmental SNR and on noise-to-mask
(12.6 against 12.1 dB), and on noise-to-mask for stereo music at
12–16 kb/s (11.4 / 10.2 dB against 10.9 / 7.6 dB). Per signal it is
also behind on segmental SNR for one-channel speech at 8–12 kb/s,
which it codes in SILK (8.6 / 11.1 dB against 11.7 / 13.9 dB; its
noise-to-mask there is lower, 9.5 / 7.1 dB against 10.8 / 9.6 dB, and
its log-spectral distortion 9.0 / 5.2 dB against 9.3 / 5.1 dB), and
on the one-channel click signal at 8 kb/s (segmental SNR 14.2 against
15.9 dB). From
16 kb/s both encoders code one-channel speech in CELT; there this crate
leads on segmental SNR (16.3–20.2 against 11.2–13.5 dB at 16–24 kb/s)
and on log-spectral distortion.

The stereo cells above are all CELT-only. For SILK / Hybrid, the same
setup runs with `application=voip` (the signal analyser on, the
default) against `-application voip`. Segmental SNR, log-spectral
distortion and noise-to-mask (dB) over all ten clips, then segmental
SNR per clip, ours / libopus:

| kb/s | seg-SNR, all ten | LSD, all ten | NMR, all ten | speech 1 ch | speech 2 ch | music 1 ch | music 2 ch |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 8 | 5.9 / 3.6 | 11.2 / 13.6 | 12.1 / 12.0 | 8.5 / 9.5 | 3.8 / 4.5 | 7.9 / 0.0 | 7.3 / 0.1 |
| 12 | 8.5 / 4.6 | 7.8 / 9.0 | 10.8 / 12.5 | 10.4 / 10.9 | 6.0 / 5.3 | 11.1 / 1.8 | 8.7 / 1.6 |
| 16 | 10.6 / 4.4 | 6.9 / 5.5 | 9.6 / 13.0 | 12.8 / 10.8 | 7.9 / 5.4 | 13.7 / 2.1 | 12.3 / 1.9 |
| 20 | 11.5 / 4.9 | 5.9 / 5.1 | 8.8 / 13.0 | 14.1 / 11.2 | 7.8 / 6.3 | 15.4 / 2.5 | 14.0 / 2.3 |
| 24 | 12.3 / 5.0 | 4.6 / 4.9 | 8.2 / 12.8 | 14.4 / 11.4 | 8.7 / 7.4 | 16.7 / 2.7 | 15.2 / 0.3 |

The packet TOCs differ. `libopus` codes NB SILK at 8 kb/s, WB SILK at
12 kb/s and FB Hybrid at 16–24 kb/s (SWB Hybrid for most of the
low-level clip), with stereo input coded as one channel up to 16 kb/s.
In `Voip` this crate codes what its analyser finds to be music in CELT
at every rate (WB at 8 kb/s, SWB at 12 kb/s, FB from 16 kb/s); here
that is the music, noise and click clips, each from about 1.5 s in,
once the analyser has its verdict (the first 1.5 s go on the SILK
ladder). Speech stays on the SILK / Hybrid ladder: one channel NB at
8 kb/s, WB at 12–20 kb/s and FB Hybrid at 24 kb/s (SWB once the
analyser finds no content above 12 kHz); two coded channels NB at
12–16 kb/s and MB at 20–24 kb/s. This crate leads on segmental SNR
from 8 kb/s and on noise-to-mask from 12 kb/s (8.2–10.8 against
12.5–13.0 dB), and on log-spectral distortion at 8–12 and 24 kb/s. It
is behind on log-spectral distortion at 16–20 kb/s, on noise-to-mask
at 8 kb/s (12.1 against 12.0 dB), on segmental SNR for one-channel
speech at 8–12 kb/s (8.5 / 10.4 against 9.5 / 10.9 dB; log-spectral
distortion 9.5 / 5.4 against 9.2 / 4.8 dB, noise-to-mask 9.0 / 6.4
against 11.7 / 11.6 dB) and on two-channel speech at 8 kb/s (3.8
against 4.5 dB); from 12 kb/s it leads on two-channel speech.
One-channel speech decodes 1.5 dB quiet at 8 kb/s (`libopus` 0.2 dB):
the rate-penalised pulse decisions shrink every coded pulse and zero
the small ones, and coding more of them costs more than the level buys on
these measures. On the balanced score (segmental SNR minus
log-spectral distortion minus noise-to-mask) WB SILK scores 1.4–1.9 dB
above MB over the one-channel clips at 12–16 kb/s, and 2.8–3.8 dB on
one-channel speech, so one channel goes WB from 12 kb/s; two coded
channels of speech would gain 0.8–2.6 dB of it in WB at 16–24 kb/s
but the low-level clip's noise-to-mask rises 0.2–0.6 dB, so that
ladder stays. Forced CELT would score far higher than
Hybrid on these objective measures for speech at 24–32 kb/s; `Voip`
keeps speech on SILK / Hybrid anyway, as `libopus` does, since the
measures here are not listening tests.

Speed (`cargo bench --bench codec_speed`, single thread, × real time;
x86-64 Linux, medians of five runs interleaved with the previous build
on a shared machine whose speed switched between levels up to 30–40 %
apart; the one-channel SILK decode sat at 1 240 or 1 760 run to run):

| mode | channels | kb/s | encode | decode |
| --- | --- | --- | --- | --- |
| SILK | 1 | 16 | 31 | 1 250 |
| Hybrid | 1 | 32 | 34 | 753 |
| CELT | 1 | 64 | 288 | 895 |
| CELT | 2 | 128 | 188 | 490 |

SILK encoding runs a 2-state §5.2.3.8 delayed-decision quantizer at
the default complexity (about 40 % more instructions than one state;
complexity 0–3 restores the single state) and codes one channel at
16 kb/s in WB (about 65 % more instructions than MB). CELT decoding
follows the reference listing's single-precision arithmetic, which is
also about 1.4× faster than the earlier double-precision path.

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
