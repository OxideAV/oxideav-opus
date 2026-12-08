# SILK decode test fixtures

These `.opus` files are Ogg-Opus streams used by
`tests/silk_fixture_decode.rs` to exercise the SILK-only decode path
end-to-end. They are copied verbatim from the project's clean-room Opus
fixture corpus at `docs/audio/opus/fixtures/<name>/input.opus` and embedded
here (via `include_bytes!`) so the test runs in the crate's standalone CI,
which checks out only this repository and not the umbrella `docs/`
submodule.

Each was produced by a **black-box encoder** (only its output bytes are
embedded) from a known synthetic source. The generation commands and
per-stream notes live alongside the originals in
`docs/audio/opus/fixtures/<name>/notes.md`.

| File                              | Config | Mode | Bandwidth | Channels | Frame    |
| --------------------------------- | ------ | ---- | --------- | -------- | -------- |
| `silk-nb-mono-16kbps.opus`        | 1      | SILK | NB        | mono     | 20 ms    |
| `silk-wb-stereo-20kbps.opus`      | 9      | SILK | WB        | stereo   | 20 ms    |
| `silk-mb-60ms-mono-20kbps.opus`   | 7      | SILK | MB        | mono     | 60 ms    |
| `fec-on.opus`                     | 9      | SILK | WB        | mono     | 20 ms    |
| `silence-low-bitrate.opus`        | 1      | SILK | NB        | mono     | 20 ms    |
| `mode-switching.opus`             | 15/31  | Hybrid/CELT | FB | mono     | 20 ms    |
| `code-0-single-frame.opus`        | 13/15/27/31 | Hybrid/CELT | SWB/FB | mono | 20 ms |
| `code-1-two-equal-frames.opus`    | 15     | Hybrid | FB      | mono     | 20 ms    |
| `code-2-two-different-frames.opus`| 31     | CELT | FB        | mono     | 20 ms    |
| `code-3-arbitrary-frames-with-padding.opus` | 15 | Hybrid | FB | mono   | 20 ms    |
| `pair-mono-48k-64kbps.opus`       | 31     | CELT | FB        | mono     | 20 ms    |
| `pair-stereo-48k-64kbps.opus`     | 31     | CELT | FB        | stereo   | 20 ms    |

The §3.2 packing fixtures (`code-*`) and the mono/stereo CELT pair
drive `tests/packing_fixture_decode.rs`. `code-1` is a degenerate
repacked stream whose first frame legally overreads its budget into
§4.1.2.1 zero-fill; other decoders disagree with the listing on it,
but its gate is bit-exact against the listing's decode like the rest.

