# oxideav-opus

[![CI](https://github.com/OxideAV/oxideav-opus/actions/workflows/ci.yml/badge.svg)](https://github.com/OxideAV/oxideav-opus/actions/workflows/ci.yml) [![crates.io](https://img.shields.io/crates/v/oxideav-opus.svg)](https://crates.io/crates/oxideav-opus) [![docs.rs](https://docs.rs/oxideav-opus/badge.svg)](https://docs.rs/oxideav-opus) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Pure-Rust Opus audio codec (SILK + CELT) for the
[oxideav](https://github.com/OxideAV) framework.

## Status

**Working decoder and encoder.** SILK, CELT and Hybrid packets decode
to PCM and the encoder writes all three modes; the crate is written
from the published RFCs using only material under `docs/` and
black-box validator binaries. The first table below is the crate
measured against streams it did not make and decoders it does not
contain; the conformance and quality tables further down are on
material built with the RFC's own listing (the official RFC 6716 test
vectors are not staged).

### Measured against black boxes

Method (`examples/oggopus_tool.rs` plus scratch drivers; nothing here
runs in CI — what it found is pinned by tool-free tests): six-second
synthetic clips (speech-like, music-like, pink-like noise, a pure sine
sweep 200 Hz → 8 kHz at −12 dBFS, speech / music alternation, and a
low-level clip — digital silence, then speech 46 dB down over a
−78 dBFS floor) plus clips of 0 to 23 456 samples, 1 to 8 channels.
Decodes are compared at 48 kHz with the RFC 6716 §6.1 quality figure
(`Q ≥ 0` passes) plus a 40 dB waveform-SNR floor, and by the final
range value of every packet where a tool reports it. Reference
decodes: `opusdec --no-dither`, and `ffmpeg -c:a libopus` for mapping
family 255. The drivers are not kept, so the matrices were rebuilt
this round — larger and harsher than the previous ones (1 170 and
1 470 streams), whose counts are quoted for reference only.

**Their streams, our decoder** — 1 538 streams (624 026 packets:
570 914 code 0, 9 126 code 1, 1 261 code 2, 20 643 code 3, 3 082 with
padding; 85 468 SILK, 66 650 Hybrid, 449 826 CELT; 3 688 empty frames)
written by `opusenc` (868), `ffmpeg -c:a libopus` (574) and `ffmpeg
-c:a opus` (96): 6–510 kb/s, 2.5–120 ms packets, VBR / constrained VBR
/ hard CBR, speech / music tuning, complexity 0–10, voip / audio /
low-delay, cut-off 4–20 kHz, in-band FEC, DTX, input rates 8–48 kHz,
mapping families 1 and 255 up to 8 channels.

| | previous matrix (1 170) | this matrix (1 538) |
| --- | --- | --- |
| every packet decodes without error | 1 170 / 1 170 | 1 538 / 1 538 |
| final range equal on every packet | 1 170 / 1 170 | 868 / 868 streams of the encoder that writes a range file (359 296 packets; multistream values combined by exclusive-or) |
| decode matches the reference (Q ≥ 0, SNR ≥ 40 dB) | 1 151 | **1 439** |
| reduced-rate decodes (8 / 12 / 16 / 24 kHz), Q ≥ 0 | 1 271 / 1 275 | 1 362 / 1 420 |

The decoder did not change this round beyond bit-identical speed work:
the pre-round build, run on 396 of these streams (every mismatching
one among them), gives the same outcome and the same SNR to 0.01 dB on
each. The 99 mismatches at 48 kHz:

* 78 are concealed audio, which no specification pins — 56 streams of
  `ffmpeg -c:a opus`, which writes empty frames (one at the end of
  every stream, dozens across pauses; the new full-level noise and
  sweep clips make the single concealed frame cost more than 40 dB),
  and 22 `libopus` DTX streams, 20 of them the low-level clip, where
  the comfort noise *is* most of the signal (their Q stays positive;
  only the SNR floor fails);
* 6 are 80 / 100 ms `libopus` packets that change mode inside the
  packet without redundancy;
* **15 are a real disagreement with the reference decoder**: 13
  `opusenc` encodes of the pure sweep at 12–16 kb/s on the MDCT layer
  and 2 at 6 kb/s on the LP layer. On the sweep the difference sits in
  one 0.2 s stretch (27 dB SNR there, 100+ dB everywhere else), and
  `ffmpeg -c:a opus` — an independent decoder — agrees with this crate
  there to within one LSB (105 dB) and disagrees with the reference the
  same way. Not resolved: nothing staged under `docs/` describes a
  decoder behaviour beyond RFC 6716 + RFC 8251 that would explain it.

The reduced-rate misses are those same streams plus 10 sweep decodes
whose 8–24 kHz output folds the sweep's upper end differently from the
measure's own down-sampling.

**Our streams, their decoders** — 1 840 streams from the registry
encoder (every mode × bandwidth × packet duration at three rates,
automatic mode at 6–510 kb/s under VBR / hard CBR / constrained VBR,
applications × complexity 0–10, DTX, FEC, input rates 8–24 kHz, float
input, 0-sample to 6 s inputs, signal-adaptive / redundancy / tapset
switches) through `opusdec`, `ffmpeg -c:a libopus`, `ffmpeg -c:a opus`
and `opusinfo`:

* every one of the 1 832 non-empty streams is accepted without error
  or warning by `opusdec`, `libopus` and `opusinfo`, and decodes to the
  source length to the sample with both reference decoders (the third
  decoder warns about its own last timestamp on 106 narrowband
  streams, as it does on `opusenc` files);
* the reference decodes equal ours (Q ≥ 0, SNR ≥ 40 dB; byte-identical
  on the LP layer) on **1 707 / 1 840** (previous matrix: 1 442 /
  1 470). The 133 others: 75 DTX streams and 4 with redundancy
  switched off (concealment and unprotected switches, as above — 60 of
  the DTX ones are the low-level clip), 45 low-rate MDCT-layer streams
  of the sweep and of two-channel material at 6–10 kb/s (the decoder
  disagreement above; 40 of them are streams this round moved from
  the LP layer to the MDCT layer, and the independent decoder agrees
  with this crate on them to one LSB), 8 empty sources (one tool
  refuses a file with no audio) and one 10 ms FEC stream;
* **level against the source** (1 580 streams of at least 0.2 s at
  48 kHz): none decodes more than 1.3 dB above its input — the
  previous matrix had 6 streams 5–8 dB hot. 27 are more than 3 dB
  below: 19 narrow-band codings of the wide-band noise clip (the
  energy above the coded band) and 8 of the sweep at 6–8 kb/s or in
  5 ms frames at 24 kb/s. 13 streams (two-channel speech on a starved
  LP layer, 10 ms packets) have a single 20 ms block at 2.1–2.9× the
  source around it. The pre-round encoder on a 480-stream sample of
  this matrix (weighted towards the cells that fail now): 5 streams above +2 dB (up to +7.6 dB), 92 more than
  3 dB below, 24 with a block above 2× (up to 4.9×).

**Level, tool-free** (`tests/level_matrix.rs`): the decoded level
against the source for every packet duration × mode × bandwidth ×
mono / stereo on a 440 Hz tone, a sweep, band-limited noise and a
speech-like signal — 704 cells. Tolerance: −3 / +2 dB for tones,
−4 / +2 dB for noise and speech, no 40 ms block above 1.6× / 1.8× the
source around it. Two starved corners keep the upper bound and may
fall further below it (10 ms LP-layer packets under 17 kb/s and LP
under 4.5 kb/s per channel: −4.5 dB; 2.5 ms MDCT packets under 12
bytes per channel on the speech-like signal: −8 dB). Before the fix
7 of the 12 cells of the old tonal test's 10 ms rows sat between +3.5
and +8.3 dB with single blocks at 9–12× the source; all of them now
pass the tolerance above.

The defect behind those: the LP layer's pulse decisions are greedy
and per sample, so everything inside the rate control's dead zone is
left uncoded on every sample. On a steady tone those omissions are one
coherent sinusoid at the resonance of the §5.2.3.3 shaping filter,
where the quantiser's own error feedback does not see it grow. Each
rate-controlled frame's reconstruction — the decoder's synthesis,
which the encoder already runs — is now checked against the input
level and requantised (smaller dead zone, then finer gains) until it
holds.

Not measured: decode under simulated packet loss against a tool (the
tool's loss pattern is random).

A top-level `OpusDecoder::decode_packet` packet → PCM orchestration is
now in place: it parses the §3.1 TOC, splits the §3.2 frame packing
(all four frame-count codes), runs the §4.5 multi-frame loop, routes
each Opus frame by mode, and lays out the interleaved 48 kHz output
buffer (RFC 7845 §5.1) with correct per-frame sample counts. Both **mono
and stereo SILK-only** packets now decode **end-to-end to real PCM**: the
§4.2 bitstream decode (the §4.2.3 header bits, the §4.2.5 LBRR / §4.2.6
regular SILK frame loop, each frame decoded in Table-5 order through
gains / LSF chain / LTP / excitation with inter-frame state threaded),
then the §4.2.7.9 LTP / LPC synthesis filters in the **exact
fixed-point arithmetic of the RFC 6716 §A embedded reference listing**
(`silk_decode_core` — Q14 excitation, Q13/Q15 LTP with output-history
re-whitening and gain-change state rescaling, Q14 LPC, i16 output; the
per-subframe LPC selection and all cross-frame histories included),
then the §4.2.8 mono one-sample delay and the §4.2.9 resample to
48 kHz (`SilkUpsampler` — the reference decoder's fixed-point
resampler: per-rate delay compensation, 2× allpass upsampling,
fractional-phase 8-tap FIR interpolation, with the RFC 8251 §5
correction). For **stereo**, the §4.2.2 mid/side interleave (mid
frame then side frame per 20 ms interval, the §4.2.7.2 mid-only flag
skipping the side frame) is decoded into two independent per-channel
synthesis states and converted from mid/side to left/right by the
integer §4.2.8 unmixer (`stereo_ms_to_lr_i16`), run **per SILK
interval** with that interval's §4.2.7.1 weights and the cross-packet
unmix history. The
§4.5.2 SILK state reset (CELT→SILK transition) and the §4.2.7.1
mono→stereo weight reset are applied across packets. **SILK decode is
bit-exact against the reference listing's decoder** (RFC 8251
corrections applied): every pure-SILK fixture and a 100+-stream
oracle corpus (NB/MB/WB × 10/20/40/60 ms × mono + mid/side stereo ×
6–40 kb/s, transient-heavy content) reproduces the reference decode
sample-for-sample at 48 kHz; the gates in
`tests/silk_reference_waveform.rs` sit at a 100 dB floor.
**CELT-only packets now decode
end-to-end to real PCM** (`FrameDecodeStatus::CeltDecoded`): the whole
§4.3 Table-56 entropy layer runs with the normative per-symbol budget
gates (`celt_frame_decode` — silence with the exhausted-budget rule,
the §4.3.7.1 post-filter parameters, transient + intra, §4.3.2.1
coarse energy with its three low-budget fallbacks, §4.3.1 TF flags,
spread, the shrinking-budget dynalloc boosts, trim, the §4.3.3
*implicit* allocation ported in exact 1/8-bit integer arithmetic
(`celt_rate_alloc` — quality-row search, 6-step interpolation
bisection, backward skip decode, intensity / dual-stereo, fine-energy
split), §4.3.2.2 fine energy, the §4.3.4 recursive band decode
(`celt_band_decode` — PVQ leaves with the exact two-stride spreading
rotation, split angles on the triangular / uniform / step PDFs with
bit-exact mid/side weighting, stereo merge + intensity + dual-stereo,
Haar/Hadamard time-frequency reorganization, spectral folding with the
RFC 8251 §9 update, collapse masks), the §4.3.5 anti-collapse, and the
§4.3.2.3 final fine bits), then the signal half (`celt_mdct_synthesis`
— denormalisation in the log2-amplitude energy domain with the
RFC 8251 §8 cap, unit-scale inverse MDCT for long and short blocks
under the low-overlap window, overlap-add, the recursive §4.3.7.1 comb
filter with crossfaded parameter transitions, §4.3.7.2 de-emphasis),
with all cross-frame state carried and the §4.5.2 resets applied.
Validated against the reference decodes of the fixture corpus:
`celt-fb-stereo-128kbps` (20 ms FB stereo) and `celt-2.5ms-low-latency`
reconstruct at **~88–108 dB SNR** — i16-quantization-level waveform
agreement — and a 60+-stream black-box low-bitrate corpus (6–48 kb/s,
2.5–20 ms, mono/stereo, transient-heavy content) decodes at the
float-arithmetic noise floor against the reference listing's decoder
(~80–111 dB; every packet ≥ 55 dB — the formerly-reported transient
seam does not reproduce against a reference-lineage decode). **Hybrid packets decode end-to-end**
(`FrameDecodeStatus::HybridDecoded`): the SILK layer (WB internal) and
the CELT layer (bands 17–21) share one range coder with the §4.5.1
redundancy side information decoded between them (the main coder's
buffer reduced per §4.5.1.3 so its raw bits read from the reduced
end), and the 48 kHz outputs sum per §4.4 — the bit-exact SILK band
lands on the reference timeline through the reference §4.2.9
resampler, and `hybrid-fb-mono-28kbps` decodes at **~71 dB**
whole-stream against the reference-listing decode (float-noise floor;
gated at 60 dB), with hybrid SWB oracle streams at ~93–98 dB. The **§4.5
transition machinery is in place**: the 5 ms redundant CELT frame is
decoded like a CELT-only frame (own coder, no TOC, carrier channels /
bandwidth with the MB→WB override) through the stream's single CELT
state whose geometry adapts without dropping state, the §4.5.2 resets
land where Figure 18 puts them (an end-position redundant frame takes
the reset and warms the following CELT frames; a beginning-position
one continues the previous state ahead of the deferred main-layer
reset), and the §4.5.1.4 output stitching (first-2.5 ms-as-is +
power-complementary cross-lap) is applied on both placements — the
`mode-switching` fixture decodes at ~103 dB whole-stream against the
reference-listing decode (hybrid segment, transition window and
CELT-only segment all at the float-noise floor). **Packet-loss concealment
(§4.4)** (`OpusDecoder::conceal_loss`, and every frame of at most one
byte inside a packet — a DTX slot): SILK-only and Hybrid frames run
the RFC 6716 Appendix A procedure at the internal SILK rate
(`silk_loss`: excitation-driven extrapolation with a decaying
single-tap long-term predictor, comfort noise tracked from inactive
frames, fade-in of the first decoded frame, bandwidth-expanded filters
after a gap) through the same stereo unmix, delay and resampler state
as decoded audio, so SILK output across DTX and loss is bit-identical
to the listing's decoder; the Hybrid CELT layer is filled with band
noise at band energies that decay with each concealed frame. CELT-only
frames repeat the pitch period of the output history with an
energy-decay envelope and a 2.5 ms cross-lap into the next decoded
frame (this crate's own design — it does not reproduce any other
decoder's waveform). In-band FEC (`decode_packet_fec`) remains the
preferred recovery when the next packet is available.

Round 448 lands the last untouched §2.1 subsystem: **§2.1.9
discontinuous transmission**, on both sides of the wire. Decoder
side, a §3.2.1 zero-length frame no longer snaps to digital silence:
RFC 7845 §4.1 pins the intent ("explicitly request the use of Packet
Loss Concealment"), so `decode_packet` routes every zero-length frame
through the §4.4 hold — per-mode extrapolation with the concealment
energy decay — with the §4.4 bookkeeping moved per-frame so
zero-length frames combined into code-2/3 packets hold their exact
place in the concealment timeline. Encoder side, `set_dtx` lands on
**every arm** (`SilkEncoderMono/Stereo`, `HybridEncoderMono/Stereo`,
`CeltVbrEncoder`, and the four SILK/Hybrid VBR arms): a fully
inactive packet (the §4.2.3 activity floor; digital silence on the
CELT arm) is — after a 2-packet transmitted hangover that carries the
last active packet's §4.2.5 LBRR — replaced by the **1-byte TOC-only
marker** (one §3.2.1 zero-length frame), with one real packet coded
per 400 ms of suppression ("only one frame is encoded every
400 milliseconds", §2.1.9). While suppressing, the encoder freezes
every decoder-authoritative mirror (the decoder decodes nothing for a
zero-length frame, so both sides freeze identically), and the first
coded packet after a run carries no LTP (SILK) and intra energies
(CELT/Hybrid), so its reconstruction never depends on what a
decoder's own non-normative concealment left behind. Measured: 141 of
150 silent-run packets suppressed (silent-run bytes at 16% of the
DTX-off run); the §A reference-listing decoder accepts every DTX
stream with exact packet/sample counts — SILK bit-exact until the
first suppression, Hybrid at 118 dB pre-run and 50 dB from resume,
CELT at 105 dB pre-run and **102 dB (max 1 LSB) from the intra
resume** — and the listing encoder's own DTX stream (273 markers/401
packets, now a shipped fixture) decodes through our decoder bit-exact
before the first suppression and to 51 dB / max 60 one refresh period
after resume (`tests/dtx_reference_stream.rs`). RFC 7845 §4.1 **gap
repair** completes the packet-layer story: `compose_plc_gap_packets`
synthesizes the zero-length-frame packets that fill a capture gap
(§4.1's exact recommendations: configuration held, size changes
delayed, CELT switch only at the end, MB→WB, cheapest packings; the
RFC's 95 ms worked example is pinned byte-for-byte in
`tests/gap_repair.rs`).

Round 450 closes the decode tail and the framework-registry gap.
**Decoding at any §4.2.9 supported output rate** is real
(`OpusDecoder::with_output_rate`, 8 / 12 / 16 / 24 / 48 kHz): the
SILK layer resamples internal → output directly through the full
decoder-side reference-resampler matrix — pass-through, pure 2×,
allpass + fractional FIR, and the AR2 + decimating-FIR chains (3:4,
2:3, 1:2), every one of the 15 rate pairs pinned **bit-exact**
against the §A reference listing's resampler — while the CELT layer
keeps its 48 kHz MDCT grid, zeroes the spectrum above the output
Nyquist before the inverse MDCT, and decimates the de-emphasized
signal at phase 0 (the listing's reduced-rate construction), with
the §4.4 Hybrid sum, §4.5.1.4 cross-laps, FEC, DTX holds, PLC
(duration-rescaled), and the multistream assembly all on the
output-rate timeline. Whole-stream gates against the reference
decoder's own reduced-rate decodes: SILK fixtures **bit-exact** at
8 and 24 kHz, CELT at 88.6–104.0 dB, Hybrid at 70.7–72.9 dB,
mode-switching at 102.6–102.8 dB; a 270-decode corpus sweep
(NB/MB/WB/hybrid/CELT × 10–60 ms × mono/stereo × tone/click/noise ×
all 5 rates) measured **150/150 SILK decodes bit-exact** and
everything else at the float floor (max 1 LSB), zero failures. The
**§4.5 switch seams without redundancy** landed too: Hybrid→SILK now
performs the normative overlap-buffer flush (2.5 ms CELT silence
frame, Figure 18 `c`/`+`) — seam 31.9 dB → **bit-exact** — SILK
bandwidth switches carry the §4.2.8 delay sample (NB↔WB captures now
**bit-exact** whole-stream), and non-normative CELT↔SILK/Hybrid
switches apply the RECOMMENDED 5 ms PLC fill with the
power-complementary crossfade (whole-stream 34–40 dB vs ≈27 dB for a
hard switch, off-seam ≥ 97 dB). Loss re-convergence is gated against
reference decodes of planted-loss captures at 48 kHz AND 16 kHz, and
the decode fuzz target cycles output rates.

### Decoder conformance (RFC 6716 §6)

`tests/conformance_vectors.rs` runs the two §6 gates over a corpus
built the way the RFC builds its own test vectors — bitstreams written
by the Appendix A reference listing's demo program, one mode walk per
SILK bandwidth, per Hybrid bandwidth and over every CELT bandwidth ×
frame size × channel count, plus bitrate sweeps with random frame
sizes and FEC toggles, a mono FEC + DTX stream, low-rate CBR and
low-delay constrained VBR — each paired with that program's 48 kHz
stereo decode:

* **Final range.** `OpusDecoder::final_range()` reproduces the
  encoder's recorded final range coder state on **every packet**
  (1657 packets of the corpus + 128 of the older DTX / switch / loss
  captures; a multi-frame packet reports its last frame, a redundant
  CELT frame is XORed in).
* **Quality measure.** The Appendix A.4 comparison procedure
  (transcribed in the test from the listing embedded in the RFC text;
  it reproduces the listing's own figures to the printed digit) scores
  the decode at every output rate and both channel counts against the
  48 kHz stereo reference. A vector passes at `Q ≥ 0`.

| vector | 48k st | 24k st | 16k st | 12k st | 8k st | 48k mono | 24k mono | 16k mono | 12k mono | 8k mono |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `cv01-celt-modes` | 99.5 | 94.1 | 85.5 | 83.5 | 73.8 | 99.2 | 94.0 | 85.6 | 82.8 | 72.7 |
| `cv02-celt-hq` | 99.6 | 92.5 | 88.0 | 83.6 | 74.7 | 99.2 | 94.3 | 89.0 | 84.1 | 75.4 |
| `cv03-silk-nb-modes` | 100.0 | 96.8 | 95.0 | 90.6 | 78.3 | 96.0 | 95.3 | 94.9 | 90.6 | 78.1 |
| `cv04-silk-mb-modes` | 100.0 | 89.8 | 94.3 | 82.4 | 79.2 | 95.1 | 89.6 | 94.0 | 82.3 | 78.7 |
| `cv05-silk-wb-modes` | 100.0 | 96.9 | 87.2 | 85.7 | 82.9 | 95.8 | 96.0 | 87.2 | 85.6 | 82.9 |
| `cv06-hybrid-swb-modes` | 99.8 | 95.3 | 85.9 | 90.0 | 88.4 | 99.4 | 95.0 | 86.8 | 90.0 | 88.3 |
| `cv07-hybrid-fb-modes` | 99.9 | 93.7 | 85.3 | 89.0 | 86.7 | 99.3 | 97.3 | 85.1 | 88.4 | 85.8 |
| `cv08-voip-sweep` | 99.5 | 51.4 | 47.2 | 58.3 | 39.0 | 99.2 | 51.6 | 46.8 | 58.1 | 38.7 |
| `cv09-audio-sweep` | 99.5 | 94.2 | 50.4 | 85.2 | 43.9 | 99.2 | 95.2 | 50.1 | 86.5 | 43.5 |
| `cv10-voip-mono-fec-dtx` | 100.0 | 97.2 | 87.5 | 86.4 | 83.4 | 100.0 | 97.2 | 87.4 | 86.4 | 83.3 |
| `cv11-audio-cbr-lowrate` | 100.0 | 97.9 | 95.5 | 93.7 | 81.4 | 100.0 | 97.9 | 95.5 | 93.7 | 81.4 |
| `cv12-lowdelay-cvbr` | 99.7 | 94.0 | 83.9 | 90.1 | 85.3 | 99.2 | 96.0 | 83.5 | 90.9 | 85.7 |

**120 / 120 cells pass.** The reduced-rate figures are those of the
measure itself, not of this decoder: the reference program's own
reduced-rate decodes score within 0.1 of every reduced-rate stereo
cell above against its 48 kHz decode (a 16 kHz decode of full-band
content cannot match the reference above 8 kHz), and within 3 points
on the mono cells. Mono output is `DecodedAudio::into_channels(1)` (the
truncating average of the pair); stereo output of mono packets
duplicates the channel.

Building the corpus surfaced one decoder defect, now fixed: a **mono →
stereo switch inside a SILK-only or Hybrid stream** restarted the mid
channel from cleared state, where the normative decoder continues the
mono channel as the mid channel (LTP / LPC histories, gain and NLSF
carries, the §4.2.8 two-sample delay line, the resampler) and only
starts the side channel fresh. The first stereo packets after such a
switch decoded 4–50 dB off the reference; they are now bit-exact (SILK)
/ at the float floor (Hybrid), as is the reverse switch.

The encoder side of the same check: `OpusEncoder::final_range()`
reports the value for each packet written, and
`tests/encoder_final_range.rs` holds the decoder to it on every packet
of 88 forced configurations (SILK NB/MB/WB × 10–60 ms, Hybrid SWB/FB ×
10–60 ms, CELT NB/WB/SWB/FB × 2.5–60 ms, mono and stereo), of the VBR /
constrained VBR / CBR / FEC / DTX variants of each mode, and of mode /
bandwidth ladders with and without §4.5.1 redundancy plus an automatic
bitrate sweep (4118 packets). The same captures decode through the
reference listing's demo decoder — which performs the comparison itself
— without a single range mismatch (124 captures).

**Packet-level features** (`tests/packet_features.rs`, on streams the
crate's own encoder writes): every §3.2 frame-count code — 0, 1, 2,
3 CBR and VBR with 1–6 frames, up to the 48-frame / 120 ms ceiling —
with §3.2.5 padding lengths across the 255-chain boundaries (0, 1, 253,
254, 255, 509, 700 bytes) and the Appendix B self-delimited forms
decodes to the **identical samples and final range** as the same frames
sent one per packet (SILK, Hybrid and CELT, mono and stereo);
zero-length frames inside multi-frame packets are concealed in place;
and RFC 7845 family-1 mappings at every channel count 1–8 plus a
discrete mapping with silent and duplicated channels route each output
channel sample-exactly from the stream channel it names.

**Hostile input.** Eight coverage-guided targets (`fuzz/`): packet
decode at every output rate with interleaved loss concealment and the
fixed-channel re-layout, FEC recovery, multistream, the range coder
differential, and four encoder → decoder round trips (CELT, VBR, the
elected SILK arm, and — new — the unified encoder with every knob
re-drawn mid-stream and the final-range check on each packet). Each ran
610 s twice in this round's bounded sweeps (ASan + debug assertions,
3 at a time). The seven older targets are clean (second sweep, on the
faster kernels: 304 212 / 627 452 / 29.1 M / 17.2 M / 499 361 /
640 734 executions for the first six). The new unified-encoder target
found one encoder defect in its second sweep, now fixed and pinned by
`tests/unified_encoder_knob_regressions.rs`: **changing the packet
duration mid-stream** (`set_frame_tenths_ms` after the first packet)
left the running arm framed for the old duration, so every later
`encode_frame` returned an error. The arm is now re-framed around its
carried CELT and SILK state when the duration changes (the decoder
needs no special treatment for a frame-size change, §4.5), and a
change to 2.5 / 5 ms — which only the MDCT layer can code — switches to
it immediately.

The official `testvector01..12` set named in §6.1 is not part of the
staged documents, so its pass table cannot be reported here.

### Encoder

The **encode side is complete across every RFC 6716 mode** and
fronted by one streaming encoder. `OpusEncoder` (`opus_encoder`)
takes 48 kHz interleaved S16 (`encode_frame`) or floating point
(`encode_frame_f32`, ±1.0, no 16-bit rounding on the way in) and emits
one packet per frame, with
every §2.1 control parameter live: bitrate (6–510 kb/s), operating
mode (auto / SILK / Hybrid / CELT), audio bandwidth (auto / NB / MB /
WB / SWB / FB), packet duration (2.5–60 ms; 40 / 60 ms packets are
native SILK frames or §3.2 code-3 packets of 20 ms CELT / Hybrid
frames), VBR / constrained VBR /
hard CBR (§3.2.5 exact-size padding), DTX, in-band FEC with the
§2.1.7 packet-loss knob, the 0–10 complexity ladder, tapset election,
and the §4.5.1 transition redundancy switch. In `auto`, the mode and
bandwidth follow the bitrate per application profile (`Voip` /
`Audio` / `RestrictedLowDelay`; §2.1.1's sweet spots) **and, with the
signal-adaptive election (`set_signal_adaptive`, registry
`signal-adaptive`, default on), the signal itself**: the crate's own
`SignalAnalyser` (§5 "type of signal (speech vs. music)", designed
from the RFC's mode semantics — tonality, spectral flux, harmonicity
and pitch stability, voiced/unvoiced alternation, transient density,
syllabic envelope modulation, stereo width and a held content-bandwidth
estimate on a 10 ms block grid, a fixed logistic, smoothing and a
two-threshold hysteresis with a 0.4 s dwell) classes each frame as
speech or music; one-channel speech keeps the §2.1.1 ladder, while
music, two-channel material and a signal not yet classified take the
MDCT layer at every rate under the Audio profile (no Hybrid rung:
measured, Hybrid never beats CELT-only on music; the Voip profile,
in-band FEC and DTX keep the LP-layer ladder), the content bandwidth
caps the coded bandwidth
(raises immediate, everything else rate-limited to one signal-driven
change per 1.5 s), and a
configuration change is carried out as a **§4.5.3 Figure 18
normative transition**: a 5 ms redundant CELT frame in the last
old-configuration packet (SILK→CELT, Hybrid→CELT, NB/MB SILK→Hybrid),
in the first new-configuration packet (CELT→SILK / Hybrid), in both
(SILK bandwidth change, Hybrid→NB/MB SILK), or in neither (the WB
SILK↔Hybrid pairs, normative bare). One CELT state threads the whole
stream across the arms with the §4.5.2 reset placement mirrored from
the decoder's own rule table (an end-position frame reset-then-warms
the state the following CELT / Hybrid frames continue; a
beginning-position frame rides the carried chain ahead of the
deferred `|H` main-layer reset), the SILK analyzer carries across WB
SILK↔Hybrid where the decoder carries its SILK state, and every arm
sits on the same 120-sample stream timeline (measured end-to-end lag
120 ± 2 for NB/MB/WB × mono/stereo SILK-only, Hybrid, and CELT).
Changes land one packet after the knob moves — the packet coded when
a change is first seen is the transition carrier — and the redundant
bytes (~5 ms of the richer seam side's rate) ride on top of the
election, outside the VBR drift ledger.

Measured on the crate's corpus (`tests/signal_adaptive_election.rs`:
synthetic speech, four-voice music mono/stereo, speech over a music
bed, tones, silence, an optional real speech sample; own decode; bark
log-spectral distance, lower is better) at equal target rate, the
adaptive election against the bitrate-only ladder: music 12 kb/s
11.4 → 9.0 dB, 16 kb/s 9.6 → 8.9, 24 kb/s 7.6 → 5.7 (steady state
6.9 → 4.4); stereo music 24 kb/s 10.3 → 7.8, 36 kb/s 8.3 → 5.8; tones
16 kb/s 15.6 → 9.8 (steady 6.7), 24 kb/s 14.9 → 9.0 (steady 5.7);
speech over music 24 kb/s 5.7 → 5.3 (figures of the round that
introduced the analyser; since then a stream opens on the MDCT layer,
so a music stream no longer switches at the class decision and a
one-channel speech stream switches once, to the ladder, ~0.8–1.5 s
in); alternating 3 s speech/music segments track every boundary. Black-box `opusdec` and `ffmpeg` decode every adaptive
capture (mono, stereo, alternating, silence) without diagnostics,
`opusdec` agreeing with our decode at 52–62 dB. The same batteries
found and fixed three rate-control defects on the way: the SILK rate
knob's ~4× size cliff at the default pulse target (no operating point
between ~10 and ~70 kb/s), the Hybrid arms coding their SILK layer at
a fixed ~190 B (every Hybrid target below ~80 kb/s emitted 70–80 kb/s;
now elected to a 0.8 payload share, the measured optimum), and the
missing §5.2.3.3 compensation gain on the noise-shaping quantizer
(+3.5–6 dB SNR at every SILK packet size). By these waveform/spectral
metrics the CELT-only arm still leads the SILK-only and Hybrid arms on
speech at 12–48 kb/s; the speech ladder follows the RFC's mode
semantics (the LP layer for speech at WB and below, with its FEC / DTX
/ PLC behaviour) rather than that measure.

**Quality against the source, next to a black-box encoder.** Five
10 s synthetic signals (`oggopus_tool gen`: speech-like with pauses —
two voices at different positions in stereo; music-like — bass, two
chord lines, a lead and percussion, each at its own pan position;
castanet-like clicks on a quiet tone; pink-like noise, partly
decorrelated in stereo; and the low-level clip) × mono / stereo × 8,
12, 16, 24, 32, 48, 64, 96, 128 kb/s = 90 streams per encoder. Both
this encoder (registry defaults) and `opusenc` (defaults) run in hard
CBR so the rates are equal; both are decoded by `opusdec` and measured
against the **source** by `oggopus_tool measure`
(`tests/support/quality_metrics.rs`):

* **segmental SNR** (dB, higher is better) — mean per-20 ms waveform
  SNR, clamped to −10…60 dB. Only meaningful where the coder matches
  the waveform: noise-filled or folded bands and a noise-excited
  predictor score near 0 dB however they sound;
* **log-spectral distortion** (dB, lower is better) — RMS difference
  of the log energies in 24 critical-band-spaced bands. Blind to phase
  and to noise that keeps the band energy;
* **noise-to-mask** (dB, lower is better) — the error spectrum per
  band against a crude threshold (source band energy spread one band
  each way at −10 dB, less 14 dB). No tonality model; over-penalises
  parametric bands like the segmental SNR does;
* **pre-echo** (dB, lower is better) — error energy in the 8 ms before
  each source onset relative to the source energy in the 8 ms after
  it. Defined on the three signals with onsets;
* **level** (dB) and, for stereo, the **image error** (mean absolute
  difference of the inter-channel level difference and of the
  inter-channel correlation, broadband).

None of them is a listening test: the black-box encoder is perceptually
tuned and a better figure here is not a claim of better sound. Each
cell is the mean over the ten streams at that rate: before this round
→ **now** (black-box encoder).

| kb/s | level | segmental SNR | log-spectral distortion | noise-to-mask | pre-echo |
| --- | --- | --- | --- | --- | --- |
| 8 | −3.8 → **−0.3** (−2.2) | 1.6 → **4.4** (6.1) | 15.5 → **9.7** (13.6) | 14.0 → **14.4** (12.8) | −18.3 → **−20.1** (−22.7) |
| 12 | −2.7 → **−0.2** (−1.1) | 5.7 → **8.1** (7.4) | 12.0 → **5.6** (8.5) | 12.4 → **12.3** (12.2) | −24.7 → **−22.4** (−20.9) |
| 16 | −1.8 → **−0.1** (−0.7) | 6.8 → **9.7** (8.0) | 11.1 → **4.1** (5.0) | 11.4 → **11.5** (11.9) | −25.2 → **−22.9** (−21.0) |
| 24 | −0.6 → **−0.1** (−0.4) | 9.3 → **12.2** (11.4) | 5.2 → **3.4** (4.2) | 10.5 → **9.8** (10.8) | −25.5 → **−23.6** (−21.5) |
| 32 | −0.4 → **−0.0** (−0.4) | 13.0 → **15.5** (12.8) | 3.7 → **2.7** (3.9) | 8.4 → **7.7** (9.5) | −25.2 → **−24.8** (−23.0) |
| 48 | 0.0 → **0.0** (−0.4) | 17.5 → **17.5** (14.0) | 2.4 → **2.4** (3.5) | 5.1 → **5.1** (7.6) | −27.2 → **−27.2** (−24.6) |
| 64 | 0.0 → **0.0** (−0.1) | 19.0 → **19.0** (15.3) | 2.2 → **2.2** (3.1) | 3.6 → **3.6** (5.8) | −30.0 → **−30.0** (−25.4) |
| 96 | 0.0 → **0.0** (−0.1) | 21.4 → **21.4** (16.8) | 2.0 → **2.0** (2.8) | 1.0 → **1.0** (3.5) | −34.2 → **−34.2** (−28.4) |
| 128 | 0.0 → **0.0** (−0.1) | 23.2 → **23.2** (17.7) | 1.9 → **1.9** (2.7) | −1.0 → **−1.0** (1.8) | −36.3 → **−36.3** (−29.7) |

Stereo image error over the 45 stereo streams: level difference 0.68
→ 0.41 dB (black-box 1.19), correlation 0.052 → 0.046 (0.063). Hard
CBR itself: 35 of the 90 streams had packets above the configured size
before (up to 126 bytes against 60); none now.

What moved the rows up to 32 kb/s, in the order the measures ranked
the defects:

1. **Mode.** At 12 / 16 kb/s stereo music sat on the LP layer:
   log-spectral distortion 14.8 / 12.7 dB, level −5.0 / −3.4 dB,
   segmental SNR 0.2 / 2.5 dB; on the MDCT layer 4.9 / 3.6 dB,
   +0.1 dB, 8.9 / 12.6 dB. Two-channel speech at 12–32 kb/s:
   11.3–4.0 dB → 4.2–2.9 dB of log-spectral distortion and
   2.5–9.3 → 8.3–17.5 dB of segmental SNR. Under the Audio profile
   music, two-channel material and a not-yet-classified signal now
   take the MDCT layer at every rate; one-channel speech keeps the LP
   layer (there the noise-to-mask figure favours it by 1.3–2.1 dB at
   12–16 kb/s, and it is the layer that carries FEC and comfort
   noise), as do the Voip profile, in-band FEC, DTX and a switched-off
   analyser.
2. **Bandwidth of the MDCT layer.** Each step up costs 0–0.5 dB of
   segmental SNR and wins 1–10 dB of log-spectral distortion (speech
   at 12 kb/s: 4.7 dB wideband, 3.4 super-wideband, 2.7 full band;
   noise at 16 kb/s: 16.1 / 5.7 / 1.6), so the ladder is wideband
   below 10 kb/s, super-wideband below 16 kb/s, full band above;
   narrowband never paid.
3. **LP-layer level** (the defect above) and the stereo mid-only
   decision.

Where this encoder is behind the black-box one on these measures:
segmental SNR and noise-to-mask at 8 kb/s (the LP layer on one-channel
speech and clicks: 7.4–9.1 dB against 11.6–16.3 dB of segmental SNR),
noise-to-mask on stereo music at 12–16 kb/s (11.4 / 10.3 dB against
9.4 / 7.8 dB), and pre-echo at 8 kb/s. Click and
low-level material at 12–24 kb/s also lost 1–7 dB of pre-echo this
round where it moved from the LP layer to short MDCT blocks without
the bits to feed them (the mean of the pre-echo column at those
rates).

**VBR.** Delivered rate as a percentage of the target, mean (range)
over the ten streams, and pre-echo on the click signal — before →
now (black-box encoder, whose VBR targets quality, not rate):

| kb/s | delivered before | delivered now | black-box | click pre-echo, dB |
| --- | --- | --- | --- | --- |
| 8 | 105 (93–137) | 100 (99–100) | 78 (63–99) | −17.9 → −20.0 (−23.8) |
| 12 | 96 (88–100) | 99 (92–100) | 115 (63–168) | −26.7 → −23.6 (−24.8) |
| 16 | 95 (84–100) | 99 (91–100) | 119 (77–165) | −28.0 → −25.1 (−26.3) |
| 24 | 95 (73–100) | 100 (100–100) | 135 (78–188) | −26.9 → −26.2 (−30.1) |
| 32 | 96 (79–100) | 100 (98–100) | 133 (79–185) | −25.2 → −28.3 (−32.6) |
| 48 | 95 (78–100) | 100 (98–100) | 129 (79–187) | −27.9 → −34.7 (−37.5) |
| 64 | 95 (78–100) | 100 (98–100) | 126 (79–187) | −33.2 → −38.4 (−40.9) |
| 96 | 95 (78–100) | 100 (98–100) | 124 (79–186) | −38.4 → −43.2 (−47.2) |
| 128 | 95 (78–100) | 100 (98–100) | 121 (75–181) | −41.3 → −46.2 (−50.4) |

Unconstrained VBR used to forget what a pause left unspent after one
packet (speech with pauses delivered 78–93 % of its target); it now
banks up to two seconds of it and hands it back over about half a
second, at most half a packet target per packet (DTX markers are not
banked). An MDCT-layer packet holding an onset is granted half a
packet target on top, repaid by the packets after it — the pre-echo
column from 32 kb/s up, at an unchanged delivered rate; the black-box
figures there are at 21–35 % more bits. `tests/rate_accuracy.rs` pins
exact hard CBR, the VBR average and the constrained-VBR reservoir.

`tests/quality_vs_blackbox.rs` (speech-like and music-like sources
against `opusenc` at equal rate when the binary is present, graded by
a bark log-spectral distance with a 1.5 dB steady-state gap bound)
remains as a regression gate.

### Throughput

`cargo bench --bench codec_speed` (`benches/codec_speed.rs`) encodes and
decodes a 10 s synthetic clip with the unified encoder (complexity 4,
VBR, automatic mode: 16 kb/s speech profile → the LP layer, 32 kb/s →
Hybrid for mono, 64 / 128 kb/s audio profile → the MDCT layer) and
reports multiples of real time, single thread, median of 5 passes
(Apple M-series, a machine shared with other builds — treat the
figures as ±15 %).

Profile first (macOS `sample`, 64 kb/s mono): **96 % of CELT decode**
sat in the inverse MDCT and **93 % of CELT encode** in the forward
MDCT, both evaluated as O(N²) rotation recurrences; once those were
gone, the PVQ codebook-size function `V(N, K)` — recomputed from the
§4.3.4.2 recurrence, with two allocations, for every coordinate of
every coded vector — was 50 % of decode and 30 % of encode. Three
changes, all with **bit-identical output** (124 encoder captures and
30 decode dumps / 2.2 M samples compared byte for byte against the
previous build):

* `celt_mdct_fast` — both MDCT directions as a type-IV DCT folded onto
  one N/2-point complex DFT (mixed radix 2 / 3 / 5, tables built once
  per block size, stack scratch only);
* `pvq_codebook_size` — a table of every representable `V(N, K)` built
  once from the recurrence (about 12 000 cells), a lookup per call;
* CELT synthesis reuses its working buffers (no per-frame allocation in
  the transform path), and the SILK and CELT pitch-search correlations
  run on slices with the lag-independent window energy hoisted.

| channels | target kb/s | layer | encode before → after (× real time) | decode before → after (× real time) |
| --- | --- | --- | --- | --- |
| 1 | 16 | SILK | 24.9 → 30.3 | 1562 → 1558 |
| 1 | 32 | Hybrid | 5.0 → 30.6 | 6.0 → 592 |
| 1 | 64 | CELT | 5.6 → 213 | 5.8 → 595 |
| 1 | 128 | CELT | 5.5 → 183 | 5.6 → 478 |
| 2 | 16 | SILK | 34.3 → 37.1 | 1371 → 1472 |
| 2 | 32 | SILK | 14.7 → 15.9 | 771 → 779 |
| 2 | 64 | CELT | 3.2 → 166 | 3.4 → 388 |
| 2 | 128 | CELT | 3.1 → 153 | 3.1 → 323 |

The following round then made the LP-layer encoder a third slower:
every trial encode also runs the decoder's own synthesis as its frame
mirror. That is recovered, and more. User CPU time of whole-clip
encodes and decodes of the 10 s speech-like / music-like clips, forced
mode, 48 kHz, best of three, as multiples of real time (three builds
measured in turn on a shared machine — the ratios are the result, the
absolute figures move by ±15 %):

| mode | channels | kb/s | encode: two rounds ago → last round → **now** | decode now |
| --- | --- | --- | --- | --- |
| SILK | 1 | 16 | 30.7 → 18.6 → **49.2** | 1 625 |
| SILK | 2 | 24 | 18.6 → 11.9 → **33.7** | 972 |
| Hybrid | 1 | 32 | 28.7 → 19.7 → **53.6** | 684 |
| Hybrid | 2 | 48 | 20.9 → 13.8 → **36.0** | 395 |
| CELT | 1 | 64 | 236 → 231 → **267** | 700 |
| CELT | 2 | 64 | 181 → 191 → **216** | 462 |
| CELT | 2 | 128 | 165 → 128 → **154** | 352 |

What did it, all with **byte-identical output** (91 streams — every
mode, 8–128 kb/s, 10 / 20 / 60 ms, CBR, FEC, DTX, complexity 9 —
compared against the build before each step):

* the rate election runs up to six full trial encodes of a packet,
  and each one repeated the LPC analysis, the NLSF conversion and
  quantisation, the pitch search and the LTP codebook search, none of
  which depends on the quantisation-rate knob beyond one switch. That
  half of the frame analysis is memoised by content and shared by the
  clones the election works on (17.6 → 34×);
* the LTP loop-gain bound introduced with the frame mirror evaluated
  490 cosines and sines per codebook row per subframe; its frequency
  grid is computed once, and the bound is skipped when it is not in
  force (34 → 47×);
* the pitch correlations of the MDCT pre-filter search, the LP pitch
  analysis and the signal analyser advance four lags per pass — four
  or eight independent accumulation chains instead of one or two, each
  sum formed in the same sample order as before; the 48 kHz decimator
  does the same over four output samples;
* the cosines of the NLSF root-bracketing grid (5 130 / 8 208
  evaluations a frame) are tabulated; the DFT copies its one-point
  leaves instead of recursing into them.

What is left: the LP layer's election still runs two to six complete
quantisations of every packet, each ending in nine scratch range
encodes of the excitation to pick its rate level — about a third of
LP encode; the MDCT layer's PVQ pulse search is 14 % of its encode and
the mixed-radix DFT 10 % of encode and 20 % of decode.

Underneath sit the per-mode arms, each usable directly:

* **SILK-only** (`SilkEncoderMono` / `SilkEncoderStereo`): the full
  §5.2.3 signal analysis — Burg LPC → analysis-direction NLSF
  conversion → analysis-by-synthesis stage-1/2 NLSF quantisation on
  the real decode chain → whitened-domain pitch analysis with joint
  lag/contour quantisation → exact-distortion LTP codebook search →
  residual-energy gain selection through the §4.2.7.4 quantizer → a
  closed-loop excitation quantizer (LCG sign inversion included),
  the §5.2.3.8 noise-shaping quantizer with a 2–4-state
  delayed-decision trellis on the higher complexity rungs, the
  §5.2.2 stereo mixing front end with the §4.2.7.1 weight codebook
  and §4.2.7.2 mid-only escape per interval, §4.2.5 LBRR (FEC) and
  §2.1.9 DTX emission, and the §5.2.3.9 rate loop
  (`encode_packet_elected`: a warm-started secant on the pulse-RMS
  knob over cloned trial encodes). NB/MB/WB × 10/20/40/60 ms; every
  elected oracle stream decodes **bit-exactly** through the §A
  reference-listing decoder.
* **CELT-only** (`CeltEncoder`): the whole §5.3 mirror of the §4.3
  decoder — silence, the §5.3.1 pitch pre-filter with the full
  decision ladder and tapset election, transient / short blocks,
  two-pass coarse energy with the decoder-lockstep energy carry,
  §4.3.4.5 tf analysis (Haar-level L1 metric + Viterbi smoothing),
  spreading, dynalloc, trim, the §4.3.3 allocation with coded
  skip / intensity / dual-stereo decisions, fine energy, the
  recursive §4.3.4 band coder with PVQ search and exact §4.3.4.2
  index construction, anti-collapse, and the fixed-size §5.1.5
  finalization. NB/WB/SWB/FB × 2.5/5/10/20 ms × mono/stereo at any
  payload 2..=1275; streams decode through the reference listing at
  88–108 dB agreement with our decoder and land within 2.7–3.3 dB of
  the listing's own encoder at matched CBR rates.
* **Hybrid** (`HybridEncoderMono` / `HybridEncoderStereo`): the WB
  SILK layer and CELT bands 17.. on one range coder with the two
  layers delay-matched (a 165-tap 48→16 kHz decimator + the §4.2.9
  resampler + the §4.2.8 delay equal the 120-sample MDCT overlap),
  SWB/FB × 10/20 ms, with FEC / DTX and now the explicit §4.5.1.1
  redundancy flag, §4.5.1.2 position and §4.5.1.3 size when a
  transition rides (the main CELT layer is coded against the
  reduced budget). Listing agreement 104–108 dB.
* **Rate control** (`vbr`): `VbrRateControl` — unconstrained drift
  correction or the §2.1.8 constrained bit-reservoir bound
  (provable `n·target + cap` window) — behind `CeltVbrEncoder`,
  `HybridVbrEncoderMono/Stereo` and `SilkVbrEncoderMono/Stereo`
  (realized averages within 0.1–5 % of target on every arm).

Validation of the unified encoder's transition ladders (10 legs
walking every Figure 18 class, mono and stereo) through the crate's
own decoder pins the redundancy decision, its §4.5.1.2 position and
its §4.5.1.3 size packet by packet; through the two black-box
decoders (the §A reference listing's demo decoder and `opusdec`) the
streams decode without error and agree with our decoder at 86.6 dB
(stereo) / 60.3 dB (mono) whole-stream against the listing and
62 dB against `opusdec`, the residual being the decoders' own
non-normative post-switch conditioning on the CELT→Hybrid legs
(37 → 70 dB over four packets, present with and without redundancy).
Seam quality over the §4.5.3 Figure 19 concealment fallback:
SILK→CELT 6.9 → 32.3 dB, CELT→Hybrid 17.9 → 24.0 dB, CELT→SILK at
parity with the (already strong) §4.4 fill on steady content.

Differential encoder/decoder testing and a restored cargo-fuzz suite
(6 coverage-guided targets, incl. an encoder↔decoder range-coder
roundtrip and the CELT / VBR encode→decode harnesses) have also
hardened the decoder: five mis-transcribed rows
in the §4.2.7.8.3 split tables (now verified cell-by-cell against the
RFC across all 64 rows), a `dec_bits(32)` shift overflow, a
§4.2.7.5.8 recurrence i64 overflow on adversarial input, and the
§4.2.7.8 10 ms-MB 128-vs-120-sample special case (previously every
10 ms MB SILK packet failed to synthesize) are all fixed with
regression tests. The round-388 encoder work exposed one more
long-standing decode bug: the §4.2.7.5.6 P/Q recurrence dropped the
"p_Q16[k][k+2] = p_Q16[k][k]" symmetric-mirror boundary condition at
the j = k+1 read (substituting 0), producing badly wrong LPC filters
that burned up to 12 prediction-gain-limiter rounds on perfectly
stable codebook vectors — now fixed and pinned by an analytic
closed-form regression over all 64 NB/WB stage-1 codebook entries.
Round 391 closed two more reconstruction-level streaming gaps: the
§4.2.7.4 gain-clamp base (`previous_log_gain`) and the §4.2.7.5.5
NLSF interpolation base `n0` now carry ACROSS Opus frames in the
streaming `OpusDecoder` (both were previously re-armed per packet,
so the first frame of every packet skipped the independent-gain
clamp and ignored its coded `w_Q2`), cleared exactly on the RFC's
reset events (§4.5.2 SILK reset, bandwidth change, uncoded side
frame) and seeded from the LBRR reconstruction after FEC recovery
under the §4.2.7.4 packet-loss latitude.

The crate ships a large, individually unit-tested set of SILK and
CELT building blocks plus a complete RFC 7845 multistream /
multichannel decode subsystem (1440+ lib tests + SILK-fixture,
multistream (incl. the 5.1 reference-listing gate), FEC, CELT
synthesis-backend, CELT-encode, Hybrid-encode, VBR, DTX (encoder,
decoder-hold, and reference-stream suites), §4.1 gap-repair, and
registry-resolution integration suites). Per-stage progress lives in
`CHANGELOG.md`.

## What works

**Packet → PCM orchestration (RFC 6716 §3 / §4):**

- `OpusDecoder::decode_packet` — the top-level packet → interleaved
  48 kHz PCM path: TOC parse, §3.2 frame split, §4.5 multi-frame loop,
  per-mode routing, the §4.5.2 cross-packet SILK state reset, the
  cross-packet §4.2.7.4 / §4.2.7.5.5 reconstruction carry, and the
  RFC 7845 §5.1 output sample-count layout. Mono SILK-only packets decode
  end-to-end to real PCM (bitstream → §4.2.7.9 synthesis → §4.2.9
  resample); other modes emit correct-length silence flagged via
  `FrameDecodeStatus`.
- `silk_decode::decode_silk_frame` — the §4.2.6 / §4.2.7 in-order SILK
  frame decode that composes the per-stage decoders in exact Table-5
  symbol order and runs the LSF → stable-Q12-LPC chain.
- `silk_synthesis::synthesize_silk_frame` — the §4.2.7.9 synthesis
  composition: §4.2.7.9.1 LTP + §4.2.7.9.2 LPC filters with the §4.2.7.9
  per-subframe LPC selection and cross-frame `SilkSynthState` histories,
  producing internal-rate (8/12/16 kHz) time-domain samples.
- `OpusDecoder::decode_silk_only_stereo` — the §4.2.2 stereo SILK decode:
  the §4.2.3 two-channel header bits, the §4.2.5 / §4.2.6 interleaved
  mid/side SILK frames (the §4.2.7.1 weights + §4.2.7.2 mid-only flag on
  the mid frame; an uncoded side frame clears its §4.2.7.9 LTP buffer per
  §4.5.2), two independent per-channel synthesis states, and the §4.2.8
  `silk_stereo::stereo_ms_to_lr` mid/side → left/right unmix run per SILK
  interval into interleaved L/R PCM.

- `OpusDecoder::with_output_rate` — decode at any §4.2.9 supported
  output rate (8/12/16/24/48 kHz): SILK internal → output through the
  full decoder-side reference resampler matrix (bit-exact), CELT via
  the output-Nyquist spectrum bound + phase-0 decimation of the
  de-emphasized 48 kHz signal, Hybrid summing and every cross-lap /
  concealment path on the output-rate timeline
  (`tests/downsampled_decode.rs`).
- §4.5 seams without redundancy: the normative Hybrid→SILK CELT
  overlap flush (2.5 ms silence frame, direct mix), SILK
  bandwidth-change state policy (delay sample carried; bit-exact
  NB↔WB switch captures), and the RECOMMENDED 5 ms PLC fill with
  power-complementary crossfade on CELT↔SILK/Hybrid switches
  (`tests/mode_switch_seams.rs`, `tests/plc_reconvergence.rs`).

**Packet & framing (RFC 6716 §3 / §4.2):**

- `OpusTocByte` — the §3.1 TOC parser (config × stereo flag × frame-count
  code).
- `OpusPacket` — the §3.2 frame-packing parser for all four frame-count
  codes (single, two-equal, two-unequal, signalled with optional VBR
  lengths + padding); returned frame slices borrow from the input.
- `parse_self_delimited` — RFC 6716 Appendix B self-delimiting framing
  (for chaining inside a multistream demuxer).
- `OpusFrameRouting` — §3.1 / §4.2 mode dispatch (SILK-only / Hybrid /
  CELT-only, SILK-frame count, per-frame LBRR-flag gating, channel
  multiplier).
- A §3.4 R1–R7 malformed-input rejection audit
  (`tests/malformed_input.rs`).
- An **end-to-end SILK fixture-decode suite** (`tests/silk_fixture_decode.rs`)
  that decodes the in-project NB-mono / WB-stereo / MB-60 ms-mono Opus
  streams packet-by-packet through `decode_packet` and validates §3.1 TOC
  routing, whole-stream error-free SILK decode (mono + stereo, NB/MB/WB,
  20/60 ms), §3 sample-count accounting, and 440 Hz dominance on the NB
  sine fixture.
- A **SILK waveform regression-gate suite**
  (`tests/silk_reference_waveform.rs`) that compares each SILK-bearing
  fixture's pre-skip-trimmed 48 kHz decode against its shipped
  reference decode (produced by the §A reference listing's decoder
  with the RFC 8251 corrections) at a **100 dB floor** — the SILK
  fixtures decode bit-exactly, pinning the fixed-point §4.2.7.9 core,
  the integer §4.2.8 unmix + mono delay, and the reference §4.2.9
  resampler.

**Multistream / multichannel (RFC 7845 §3 / §5.1 / §5.1.1):**

- `OpusHead` — the §5.1 identification-header parser: version (with the
  major-nibble compatibility bound), output channel count, pre-skip,
  input sample rate, output gain, mapping family, and the §5.1.1
  channel-mapping table (stream count N, coupled count M, per-output
  mapping indices). Enforces every MUST in §5.1 / §5.1.1 (non-zero
  channel/stream counts, per-family channel ranges, `M ≤ N`,
  `M + N ≤ 255`, and the `< M+N` / 255 mapping-index bound). Family 0
  synthesizes the table from the RFC-pinned defaults.
- `split_multistream_packet` — the §3 N-packet split: the first `N − 1`
  streams via Appendix-B self-delimited framing, the final stream as the
  undelimited remainder.
- `MultistreamDecoder` — the multichannel decode: one stateful
  sub-decoder per coded stream, decoding each split packet and
  assembling the `C` output channels by the §5.1.1 index rule
  (coupled-stream L/R by parity, mono streams, index-255 silence, a
  decoded channel routed to multiple outputs), with the §3 equal-duration
  constraint enforced. Validated end-to-end against the real SILK
  fixtures: an `N = 1` family-0 decode is byte-identical to a plain
  `OpusDecoder`, a coupled-stream L/R split reproduces a plain stereo
  decode exactly, and mono-pair / swapped / silence / duplicate maps all
  route correctly.
- `apply_output_gain` / `PreSkip` — the §5.1 post-decode output-gain
  application (Q7.8 dB, i16-saturating) and the cross-packet pre-skip
  accumulator.
- `register(ctx)` — the framework registration declares the `opus`
  codec id with its RFC 7845 §5.1 payload magic (`OpusHead`), so
  container layers without a codec tag resolve an Opus logical stream
  from its first payload bytes
  (`CodecRegistry::resolve_payload_magic_ref`); `OpusTags` and every
  truncation of the magic are refused by construction (pinned in
  `tests/registry_resolution.rs`). Since round 450 the registration
  also wires working **decoder/encoder factories** (`make_decoder` /
  `make_encoder`, the dual-API convention): registry resolution
  constructs an `OpusStreamDecoder` honouring `CodecParameters`
  (extradata `OpusHead` → channels / §5.1.1 multistream mapping /
  pre-skip / output gain, `sample_rate` → any §4.2.9 output rate) or
  an `OpusStreamEncoder` on the unified `OpusEncoder` (mode / bandwidth / application / cbr / fec / packet-loss / redundancy options included) (channels,
  `bit_rate`, and the typed `OpusEncoderOptions` schema: bandwidth,
  frame-ms, constrained-vbr, dtx, tapset-election, complexity,
  signal-adaptive).
  What a muxer gets from the encoder: `output_params().extradata` is
  the RFC 7845 §5.1 identification header (channel count, pre-skip,
  input rate, mapping family 0); packets are timed in 1/48000 units
  whatever the input rate, starting at the first input frame's
  timestamp; **every packet is flagged as a random-access point**;
  the durations add up to exactly pre-skip + source length (the last
  packet's duration is shortened by the §4.4 end trim, and the stream
  always covers its final pre-skip samples); `SEEK_PRE_ROLL_SAMPLES`
  is the §4.6 pre-roll (3 840). Input layouts: `S16`, `S16P`, `F32`,
  `F32P`, `F64`, `F64P`, `S32`, `S32P`, `S24`, `U8`, `U8P`, `S8` —
  everything wider than 16 bits reaches the coder in floating point
  with no 16-bit rounding step; non-finite floats read as silence and
  out-of-range ones are limited. The decoder delivers `S16` (default),
  `S16P`, `S32(P)`, `F32(P)` or `F64(P)` as `sample_format` asks (exact
  conversions of its 16-bit output) and states its output shape through
  `Decoder::output_params`. Option keys of another namespace
  (`mkv.*`, `mp4.*`, …) are skipped; `opus.<key>` addresses this
  encoder; unknown bare / `opus.` keys are an error.
  Registry-resolved decodes of the SILK fixtures are bit-exact
  against their reference decodes.

**Range coder (RFC 6716 §4.1 / §5.1):** `RangeDecoder` — the shared
entropy primitive consumed by both layers, including the §4.1.2
two-step `ec_decode` / `ec_dec_update` path and the Laplace / iCDF
helpers — and `RangeEncoder`, its bit-exact §5.1 write-side mirror
(validated by per-primitive roundtrips, `tell`/`tell_frac` lockstep,
a 5000-seed mixed-symbol fuzz roundtrip, and a coverage-guided
libfuzzer differential target).

**Unified encoder (RFC 6716 §2.1 / §4.5):** `OpusEncoder`
(`opus_encoder`) — one streaming front end over the three arms with
every §2.1 knob, bitrate-driven mode/bandwidth selection per
`Application`, and the §4.5.3 Figure 18 transitions written with
their §4.5.1 redundant CELT frames (`encode_redundant_celt_frame`;
the §4.5.1.2 position symbol via
`encode_silk_only_packet_{mono,stereo}_red`; the Hybrid arms'
`RedundancyPlan` through `encode_packet_elected_with`), the §4.5.2
reset placement mirrored from `decide_state_resets`, and 48 kHz →
8/12/16 kHz input decimation on the CELT 120-sample timeline
(`tests/unified_encoder_transitions.rs`).

**SILK encode side (RFC 6716 §5.2 bitstream back end):** write-side
mirrors of every §4.2.7 stage sharing the decode tables
(`SilkFrameHeader::encode_pre_gains` / `encode_lsf_stage1`,
`SubframeGains::encode`/`quantize`, `LsfStage2::encode`,
`LsfInterpolated::encode_index`, `encode_lcg_seed`,
`LtpParameters::encode`, `Excitation::encode`), the Table-5
whole-frame composition `encode_silk_frame`, the §4.2.3/§4.2.4
header-bit writer `SilkHeaderBits::encode` (mono + two-channel), the
§3.1 TOC composer `OpusTocByte::compose_byte`, and the packet-level
`encode_silk_only_packet_mono` / `encode_silk_only_packet_stereo`
(each with a `_with_lbrr` variant for §4.2.5 in-band-FEC emission;
the stereo entry writes the §4.2.2 mid/side interleave with the
§4.2.7.1 weights and gated §4.2.7.2 mid-only flag per interval and
threads two independent per-channel carried states, exactly
mirroring the decoder's stereo walk) — every layer
roundtrip-verified against the decoder, up to whole packets decoding
end-to-end through `OpusDecoder::decode_packet` (mono and stereo)
and FEC recovery through `decode_packet_fec`.

**Stereo encode analysis (§4.2.7.1 / §4.2.8 write half):**
`stereo_lr_to_ms` — the exact algebraic inverse of the §4.2.8
unmixer (frame-aligned L/R → mid/side with the decoder's
weight-interpolation ramp, one-sample lookahead for the final `p0`,
`StereoDownmixState` history; a multi-frame roundtrip through
`stereo_ms_to_lr` reproduces the input at the §4.2.8 one-sample
delay) — `estimate_stereo_weights` (least-squares fit of the raw
side onto the `p0` / mid predictor pair, f64 normal equations) and
`StereoWeightSymbols::quantize` (exhaustive deterministic argmin
over the 5625-quintuple §4.2.7.1 codebook; representable targets
roundtrip value-exactly).

**§2.1.9 discontinuous transmission (`set_dtx`, every encoder arm):**
inactive packets (the SILK arms' §4.2.3 activity floor; the CELT-only
arm's digital silence, or — with the signal-adaptive election on — the
analyser's tracked noise floor plus margin, so background noise
suppresses too) suppress to the 1-byte TOC-only §3.2.1 marker after
a 2-packet hangover, one coded refresh per 400 ms of suppression,
decoder-authoritative mirrors frozen across the run, LTP-free (SILK)
/ intra-energy (CELT, Hybrid) resume; markers pass through the
elected / VBR paths without an election and are never CBR-padded
(`EncodedSilkPacket::is_dtx`; `tests/dtx_encode.rs`,
`tests/dtx_reference_stream.rs`). Decoder side, every §3.2.1
zero-length frame runs the §4.4 hold per RFC 7845 §4.1 (see
`FrameDecodeStatus::DtxOrLost`).

**RFC 7845 §4.1 gap repair:** `compose_plc_gap_packets` — the
synthesized zero-length-frame packet sequence that requests PLC
across a capture gap (configuration held, frame-size changes
delayed, CELT switch only at the end of the gap, MB→WB, cheapest
§3.2 packings under the R5 bound; `tests/gap_repair.rs`).

**Packet-framing / RFC 7845 write side:** `compose_packet` /
`compose_packet_code3` / `compose_self_delimited` / `encode_length` —
the §3.2 + Appendix-B framing writers (all four codes, CBR/VBR,
§3.2.5 padding chains, every parser-enforced requirement validated
before writing; roundtripped against `OpusPacket::parse` /
`parse_self_delimited`, including chained self-delimited buffers and
multi-frame SILK packets decoding end-to-end) — plus
`OpusHead::compose` (byte-identical reparse, full §5.1/§5.1.1 MUST
validation) and `assemble_multistream_packet` (§3 stream packing via
the Appendix-B writer, equal-duration constraint enforced,
sample-identical decode through `MultistreamDecoder`).

**SILK (RFC 6716 §4.2):** frame-header decode (§4.2.7.1–§4.2.7.5.1),
subframe gains (§4.2.7.4), the full LSF chain (stage-2 residual → NLSF
reconstruction → stabilization → interpolation → NLSF→LPC →
bandwidth-expansion → prediction-gain limiting, §4.2.7.5.2–§4.2.7.5.8),
LTP parameters (§4.2.7.6), LCG seed (§4.2.7.7), excitation
(§4.2.7.8), LTP + LPC synthesis filters (§4.2.7.9), stereo unmixing
(§4.2.8, including the mono one-sample delay), the §4.2.9 resampler
(`SilkUpsampler` — the reference decoder's fixed-point resampler over
the Table 54 budget machinery), and **in-band FEC
recovery** (§2.1.7 / §4.2.5): `OpusDecoder::decode_packet_fec`
reconstructs a lost frame's audio from the Low Bit-Rate Redundancy
(LBRR) frames carried in the next received packet — decoding the §4.2.5
LBRR frame(s) (mono, or interleaved mid/side for stereo), running the
full §4.2.7.9 synthesis from a fresh state, unmixing a stereo recovery
via §4.2.8, and resampling to 48 kHz, reported through `FecDecodeStatus`.

**CELT (RFC 6716 §4.3 / §4.5):** the §4.3 band layout (Table 55), the
pre-band header symbols (silence / post-filter / transient / intra),
the §4.3.4.5 *time-frequency change decode* (`celt_tf_decode` — the
per-band `tf_change` flag loop, first band absolute and subsequent
bands difference-coded relative to the previous band's choice, plus the
§4.3.1-gated `tf_select` flag and the resulting per-band TF adjustment
vector) layered on the §4.3.4.5 TF-resolution adjustment tables, the
coarse-energy Laplace
parameter tables (§4.3.2.1), the allocation parameter surfaces
(log2-frac / alloc-trim / cache-caps / static-allocation), the
§4.3.4.1 *Bits-to-Pulses* pulse-cost cache (the run-packed
`cache_bits50` / `cache_index50` lookup plus the budget-to-pulse-count
inversion), the §4.3.6 band denormalisation (unit-norm PVQ shape ×
`sqrt(2**log2_energy)`, laid out across the coded bands into the
inverse-MDCT input buffer), the §4.3.7 inverse MDCT transform core (the
`N` frequency-domain bins → `2N` time-domain samples mapping, scaled by
`1/2`, with the §4.3.7 overlap-add window already landed at
`celt_mdct_window`), the §4.3.7 *weighted overlap-add* (`celt_overlap_add`
— the stateful per-channel adder that windows each `2N` inverse-MDCT
block with the low-overlap synthesis window and overlap-adds the leading
half with the previous block's windowed trailing half at hop `N`,
carrying the overlap history across frames and reconstructing the
aliasing-free time-domain signal), the §4.3.4.5 *time-frequency Hadamard
transform* (`celt_tf_hadamard` — the across-block / sequency-order
orthonormal Walsh–Hadamard reshaping that consumes the per-band
`TfDirection`, preserving the unit-norm shape energy), the §4.3.4
*per-band shape decode orchestrator* (`celt_band_shape` — composing
§4.3.4.2 PVQ decode → §4.3.4.3 spreading → §4.3.4.5 TF transform into
one `decode_band_shape` call given a band's `(N, K, spread, tf_adjust,
nb_blocks)`), and the §4.5 redundancy / mode-transition state-reset
machinery.

(The §4.3.3 allocation orchestration and the §4.3.5 anti-collapse —
once listed here as structural blockers — have long been implemented
in exact integer arithmetic; the historical note is kept only in the
changelog. With the RFC 6716 §A embedded reference listing ratified as
staged spec material, no CELT or SILK decode stage remains blocked on
external documentation.)

**CELT / Hybrid encode side (RFC 6716 §5.3):** `CeltEncoder`
(`celt_packet_encode`) — CELT-only code-0 packets over the full
configuration matrix at any constant payload size, via
`celt_analysis` (pre-emphasis, forward MDCT, band energies, transient
detector), `celt_energy_encode` (two-pass coarse + fine + finalise),
`celt_alloc_encode` (the §4.3.3 allocation, encode side),
`celt_band_encode` (the recursive §4.3.4 band coder, encode side),
`celt_pvq_encode` (PVQ search + §4.3.4.2 index construction), the
§4.3.2.1 Laplace encoder, and `RangeEncoder::finish_fixed` (the
fixed-size §5.1.5 finalization) — plus `HybridEncoderMono` /
`HybridEncoderStereo` (`hybrid_packet_encode`): the WB SILK layer
(mono, or the §5.2.2-mixed mid/side stereo pair) and CELT bands 17..
on one range coder with delay-matched layer alignment, each with
`encode_packet_elected` (elected payload with SILK-floor raise).
Validated through the crate's own decoder and the §A
reference-listing decoder (88–108 dB agreement between the two
decoders on our streams).

**Opus-level VBR (RFC 6716 §2.1.8 / §3.2.1):** `vbr::VbrRateControl`
— the per-frame size election under a target-bitrate drift
controller, with the constrained-VBR bit-reservoir discipline
(`elect_packet_bytes` / `commit` / `constrained_ceiling_bits`) — and
its mode arms `vbr::CeltVbrEncoder` (silence collapse, transient
boost), `vbr::HybridVbrEncoderMono` / `HybridVbrEncoderStereo`
(floor-raise feedback), and `vbr::SilkVbrEncoderMono` /
`SilkVbrEncoderStereo` (the election driving the SILK-layer rate
control, FEC riding inside the elected sizes). Gated by
`tests/vbr_encode_roundtrip.rs` (rate tracking, parity vs CBR, the
constrained window bound under adversarial bias, silence
banking/repayment, exact frame accounting) and the
`vbr_encode_roundtrip` / `silk_elected_roundtrip` fuzz targets.

**SILK-layer rate control (§5.2.3.8 / §5.2.3.9):**
`ChannelAnalyzer::set_pulse_target` (the quantization-rate knob) +
`SilkEncoderMono/Stereo::encode_packet_elected` (the size election
over cloned trial encodes) on the noise shaping quantizer
(`PulseRateControl` — the λ rate penalty and the `a_syn`
quantized-history shaping feedback; `Wana`-prefiltered targets, the
signal-RMS gain floor). The default (non-elected) encoders are
bit-identical to the pure closed-loop tracker.

**SILK delayed-decision NSQ (§5.2.3.8):**
`silk_nsq_del_dec::quantize_excitation_frame_del_dec` — the
multi-state trellis (dither-diverse states, two candidates per
sample, K-best pruning, winner-elected §4.2.7.7 seed) over per-state
§4.2.7.9 synthesis mirrors; armed per encoder via
`set_nsq_delayed_decision`, elected per frame against the
single-state quantiser on the measured `rd_q23` cost
(`tests/nsq_del_dec_roundtrip.rs`).

**CELT encoder tf analysis (§4.3.4.5):** `celt_tf_analysis` — the
listing's per-band Haar-level L1 sparsity metric (`haar1` /
`l1_metric` with the width bias), the byte-budget λ ladder, and the
Viterbi flip-cost smoothing against the Table 60/62 targets;
`encode_celt_frame` codes the analysed `tf_change` flags
(`tf_select` stays 0, coded only when the tables diverge).

**§2.1.7 loss-optimised LBRR (`set_packet_loss_perc`):** on every
FEC-capable arm (`SilkEncoderMono/Stereo`, `HybridEncoderMono/Stereo`,
their VBR arms) — expected loss ≤10% keeps redundancy on onset
intervals only (an interval whose RMS at least doubles its
predecessor's, or that follows an inactive one; stereo decides on the
mid channel), higher loss protects every active interval with the
LBRR rate ratio ramping from 0.5 to 0.9 at 50%+
(`ChannelAnalyzer::set_lbrr_rate_ratio`); 0 / untouched is
bit-identical legacy FEC (`tests/loss_optimized_fec.rs`).

**Hybrid in-band FEC (`HybridEncoderMono/Stereo::set_fec`):** the
§4.2.5 LBRR re-encode of the previous packet's WB SILK band riding
the shared range coder ahead of the regular SILK frame(s) — stereo
with the §4.2.7.1 weight quintuple on the LBRR mid frame and the
§4.2.5 mid/side interleave — recovered as the 0–8 kHz LP band via
`decode_packet_fec`.

**Complexity ladder (`set_complexity(0..=10)`, every encoder arm):**
one knob over the election machinery — CELT rungs gate the §5.3.1
pre-filter analysis (0..=1 off) and the tapset election (8..=10 on);
SILK rungs pick the §5.2.3.8 state count (1/2/4); Hybrid forwards the
SILK mapping. Untouched defaults are bit-identical to rung 4
(`tests/complexity_ladder.rs`).

**CELT §5.3.1 pitch pre-filter:** `celt_prefilter` — the listing's
pitch estimator (`pitch_downsample` / `pitch_search` /
`remove_doubling`) and the §4.3.7.1 `comb_filter` in the encoder
direction (negated gains, crossfaded transitions), driven by the
listing's decision ladder in `encode_celt_frame` with the
octave / fine-period / 3-bit-gain / tapset parameter coding;
`CeltAnalysis` carries the 1024-sample unfiltered comb lookback via
the two-phase `pre_emphasize` / `finish_frame` API. Hybrid frames
never run it (the decoder's `start == 0` gate). The coded tapset is
an election (`CeltEncoder::set_tapset_election`): per-tapset trial
encodes at the frame's payload size, each decoded through a clone of
a lockstep mirror `OpusDecoder`, best measured SNR committed
(`set_tapset` forces a fixed choice;
`tests/tapset_election_roundtrip.rs`).

## Clean-room sources

The rebuild consults only:

- RFC 6716 — Definition of the Opus Audio Codec, **including its
  Appendix A embedded reference listing** (extracted from the staged
  RFC text itself and hash-verified against the RFC-pinned digest;
  ratified as staged spec material). An instrumented build of the
  listing serves as the decode-exactness oracle.
- RFC 8251 — Updates to the Opus Audio Codec, including the correction
  patches embedded in its text (applied to the oracle and reflected in
  the decoder).
- RFC 7587 — RTP Payload Format for Opus.
- RFC 7845 — Ogg Encapsulation for Opus.
- Black-box invocations of the `opusdec` / `opusenc` binaries (not
  their source) as opaque validators.

No external library source is permitted as a reference under the
workspace clean-room policy.

## License

MIT. See `LICENSE`.