The streams also ship their reference decodes
(`<name>.expected.wav`, 48 kHz s16le): the decode by the RFC 6716 §A
reference listing decoder with the RFC 8251 corrections applied, the
OpusHead pre-skip dropped and the payload truncated to the stream's
PCM length, wrapped in the original WAV header. The SILK-only ones
(`silk-*`, `fec-on`, `silence-low-bitrate`) and `code-*` are verbatim
copies of `docs/audio/opus/fixtures/<name>/expected.wav` (see the
per-fixture `notes.md` there for the extraction + patch + decode
recipe). The CELT-bearing ones (`celt-*`, `hybrid-fb-mono-28kbps`,
`mode-switching`, `pair-*`, `multistream-5.1`) were regenerated with
the build described in [Reference decoder build](#reference-decoder-build)
below and now differ from the `docs/` copies in a few dozen isolated
1-LSB samples (see there for why). They drive the bit-exact waveform
gates in `tests/silk_reference_waveform.rs`,
`tests/celt_fixture_decode.rs`, `tests/packing_fixture_decode.rs`,
`tests/mode_switching_decode.rs` and `tests/registry_resolution.rs`.
`silence-low-bitrate.opus` is a voice-silence-voice signal at 6 kb/s
whose silent region produces near-DTX 6-byte packets (LCG-driven
comfort-noise excitation).

`mode-switching.opus` switches from Hybrid (low-frequency tone) to
CELT-only (full-band content) mid-stream; the black-box encoder emits
§4.5.1 redundancy frames at the transition, so it drives the
`tests/mode_switching_decode.rs` §4.5 transition machinery
(redundant-frame decode + cross-lap + §4.5.2 reset placement). Its
`mode-switching.expected.wav` is the reference decode.

`fec-on.opus` was encoded with in-band FEC enabled (`-fec 1
-packet_loss 10`), so its SILK packets carry §4.2.5 LBRR redundancy of
the prior frame; it drives the `tests/fec_decode.rs` recovery path.

`multistream-5.1.opus` is the RFC 7845 family-1 5.1 multistream
fixture (4 streams: FL/FR + BL/BR coupled, FC + LFE mono, CELT-only
FB 20 ms). Its `multistream-5.1.expected.wav` is the decode by the
**reference listing's multistream decoder** (`opus_multistream.c`
from the §A extraction, RFC 8251 patches applied): pre-skip (312)
dropped, end-trimmed to the 48 000-sample granule length, in the
RFC 7845 §5.1.1.2 **Vorbis channel order** (FL, FC, FR, BL, BR, LFE).
The listing's demo program has no multistream mode, so the decode
comes from a 30-line driver linked against the build's `libopus.a`
(see [Reference decoder build](#reference-decoder-build)). It drives
the bit-exact multistream gates in `tests/multistream_decode.rs`
(16-bit output and float output rounded the listing's way) and
`tests/registry_resolution.rs`.

## §2.1.9 DTX reference capture

`dtx-refenc-voice-silence.bits` is a packet capture produced by the
RFC 6716 §A reference listing's demo program (opaque invocation with
DTX enabled; voip mode, 16 kHz mono, 16 kb/s) over a synthetic
1 s voice | 3 s digital silence | 1 s voice | 3 s low-level noise
input. Framing: per packet, a big-endian u32 payload length, a
big-endian u32 range-coder word, then the payload (the demo program's
own capture format). It carries 401 packets, 273 of them 1-byte
§3.2.1 DTX markers, with the §2.1.9 one-refresh-per-400 ms cadence
inside the runs.

`dtx-refenc.pre.expected48.pcm` and `dtx-refenc.tail.expected48.pcm`
are two windows of the same program's decoder output (48 kHz s16le
mono): packets 0..56 (start through the last packet before the first
suppression) and packets 215..250 (one refresh period into the second
voice segment). They drive `tests/dtx_reference_stream.rs`: bit-exact
agreement before the first suppression and again in the post-resume
window, and a silence-floor check across the DTX run (the whole
stream is additionally pinned bit-exact by digest at 48 / 16 / 8 kHz).

## Reduced-output-rate reference decodes (round 450)

`<name>.expected<rate>.pcm` files (e.g.
`silk-nb-mono-16kbps.expected8000.pcm`,
`celt-fb-stereo-128kbps.expected24000.pcm`,
`mode-switching.expected8000.pcm`) are the raw s16le interleaved
output of the §A reference listing's demo program (RFC 8251 patches
applied) decoding the SAME `.opus` stream at that output sample rate
(`-d <rate> <channels>`, Ogg packets re-framed as the demo capture
format; no pre-skip trim — comparison starts at sample zero). They
drive `tests/downsampled_decode.rs`, every gate bit-exact: SILK
decodes at 8 and 24 kHz, CELT / Hybrid / mode-switching decodes at
12, 16, 24 and 8 kHz. The CELT-bearing ones
(`celt-2.5ms-low-latency.expected12000`,
`celt-fb-stereo-128kbps.expected24000`,
`hybrid-fb-mono-28kbps.expected{16000,24000}`,
`mode-switching.expected24000`) were regenerated with the build in
[Reference decoder build](#reference-decoder-build).
`dtx-refenc.pre.expected16.pcm` is the DTX capture's 16 kHz reference
decode up to the first suppression (`tests/dtx_reference_stream.rs`).

## §4.5 configuration-switch captures (round 450)

`switch-<a>-to-<b>.bits` are synthetic mode-switch streams in the
demo capture format: 15 × 20 ms mono packets from one reference-
encoder run (opaque invocation) followed by 15 from another —
`hybrid` (voip 48 kHz 32 kb/s FB → config 15), `silkwb` (voip 16 kHz
16 kb/s → config 9), `silknb` (voip 8 kHz 10 kb/s → config 1), `celt`
(restricted-lowdelay 48 kHz 64 kb/s → config 31) — over the same
tone-mix source. Because the halves come from separate encodes no
packet carries §4.5.1 redundancy, which exercises exactly the seams
the §4.5 text handles without it: the Hybrid → SILK overlap flush
(Figure 18 `c` / `+`), SILK bandwidth changes, and the recommended
PLC fill on the non-normative CELT ↔ SILK/Hybrid switches (Figure 19
`P`). `switch-*.expected48.pcm` are the reference listing decoder's
48 kHz mono decodes (`opus_demo -d 48000 1 switch-<a>-to-<b>.bits
<out>`; the four with a CELT half regenerated with the build in
[Reference decoder build](#reference-decoder-build)); they drive the
bit-exact whole-stream gates in `tests/mode_switch_seams.rs`.

`cbr-hybrid-to-celt-mono.bits` (26 packets, 16 kb/s, switch at packet
23), `cbr-hybrid-to-celt-stereo.bits` (24 packets, 20 kb/s, switch at
20) and `cbr-silkwb-to-celt-stereo.bits` (24 packets, 24 kb/s, switch
at 20) are the heads of hard-CBR reference-encoder streams (opaque
invocation, 20 ms) that drop from Hybrid / WB SILK to CELT-only
without §4.5.1 redundancy, in the demo capture format with final
ranges. `cbr-*.expected48.pcm` are the reference listing decoder's
48 kHz decodes from packet 19 (mono) / 17 (stereo) on; they gate the
§4.5 transition fill in `tests/mode_switch_seams.rs`.

`celt-to-silk-mono.bits` (16 kb/s) and `celt-to-silk-stereo.bits`
(20 kb/s) are the first 140 packets of hard-CBR reference-encoder
streams (opaque invocation, 20 ms, swept-tone sources) that drop from
NB CELT-only to NB SILK-only at packet 137 without §4.5.1 redundancy,
in the demo capture format with final ranges.
`celt-to-silk-*.expected48.pcm` are the reference listing decoder's
48 kHz decodes of packets 135–139 (mono) / 135–138 (stereo); they
gate the CELT-concealment transition fill in
`tests/celt_loss_concealment.rs`.

## CELT loss concealment captures

`loss-celt-burst.bits` is the first 23 packets of a reference-encoder
CELT-only stream (FB, 20 ms, mono speech, 64 kb/s VBR) with packet 12
and packets 15–20 replaced by zero-length (lost) entries.
`loss-celt-burst.expected48.pcm` is the reference listing decoder's
48 kHz decode of packets 11–22 (its own concealment across the holes).
`cv12-loss.expected48.pcm` is the same decoder's output for packets
29–42 of `conformance/cv12-lowdelay-cvbr.bit` (5 ms stereo) with
packet 30 and packets 34–39 dropped. Both drive
`tests/celt_loss_concealment.rs`.

## Mono / stereo packet seams

`channel-seams-{celt,hybrid,silk}.bits` are this crate's encoder
output (demo capture format, final ranges recorded) for 0.2 s of a
stereo source: 20 packets of 10 ms with
`OpusEncoder::set_force_channels` alternating stereo / mono every five
packets (`Some(2)` for packets 0–4, `Some(1)` for 5–9, …; the switch
lands one packet later, so packets 6 and 16 are the first mono ones
and packet 11 the first stereo one again). CELT-only FB at 32 kb/s,
Hybrid at 24 kb/s, SILK-only at 16 kb/s (NB stereo / WB mono).
`channel-seams.expected48.pcm` is the reference listing decoder (RFC
8251 patches applied) opened for **stereo** output: per capture, in
that order, its 48 kHz decode of packets 6–7 then 16–17.
`channel-seams-mono.expected48.pcm` is the same decoder opened for
**mono** output: per capture, packets 11–12.
`cv01-loss.expected48.pcm` is the stereo reference decode of
`conformance/cv01-celt-modes.bit` cut to its first 180 packets, with
packets 160–165 and 170 (2.5 ms mono FB CELT) lost, over packets
155–179. All three drive `tests/channel_layout_seams.rs`.

## §4.4 loss-pattern captures (round 450)

`loss-silkwb.bits` / `loss-celt.bits` / `loss-hybrid.bits` are
reference-encoder streams (WB SILK 20 kb/s, FB CELT 64 kb/s, FB
Hybrid 32 kb/s; 20 ms mono, 51 packets over a tone-mix source) with
packets 20–21 (SILK) or packet 20 (CELT/Hybrid) replaced by
zero-length entries — the demo capture format's lost-packet
convention. `loss-*.expected<rate>.pcm` are the reference listing
decoder's decodes of those captures (its own PLC across the holes).
They drive `tests/plc_reconvergence.rs`: whole-stream bit-exact
agreement (pre-loss, the concealed frames, and the re-convergence
after), at 48 kHz and 16 kHz. `loss-celt.expected16000.pcm` was
regenerated (`opus_demo -d 16000 1 loss-celt.bits <out>`) with the
build in [Reference decoder build](#reference-decoder-build).

## §6 conformance corpus (round 490)

`conformance/cvNN-*.bit` are captures written by the RFC 6716 §A
reference listing's demo program (RFC 8251 patches applied) in its own
format — per packet a big-endian u32 payload length, a big-endian u32
final range coder state, then the payload — from short synthetic
48 kHz stereo sources (a speech-like pulse-train / formant signal with
pauses, a music-like chord + percussion signal, and their mix).
`conformance/cvNN-*.dec` are that program's 48 kHz stereo decodes of
the same captures (raw s16le interleaved, `opus_demo -d 48000 2
cvNN-*.bit cvNN-*.dec`); they are excluded from the published package
and the quality gate skips a vector whose `.dec` is absent.

These `.dec` files are this crate's own corpus, built the way §6
builds its vectors but not the RFC's published test vectors, so they
are not authoritative: like any decode of a float build, they are one
build's output (§6.1 accepts any decoder within the quality measure).
The five with CELT content (`cv01`, `cv02`, `cv07`, `cv09`, `cv12`)
were regenerated with the build in
[Reference decoder build](#reference-decoder-build); the other seven
were already identical to its output. The §6.1 quality gate is
unaffected (it passes against either lineage), and the waveform gate
now requires every vector bit-exact.

| capture | encoder invocation (application, rate, channels, bit/s, options) |
| --- | --- |
| `cv01-celt-modes` | `audio 48000 2 64000 -celt_test` (32 CELT configurations) |
| `cv02-celt-hq` | `audio 48000 2 256000 -celt_hq_test` |
| `cv03-silk-nb-modes` | `voip 48000 2 20000 -silk8k_test` |
| `cv04-silk-mb-modes` | `voip 48000 2 24000 -silk12k_test` |
| `cv05-silk-wb-modes` | `voip 48000 2 32000 -silk16k_test` |
| `cv06-hybrid-swb-modes` | `voip 48000 2 40000 -hybrid24k_test` |
| `cv07-hybrid-fb-modes` | `voip 48000 2 56000 -hybrid48k_test` |
| `cv08-voip-sweep` | `voip 48000 2 8000 -sweep 900 -sweep_max 96000 -random_framesize -random_fec` |
| `cv09-audio-sweep` | `audio 48000 2 10000 -sweep 1500 -sweep_max 160000 -random_framesize` |
| `cv10-voip-mono-fec-dtx` | `voip 48000 2 18000 -forcemono -inbandfec -dtx -bandwidth WB` |
| `cv11-audio-cbr-lowrate` | `audio 48000 2 12000 -cbr -random_framesize` |
| `cv12-lowdelay-cvbr` | `restricted-lowdelay 48000 2 96000 -cvbr -framesize 5` |

They drive `tests/conformance_vectors.rs`.

## RFC 8251 §3 stereo mode-switch capture

`rfc8251-stereo-switch.bits` (demo capture format, recorded final
ranges) is this crate's encoder on a two-tone stereo source at
16 kb/s, 20 ms packets, modes forced through stereo SILK NB → CELT FB
→ SILK NB → Hybrid SWB → CELT FB → Hybrid SWB, three packets each,
with §4.5.1 transition redundancy on. Every CELT → SILK / Hybrid
switch resets the SILK state, which RFC 8251 §3 extends to the stereo
unmixing state. `rfc8251-stereo-switch.expected48.pcm` is the §A
reference listing decoder's 48 kHz stereo decode with the RFC 8251
patches applied; without the §3 patch that decoder's output differs
from it by 30 dB. Drives `tests/conformance_vectors.rs`.

## SILK loss at bandwidth seams

Captures (demo capture format, recorded final ranges, lost packets as
zero-length entries) cut from longer streams, 16-18 packets each:

| capture | source | lost |
| --- | --- | --- |
| `silk-loss-seam-interp.bits` | §A reference encoder, `voip 48000 1 14000 -framesize 20`, NB / MB / WB segments concatenated | first MB packet |
| `silk-loss-voiced-unvoiced.bits` | same encoder, `voip 48000 1 16000`, NB / WB segments | one voiced NB packet |
| `silk-loss-gain-clamp.bits` | as `silk-loss-seam-interp` | three MB packets |
| `silk-loss-to-celt.bits` | a black-box encoder (libopus via ffmpeg, `-application voip`), segments at 8 / 12 / 20 kHz cutoff | first CELT packet after SILK WB |
| `silk-fec-seam.bits` | §A reference encoder with `-inbandfec`, NB / WB segments | last NB packet |

The loss cases on `switch-silkwb-to-silknb.bits` /
`switch-silknb-to-silkwb.bits` drop packets in the test itself.
`silk-*.expected16.pcm` / `silk-loss-to-celt.expected48.pcm` are
windows (8-10 packets around the gap) of the §A reference listing
decoder's mono decode, RFC 8251 patches applied; `silk-fec-seam` is
decoded with that program's `-inbandfec` option (one packet of delay,
recovery from the next packet). Drives `tests/silk_loss_seams.rs`.

## FEC decodes across mode / channel changes

Captures (demo capture format, lost packets as zero-length entries),
10-16 packets each, cut from longer streams whose segments were coded
separately and concatenated, so the mode / bandwidth changes carry no
redundancy:

| capture | source | lost | carrier (next packet) |
| --- | --- | --- | --- |
| `fec-celt-to-silk-stereo.bits` | §A reference encoder with `-inbandfec`, stereo, `audio` CELT SWB / `voip` SILK WB segments | last CELT packet | SILK WB stereo, no LBRR, first SILK frame of the stream |
| `fec-hybrid-to-celt.bits` | as `silk-loss-to-celt` | last Hybrid packet | CELT-only |
| `fec-celt-to-hybrid.bits` | same | last CELT packet | Hybrid FB, no LBRR |
| `fec-silk-to-hybrid-stereo.bits` | §A reference encoder, `voip 48000 2 40000`, SWB / WB / NB / FB segments | last SILK NB packet | Hybrid FB stereo, no LBRR |
| `fec-hybrid-bandwidth.bits` | this crate's encoder, Hybrid FB / SWB | last FB packet | Hybrid SWB, no LBRR |
| `fec-lbrr-hybrid.bits` | this crate's encoder with FEC, Hybrid SWB / FB | first SWB packet | Hybrid SWB with LBRR |
| `fec-lbrr-celt-to-silk.bits` | this crate's encoder with FEC, 10 ms frames, CELT WB / SILK MB segments | first SILK packet | SILK MB with LBRR |
| `fec-lbrr-stereo-side.bits` | this crate's encoder with FEC, stereo, Hybrid FB / SILK WB segments | first SILK packet | SILK WB stereo, mid-only LBRR |

`fec-*.expectedNN.pcm` are windows (4-6 packets around the gap) of the
§A reference listing decoder's decode with `-inbandfec` (RFC 8251
patches applied) at NN kHz, mono or stereo as the capture name says.
Drives `tests/fec_mode_seams.rs`.

## FEC carriers with partial redundancy

Captures (demo capture format, lost packets as zero-length entries)
cut from streams of this crate's encoder with FEC on (10 % expected
loss); `*.expectedNN.pcm` are the whole §A reference listing decode
with `-inbandfec` (RFC 8251 patches applied) at NN kHz:

| capture | source | lost (capture index) | carriers |
| --- | --- | --- | --- |
| `fec-lbrr-partial-mono.bits` | SILK MB 60 ms mono, 20 kb/s, packets 0-19 | 3, 14, 17 | LBRR in intervals 2 / 1 / 2+3 |
| `fec-lbrr-partial-stereo.bits` | SILK WB 60 ms stereo, 40 kb/s, packets 27-33 | 1, 3 | mid LBRR in interval 3 (side LBRR too on the second) |
| `fec-silk40-stereo-no-lbrr.bits` | SILK MB 40 ms stereo, 28 kb/s, packets 8-14 | 2 | no LBRR |
| `fec-hybrid-two-frame-carrier.bits` | Hybrid SWB, 2 x 20 ms per packet, 32 kb/s, packets 3-10 and 24-30 | 1, 5, 10 | LBRR in the second / second / first frame |

Drives `tests/fec_partial_lbrr.rs`.

## CELT concealment precision

`celt-plc-lpc-order.bits` (one loss at capture index 8, inside a
CELT WB run between FB ones) and `celt-plc-burst.bits` (indices 9-12,
the end of a CELT SWB run before FB) are cut from a capture of this
crate's encoder on music (automatic mode and bandwidth, FEC on);
`hybrid-to-celt-fill.bits` (no loss, Hybrid SWB -> CELT WB at index 5)
from the §A reference encoder's `r-mix-fec-hc` segments (`voip` SWB /
`audio` WB coded separately, so the switch carries no redundancy).
`*.expectedNN.pcm` are the whole §A reference listing decode (no FEC)
at NN kHz, mono. Drives `tests/celt_plc_precision.rs`.

## Reference decoder build

The bit-exact gates hold against one specific build of the RFC 6716
Appendix A listing, here called **opus-8251**:

```sh
# 1. Extract the listing from the RFC text (§A.1); the tarball's
#    SHA-1 is 86a927223e73d2476646a1b933fcd3fffb6ecc8c, as the RFC pins.
grep '^\ \ \ ###' rfc6716-opus.txt | sed -e 's/...###//' \
  | base64 -d > opus.tar.gz
tar xzf opus.tar.gz && cd opus-rfc6716
# 2. Apply the RFC 8251 §3-§9 correction patches (verbatim diffs from
#    rfc8251-opus-update.txt).
# 3. Build with the listing's own Makefile, unmodified (float build,
#    -O2 -g -DUSE_ALLOCA -Drestrict=, no -march, so no FMA):
make opus_demo
```

Built with GCC 15.3.0 (Gentoo 15.3.0 p8) for x86-64, glibc 2.43;
`opus_demo` SHA-256
`ced63936bfedc241b42c47862ceccb4a599a2d23151cc912785aa4bdbcbaafd3`.
On x86-64 the result does not depend on the compiler or the
optimisation level: gcc 14, gcc 15 at -O0 / -O2 / -O3 and clang 22
produce identical decodes of every fixture here.

Regeneration commands (2026-12; Ogg streams re-framed into the demo
capture format as `[u32be length][u32be 0][payload]` per audio packet,
OpusHead / OpusTags skipped):

```sh
# <name>.expected.wav: decode, drop pre-skip x channels samples, keep
# the original data-chunk length, keep the original WAV header.
opus_demo -d 48000 <channels> <name>.bit <name>.raw
# <name>.expected<rate>.pcm: whole decode at the reduced rate.
opus_demo -d <rate> <channels> <name>.bit <name>.expected<rate>.pcm
# switch-*.expected48.pcm, loss-celt.expected16000.pcm:
opus_demo -d 48000 1 switch-<a>-to-<b>.bits switch-<a>-to-<b>.expected48.pcm
opus_demo -d 16000 1 loss-celt.bits loss-celt.expected16000.pcm
# conformance/cvNN-*.dec:
opus_demo -d 48000 2 cvNN-*.bit cvNN-*.dec
# multistream-5.1.expected.wav: driver below, then pre-skip (312 x 6)
# dropped and 48 000 x 6 samples kept.
msdec 48000 6 4 2 0,4,1,2,3,5 multistream-5.1.bit multistream-5.1.raw
```

`msdec` is a minimal driver compiled against the build's headers and
`libopus.a` (`cc -O2 -Iinclude msdec.c libopus.a -lm`): it opens
`opus_multistream_decoder_create(rate, channels, streams, coupled,
mapping)` and, per capture entry, writes the samples of
`opus_multistream_decode(st, data, len, pcm, 5760, 0)` (a NULL
`data` for a zero-length entry).

Every regenerated file has the same length as the one it replaced, so
the fixture set did not grow.

**Why the older decodes differed.** The previous CELT-bearing
reference decodes (and the `docs/` copies of the `.expected.wav`
files) came from a build whose single-precision arithmetic fused
multiply-adds: they differ from opus-8251 by ±1 LSB in a few dozen
isolated samples per stream (105-120 dB), only where CELT synthesis
runs, while every SILK-only decode is identical. A clang build with
FMA enabled (`CC=clang CFLAGS=-march=haswell`, i.e. clang's default
`-ffp-contract=on` on FMA hardware) reproduces them all but for 0-8
samples per stream (four of the five reduced-rate CELT-bearing
decodes exactly), at any optimisation level; gcc with FMA (`-march=haswell`,
which contracts more aggressively) lands further away. The old
lineage is therefore an FMA-contracting clang build, consistent with
the `cc` of an arm64 host; the last few samples presumably come from
that host's libm or compiler version and were not reproduced here.
FMA contraction is a legitimate float build of the listing, but it is
not the plain IEEE single-precision evaluation the decoder follows,
so those decodes could only be held to an SNR floor.
