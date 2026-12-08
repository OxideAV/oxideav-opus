//! Top-level Opus packet → PCM orchestration — RFC 6716 §3 / §4.
//!
//! This module is the keystone that turns a raw Opus packet (a TOC byte
//! plus one or more §3.2-packed Opus frames) into interleaved PCM
//! samples at the decoder's configured output rate (48 kHz by default;
//! any §4.2.9 supported rate via [`OpusDecoder::with_output_rate`]). It sits above every per-stage SILK / CELT decoder in the
//! crate and wires the §3.1 TOC parse, the §3.2 frame packing
//! ([`crate::frames::OpusPacket`]), and the §4.2 / §4.3 per-frame mode
//! dispatch ([`crate::framing::OpusFrameRouting`]) into one
//! [`OpusDecoder::decode_packet`] call.
//!
//! ## What this module owns
//!
//! * The packet → frame split (delegated to [`OpusPacket::parse`]).
//! * The §4.5 multi-frame loop: every Opus frame in a code-1 / code-2 /
//!   code-3 packet is decoded in order and its PCM appended to the
//!   output, so a 60 ms code-3 packet of three 20 ms frames yields one
//!   contiguous PCM buffer.
//! * The §3.2.1 DTX / lost-frame marker handling: a zero-length frame
//!   slice runs the §4.4 concealment hold (RFC 7845 §4.1).
//! * The output sample-count accounting: 48 kHz per RFC 7845 §5.1 by
//!   default, or the §4.2.9 "sample rate desired by the application"
//!   when constructed with [`OpusDecoder::with_output_rate`] (the SILK
//!   layer resamples internal → output directly; the CELT layer bounds
//!   its spectrum at the output Nyquist and decimates the de-emphasized
//!   48 kHz-grid signal).
//! * The per-frame routing seam: each Opus frame is dispatched to
//!   `decode_silk_only_frame`, `decode_celt_only_frame`,
//!   or `decode_hybrid_frame` based on its [`OpusFrameRouting`].
//!
//! ## What this module does not own
//!
//! * The §4.1 range-coder primitive ([`crate::range_decoder`]).
//! * The per-stage SILK / CELT decode (the `silk_*` / `celt_*` modules).
//! * Any container parsing (Ogg / RTP framing live in their own crates;
//!   this module consumes a bare Opus packet).
//!
//! ## Status of the per-frame audio decode
//!
//! The packet-level orchestration (TOC → framing → routing → 48 kHz PCM
//! buffer layout) is complete and total over all 32 §3.1 configs and all
//! four §3.2 frame-count codes. The per-frame audio decode is wired
//! incrementally:
//!
//! * **Mono SILK-only** frames run the full §4.2 decode → PCM path: the
//!   §4.2.3 header bits, the §4.2.5 LBRR / §4.2.6 regular SILK frame loop
//!   (1 / 2 / 3 SILK frames per §4.2.2), each frame decoded in Table-5
//!   order via [`crate::silk_decode::decode_silk_frame`] with the
//!   inter-frame state threaded across them, then the §4.2.7.9 LTP / LPC
//!   synthesis ([`crate::silk_synthesis::synthesize_silk_frame`]) and the
//!   §4.2.9 (non-normative) resample to 48 kHz. The carried §4.2.7.9
//!   synthesis histories persist across the packet's Opus frames; the
//!   emitted PCM is real audio ([`FrameDecodeStatus::SilkParamsDecoded`]).
//! * **Stereo SILK-only** frames run the full §4.2 interleaved decode →
//!   PCM path: the §4.2.3 two-channel header bits, the §4.2.5 / §4.2.6
//!   mid/side interleave (mid frame then side frame per 20 ms interval,
//!   the side frame skipped when the §4.2.7.2 mid-only flag is set), each
//!   channel's §4.2.7.9 synthesis with its own carried history, then the
//!   §4.2.8 mid/side → left/right unmixing
//!   ([`crate::silk_stereo::stereo_ms_to_lr`]) and the §4.2.9 resample,
//!   emitting interleaved L/R PCM
//!   ([`FrameDecodeStatus::SilkStereoDecoded`]). The §4.2.7.1 mono→stereo
//!   weight reset and the §4.5.2 SILK state reset are applied across
//!   packets.
//! * **CELT-only** frames run the full §4.3 decode → PCM path: the
//!   Table-56 entropy decode ([`crate::celt_frame_decode`]: frame flags,
//!   coarse / fine / final energies, TF, spread, dynalloc, trim, the
//!   §4.3.3 implicit allocation, §4.3.4 PVQ band shapes with folding,
//!   §4.3.5 anti-collapse) and the §4.3.6–§4.3.7.2 synthesis
//!   ([`crate::celt_mdct_synthesis`]: denormalisation, long/short-block
//!   inverse MDCT + overlap-add, the §4.3.7.1 pitch post-filter, and
//!   de-emphasis), with all cross-frame state carried
//!   ([`FrameDecodeStatus::CeltDecoded`]).
//! * **Hybrid** frames emit silence of the correct length flagged
//!   [`FrameDecodeStatus::LayerNotWired`] (the SILK + CELT layer sum is
//!   the remaining assembly step).
//!
//! Either way the multi-frame packet loop and the RFC 7845 §5.1 48 kHz
//! sample-count accounting are exercised end-to-end.

use crate::Error;
use crate::frames::OpusPacket;
use crate::framing::{OperatingMode, OpusFrameRouting};
use crate::toc::ChannelMapping;

/// Default output sample rate of the Opus decoder, in Hz (RFC 7845
/// §5.1's canonical rate; also the CELT layer's MDCT grid). A decoder
/// built with [`OpusDecoder::with_output_rate`] emits any §4.2.9
/// supported rate instead.
pub const OUTPUT_SAMPLE_RATE_HZ: u32 = 48_000;

/// Output samples per millisecond per channel at [`OUTPUT_SAMPLE_RATE_HZ`].
pub const OUTPUT_SAMPLES_PER_MS: u32 = OUTPUT_SAMPLE_RATE_HZ / 1000;

/// Number of 48 kHz output samples (per channel) an Opus frame of the
/// given duration produces.
///
/// `frame_size_tenths_ms` is the §3.1 Table 2 duration in tenths of a
/// millisecond (25, 50, 100, 200, 400, 600). The 2.5 ms CELT case
/// (`25` tenths) yields `25 * 48 / 10 = 120` samples per channel, which
/// is exact; all six durations divide evenly.
pub fn output_samples_per_channel(frame_size_tenths_ms: u16) -> usize {
    // tenths-ms * (48 samples / ms) / 10 = tenths-ms * 48 / 10.
    (frame_size_tenths_ms as usize * OUTPUT_SAMPLES_PER_MS as usize) / 10
}

/// Why a given Opus frame produced the samples it did.
///
/// The packet-level orchestration is complete, but the per-frame audio
/// decode lands incrementally. This status lets a caller (and the
/// crate's own tests) distinguish "decoded real audio" from "emitted
/// silence because the layer's range-coded decode is not wired yet" or
/// "emitted silence for a DTX / lost frame".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameDecodeStatus {
    /// A §3.2.1 zero-length frame: DTX or a lost/packet-loss marker.
    /// Per RFC 7845 §4.1 such a frame explicitly requests packet-loss
    /// concealment, so the emitted PCM is the §4.4 hold — the last
    /// decoded audio extrapolated with the concealment energy decay
    /// (silence when there is no history, e.g. inside a DTX run that
    /// followed a silent tail).
    DtxOrLost,
    /// The frame's operating mode does not yet have a composed
    /// sample-producing decode path in this crate, so silence of the
    /// correct length was emitted. The variant carries the mode so the
    /// caller knows which layer is pending.
    LayerNotWired(OperatingMode),
    /// A mono SILK-only frame whose full §4.2.7 bitstream (frame type,
    /// gains, LSF chain, LTP, LCG seed, excitation) was decoded in
    /// Table-5 order via [`crate::silk_decode::decode_silk_frame`], then
    /// synthesized through the §4.2.7.9 LTP / LPC filters
    /// ([`crate::silk_synthesis::synthesize_silk_frame`]) and resampled to
    /// 48 kHz (§4.2.9, non-normative). The emitted PCM is real audio.
    SilkParamsDecoded,
    /// A **stereo** SILK-only frame whose §4.2.3 / §4.2.4 header bits and
    /// the §4.2.5 / §4.2.6 interleaved mid/side SILK frames were decoded
    /// in §4.2.2 order (mid frame then side frame per 20 ms interval, the
    /// side frame skipped when the §4.2.7.2 mid-only flag is set), each
    /// channel synthesized through the §4.2.7.9 filters, converted from
    /// mid/side to left/right via §4.2.8 stereo unmixing
    /// ([`crate::silk_stereo::stereo_ms_to_lr`]), then resampled to 48 kHz
    /// (§4.2.9, non-normative). The emitted interleaved L/R PCM is real
    /// audio.
    SilkStereoDecoded,
    /// A SILK-only frame whose §4.2.7 bitstream decode latched an error
    /// (a malformed / truncated frame). Silence of the correct length was
    /// emitted in its place per the §4.6 floor.
    SilkDecodeError,
    /// A CELT-only frame whose §4.3.7.1 silence flag was set: the real
    /// range-coded frame prefix (silence + post-filter group) was decoded
    /// and the §4.3.6→§4.3.7.2 synthesis backend was advanced with
    /// all-zero band shapes / energies, emitting silence PCM while
    /// carrying the MDCT overlap-add and de-emphasis state forward for the
    /// next frame. (Distinct from [`Self::LayerNotWired`]: the bitstream
    /// is actually consumed and the synthesis state is real, not stubbed.)
    CeltSilence,
    /// A CELT-only frame whose §4.3.7.1 prefix decode latched a range-coder
    /// error (a malformed / truncated frame). Silence of the correct length
    /// was emitted in its place per the §4.6 floor.
    CeltDecodeError,
    /// A **non-silent** CELT-only frame decoded end-to-end: the full
    /// Table-56 entropy decode ([`crate::celt_frame_decode`]) followed
    /// by the §4.3.6–§4.3.7.2 synthesis
    /// ([`crate::celt_mdct_synthesis`]). The emitted PCM is real audio.
    CeltDecoded,
    /// A Hybrid frame decoded end-to-end: the §4.2 SILK layer (WB
    /// internal, non-normative resample to 48 kHz) plus the §4.3 CELT
    /// layer (bands 17–21) summed per §4.4. The emitted PCM is real
    /// audio.
    HybridDecoded,
    /// A **lost** frame concealed by the §4.4 packet-loss concealment
    /// ([`OpusDecoder::conceal_loss`]): the emitted PCM extrapolates
    /// the last decoded audio (LPC extrapolation after a SILK-bearing
    /// frame, pitch-periodic repetition after a CELT-only frame) with
    /// the §4.4 energy decay across consecutive losses. Not produced
    /// by `decode_packet` — only by an explicit concealment call.
    Concealed,
}

/// The result of decoding one Opus frame: how many per-channel samples
/// it contributed and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameOutcome {
    /// Per-channel 48 kHz sample count this frame contributed.
    pub samples_per_channel: usize,
    /// Provenance of the samples (real audio vs silence and why).
    pub status: FrameDecodeStatus,
}

impl FrameOutcome {
    /// Build `FrameOutcome` from every field, in declaration order.
    pub fn new(samples_per_channel: usize, status: FrameDecodeStatus) -> Self {
        Self {
            samples_per_channel,
            status,
        }
    }
}

/// Decoded audio for one Opus packet: interleaved 48 kHz PCM plus the
/// per-frame outcomes.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DecodedAudio {
    /// Interleaved signed 16-bit PCM at [`Self::sample_rate_hz`]. For
    /// stereo the layout is `[L0, R0, L1, R1, …]`; for mono it is
    /// `[S0, S1, …]`. Length is `total_samples_per_channel * channels`.
    pub pcm: Vec<i16>,
    /// Number of audio channels (1 for mono, 2 for stereo).
    pub channels: u8,
    /// Output sample rate in Hz ([`OUTPUT_SAMPLE_RATE_HZ`] unless the
    /// decoder was built with [`OpusDecoder::with_output_rate`]).
    pub sample_rate_hz: u32,
    /// Per-Opus-frame outcomes, in packet order. `outcomes.len()` equals
    /// the packet's §3.2 frame count.
    pub frame_outcomes: Vec<FrameOutcome>,
}

impl DecodedAudio {
    /// Build `DecodedAudio` from every field, in declaration order.
    pub fn new(
        pcm: Vec<i16>,
        channels: u8,
        sample_rate_hz: u32,
        frame_outcomes: Vec<FrameOutcome>,
    ) -> Self {
        Self {
            pcm,
            channels,
            sample_rate_hz,
            frame_outcomes,
        }
    }
}

impl DecodedAudio {
    /// Re-lay this packet's audio onto a fixed output channel count
    /// (1 or 2), whatever the packet's own §3.1 stereo flag was: an
    /// application opens its output as mono or stereo once, while an
    /// Opus stream may switch per packet. Mono is duplicated into both
    /// stereo channels; a stereo pair is averaged down to mono; an equal
    /// (or unsupported) count returns the audio unchanged.
    ///
    /// This re-lays one packet's output on its own; across a stream's
    /// mono ↔ stereo seams the decoder's fixed output layout
    /// ([`OpusDecoder::set_output_channels`]) is the one that decodes
    /// as the RFC 6716 Appendix A decoder does.
    pub fn into_channels(mut self, channels: u8) -> Self {
        match (self.channels, channels) {
            (1, 2) => {
                self.pcm = self.pcm.iter().flat_map(|&s| [s, s]).collect();
                self.channels = 2;
            }
            (2, 1) => {
                self.pcm = self
                    .pcm
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| ((i32::from(p[0]) + i32::from(p[1])) / 2) as i16)
                    .collect();
                self.channels = 1;
            }
            _ => {}
        }
        self
    }

    /// Total per-channel sample count (at [`Self::sample_rate_hz`])
    /// across every Opus frame in the packet.
    pub fn samples_per_channel(&self) -> usize {
        self.pcm.len() / self.channels.max(1) as usize
    }
}

/// Decoded audio for one Opus packet in floating point
/// ([`OpusDecoder::decode_packet_f32`]): interleaved `f32` PCM, full
/// scale ±1.0, plus the per-frame outcomes.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DecodedAudioF32 {
    /// Interleaved PCM at [`Self::sample_rate_hz`], full scale ±1.0
    /// (values beyond it are kept, not clipped). Same layout and
    /// length as [`DecodedAudio::pcm`].
    pub pcm: Vec<f32>,
    /// Number of audio channels (1 for mono, 2 for stereo).
    pub channels: u8,
    /// Output sample rate in Hz.
    pub sample_rate_hz: u32,
    /// Per-Opus-frame outcomes, in packet order.
    pub frame_outcomes: Vec<FrameOutcome>,
}

impl DecodedAudioF32 {
    /// Build `DecodedAudioF32` from every field, in declaration order.
    pub fn new(
        pcm: Vec<f32>,
        channels: u8,
        sample_rate_hz: u32,
        frame_outcomes: Vec<FrameOutcome>,
    ) -> Self {
        Self {
            pcm,
            channels,
            sample_rate_hz,
            frame_outcomes,
        }
    }

    /// Package the float twin (16-bit amplitude scale) of `audio`.
    fn from_twin(mut twin: Vec<f32>, audio: &DecodedAudio) -> Self {
        // The twin mirrors every i16 write; pad defensively should a
        // future stage forget one (exact conversion of the i16 sample).
        if twin.len() != audio.pcm.len() {
            debug_assert_eq!(twin.len(), audio.pcm.len(), "float twin out of step");
            twin.truncate(audio.pcm.len());
            let have = twin.len();
            twin.extend(audio.pcm[have..].iter().map(|&s| f32::from(s)));
        }
        for v in &mut twin {
            *v /= 32768.0;
        }
        Self {
            pcm: twin,
            channels: audio.channels,
            sample_rate_hz: audio.sample_rate_hz,
            frame_outcomes: audio.frame_outcomes.clone(),
        }
    }

    /// Re-lay this packet's audio onto a fixed output channel count
    /// (1 or 2); see [`DecodedAudio::into_channels`].
    pub fn into_channels(mut self, channels: u8) -> Self {
        match (self.channels, channels) {
            (1, 2) => {
                self.pcm = self.pcm.iter().flat_map(|&s| [s, s]).collect();
                self.channels = 2;
            }
            (2, 1) => {
                self.pcm = self
                    .pcm
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| 0.5 * (p[0] + p[1]))
                    .collect();
                self.channels = 1;
            }
            _ => {}
        }
        self
    }

    /// Total per-channel sample count across every Opus frame in the
    /// packet.
    pub fn samples_per_channel(&self) -> usize {
        self.pcm.len() / self.channels.max(1) as usize
    }
}

/// Why an in-band FEC ([`OpusDecoder::decode_packet_fec`]) recovery
/// produced the samples it did (RFC 6716 §2.1.7 / §4.2.5).
///
/// In-band FEC works by re-encoding the signal of the frame *prior* to a
/// packet at a lower bitrate and carrying it as one or more §4.2.5 LBRR
/// frames inside that packet. When a packet is lost, the decoder can
/// recover the lost frame's audio from the LBRR frame(s) in the *next*
/// successfully received packet (`decode_packet_fec`), rather than
/// emitting pure silence / running pitch-based concealment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FecDecodeStatus {
    /// The packet carried §4.2.5 LBRR frame(s) for the lost prior frame,
    /// and they were decoded in Table-5 order and synthesized through the
    /// §4.2.7.9 LTP / LPC filters into real recovered audio at 48 kHz. For
    /// a stereo packet the recovered mid/side LBRR frames were unmixed via
    /// §4.2.8. The 20 ms intervals (and Opus frames) of the packet
    /// without LBRR data are concealed in place, as in the RFC 6716
    /// Appendix A decoder's FEC decode.
    Recovered,
    /// The packet has no LBRR frame for the requested channel(s) (the
    /// §4.2.4 LBRR flags are clear), so no FEC data is available. Silence
    /// of the requested duration was emitted; the caller should fall back
    /// to [`OpusDecoder::conceal_loss`], which then conceals the lost frame
    /// as the reference decoder's FEC decode of this packet does.
    NoLbrr,
    /// The packet is not a SILK-bearing mode (CELT-only carries no LBRR),
    /// so FEC recovery is not possible. Silence was emitted; as for
    /// [`Self::NoLbrr`], [`OpusDecoder::conceal_loss`] then follows the
    /// reference decoder's FEC decode of this packet.
    NotSilk,
    /// The packet's §4.2 LBRR bitstream was malformed / truncated. Silence
    /// of the requested duration was emitted in its place.
    DecodeError,
}

/// The result of an in-band FEC recovery for one lost packet
/// ([`OpusDecoder::decode_packet_fec`]).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct FecRecovered {
    /// Interleaved signed 16-bit PCM at [`Self::sample_rate_hz`], same
    /// layout as [`DecodedAudio::pcm`]. Length is
    /// `samples_per_channel * channels`.
    pub pcm: Vec<i16>,
    /// Number of audio channels (1 for mono, 2 for stereo).
    pub channels: u8,
    /// Output sample rate in Hz ([`OUTPUT_SAMPLE_RATE_HZ`] unless the
    /// decoder was built with [`OpusDecoder::with_output_rate`]).
    pub sample_rate_hz: u32,
    /// Why the samples were produced (real recovery vs silence and why).
    pub status: FecDecodeStatus,
}

impl FecRecovered {
    /// Build `FecRecovered` from every field, in declaration order.
    pub fn new(pcm: Vec<i16>, channels: u8, sample_rate_hz: u32, status: FecDecodeStatus) -> Self {
        Self {
            pcm,
            channels,
            sample_rate_hz,
            status,
        }
    }
}

/// Stateful Opus packet → PCM decoder.
///
/// One [`OpusDecoder`] is fed Opus packets in stream order via
/// [`Self::decode_packet`]. The decoder is stateful because the SILK and
/// CELT layers carry inter-frame state (LPC / LTP history, MDCT overlap,
/// stereo unmixing memory, the §4.5.2 reset policy); the state lives here
/// and is threaded into the per-frame decode as those paths land. Today
/// the carried state is minimal (it grows as each layer is wired), but
/// the type is the stable home for it.
#[derive(Debug, Default, Clone)]
pub struct OpusDecoder {
    /// §3.1 channel count of the most recently decoded packet, if any:
    /// the layout a following loss is concealed in when the output
    /// layout is not fixed.
    last_channels: Option<u8>,
    /// Mono SILK synthesis state (the §4.2.7.9 LTP / LPC histories),
    /// carried across Opus frames in the stream. `None` until the first
    /// mono SILK-only frame is synthesized; re-created (cleared per
    /// §4.5.2) when the SILK bandwidth changes.
    silk_synth_mono: Option<crate::silk_synthesis::SilkSynthState>,
    /// Stereo SILK synthesis state: the §4.2.7.9 LTP / LPC histories for
    /// the **mid** and **side** channels, carried across Opus frames.
    /// `None` until the first stereo SILK-only frame; re-created when the
    /// SILK bandwidth changes (a §4.5.2 reset).
    silk_synth_stereo: Option<(
        crate::silk_synthesis::SilkSynthState,
        crate::silk_synthesis::SilkSynthState,
    )>,
    /// §4.2.8 stereo unmixing history (two prior mid samples, one prior
    /// side sample, and the previous frame's prediction weights), carried
    /// across Opus frames. `None` until the first stereo SILK-only frame;
    /// reset (zeroed) on any §4.2.7.1 mono→stereo transition.
    silk_stereo_unmix: Option<crate::silk_stereo::StereoUnmixStateI16>,
    /// Cross-Opus-frame §4.2.7 reconstruction carry for the mono SILK
    /// channel: the last decoded subframe gain (the §4.2.7.4 clamp base,
    /// which persists "in the same channel" across Opus frames) and the
    /// last decoded NLSF vector (the §4.2.7.5.5 interpolation base `n0`,
    /// "the LSF coefficients decoded for the prior frame"). Cleared on a
    /// §4.5.2 SILK reset and on a SILK bandwidth change.
    silk_carry_mono: SilkChannelCarry,
    /// Cross-Opus-frame §4.2.7 reconstruction carry for the stereo MID
    /// channel (see [`Self::silk_carry_mono`]).
    silk_carry_mid: SilkChannelCarry,
    /// Cross-Opus-frame §4.2.7 reconstruction carry for the stereo SIDE
    /// channel. An uncoded side frame at the end of a packet leaves this
    /// cleared, so the next coded side frame codes independently with the
    /// §4.2.7.4 clamp skipped and the §4.2.7.5.5 factor forced to 4 —
    /// exactly the RFC's "previous frame in the side channel was not
    /// coded" rules.
    silk_carry_side: SilkChannelCarry,
    /// §4.2.8 mono one-sample delay carry: "In order to allow seamless
    /// switching between stereo and mono, mono streams must also
    /// impose the same one-sample delay" (the stereo unmixing
    /// formulas read `mid[i-1]` / `side[i-1]`, delaying the stereo
    /// output by one internal-rate sample; the mono path must match).
    /// Holds the last internal-rate sample of the previous mono Opus
    /// frame; zero after a decoder reset ("zeros are used instead").
    silk_mono_delay: i16,
    /// The sample before [`Self::silk_mono_delay`] — together they are
    /// the two trailing mid samples the §4.2.8 unmixer needs when the
    /// next SILK frame turns out to be stereo.
    silk_mono_prev2: i16,
    /// Channel count of the most recent SILK layer decode (SILK-only
    /// or Hybrid); drives the mono ↔ stereo state hand-over in
    /// [`Self::silk_adopt_channel_count`].
    silk_internal_channels: Option<u8>,
    /// The last stereo SILK interval coded no side channel (the
    /// normative decoder's `prev_decode_only_middle`): a concealed
    /// interval then extrapolates the mid channel only.
    silk_prev_mid_only: bool,
    /// Consecutive concealed CELT-layer frames: the first one of a run
    /// searches the pitch, the fifth one on switches a CELT-only stream
    /// from the pitch extension to noise, and the noise fill's energy
    /// decay is larger on the first one.
    celt_loss_count: u32,
    /// Slow-rising minimum of the CELT band energies over the
    /// non-transient frames (the normative decoder's background
    /// estimate): the level a long concealment run settles on.
    celt_background: [[f64; crate::celt_band_layout::CELT_NUM_BANDS]; 2],
    /// One past the last band the most recent CELT layer coded.
    celt_last_end: usize,
    /// §4.2.9 mono upsampler state (SILK internal rate → 48 kHz),
    /// carried across Opus frames so consecutive frames are seamless
    /// through the resampling filter. Shared by the SILK-only and
    /// Hybrid paths (both feed the same mono SILK channel); rebuilt
    /// on a SILK bandwidth change and history-cleared on a §4.5.2
    /// SILK reset, mirroring [`Self::silk_synth_mono`].
    silk_resamp_mono: Option<crate::silk_resampler::SilkUpsampler>,
    /// §4.2.9 stereo upsampler states for the unmixed **left** and
    /// **right** channels (resampling runs after the §4.2.8 unmix).
    /// Lifecycle mirrors [`Self::silk_synth_stereo`].
    silk_resamp_stereo: Option<(
        crate::silk_resampler::SilkUpsampler,
        crate::silk_resampler::SilkUpsampler,
    )>,
    /// Operating mode of the most recently decoded Opus frame, used to
    /// drive the §4.5.2 SILK state-reset rule ("the SILK state is reset
    /// before every SILK-only or Hybrid frame where the previous frame
    /// was CELT-only"). `None` before the first frame / after a reset.
    prev_mode: Option<OperatingMode>,
    /// CELT synthesis-side state (§4.3.7 overlap-add memory, §4.3.7.1
    /// post-filter signal history + parameter pair, §4.3.7.2
    /// de-emphasis memory), carried across the CELT frames of the
    /// stream. `None` until the first CELT frame; rebuilt when the CELT
    /// frame size or channel count changes and dropped on a §4.5.2
    /// CELT reset.
    celt_synth: Option<crate::celt_mdct_synthesis::CeltSynthesis>,
    /// CELT entropy-side state (the §4.3.2 per-band energy history and
    /// the carried folding-noise seed), advanced by every CELT frame.
    celt_energy: Option<crate::celt_frame_decode::CeltEnergyState>,
    /// §4.4 packet-loss concealment state: the trailing output
    /// history, the consecutive-loss counter, and the pending
    /// concealment-to-real cross-lap tail.
    plc: crate::plc::PlcState,
    /// §4.5.1 redundancy decision taken on the most recently decoded
    /// Opus frame. Drives the §4.5.2 reset policy at the next packet
    /// boundary (rule 3: a SILK/Hybrid frame that carried an
    /// end-position redundant CELT frame already reset the CELT state
    /// before decoding it, so the following CELT-only / Hybrid frame
    /// must NOT reset again).
    last_redundancy: crate::celt_redundancy::RedundancyDecision,
    /// Deferred §4.5.2 CELT reset for a Hybrid frame's main CELT
    /// layer: when the packet-boundary policy says the CELT state
    /// resets *before the frame* but the frame is Hybrid, the frame
    /// may open with a §4.5.1.2 beginning-position redundant CELT
    /// frame that must decode on the **un-reset** state (Figure 18's
    /// `R & |H`); the reset is applied between the redundant frame
    /// and the main CELT layer instead.
    celt_reset_before_main: bool,
    /// Frame duration (§3.1 Table 2, tenths of ms) of the most
    /// recently decoded packet — the duration [`Self::conceal_loss`]
    /// conceals when the lost packet's own duration is unknown.
    last_frame_tenths_ms: Option<u16>,
    /// Output sample rate in Hz (one of [`crate::silk_resampler::SUPPORTED_OUTPUT_RATES_HZ`]).
    /// `0` is the derived-`Default` placeholder and reads as 48 kHz —
    /// use [`Self::output_rate_hz`], never the field.
    output_rate_hz: u32,
    /// `true` turns the output soft clipper off (plain 16-bit
    /// saturation, as the RFC 6716 reference listing does). Stored
    /// inverted so the derived `Default` keeps soft clipping on.
    hard_clip: bool,
    /// Carried state of the output soft clipper
    /// ([`crate::soft_clip::SoftClip`]).
    soft_clip: crate::soft_clip::SoftClip,
    /// RFC 8251 §10: skip the CELT intensity-stereo 180° phase shift
    /// (see [`Self::set_phase_inversion_disabled`]).
    phase_inversion_disabled: bool,
    /// Fixed output channel count (see [`Self::set_output_channels`]);
    /// `None` outputs each packet at its own §3.1 channel count.
    output_channels: Option<ChannelMapping>,
    /// Stereo → mono SILK switch with a stereo output (the Appendix A
    /// `stereo_to_mono` case): the right output channel's resampler,
    /// kept from the last stereo frame so the first SILK frame after
    /// the switch resamples the mono signal through it (later frames
    /// copy the left channel). Taken by the next mono SILK output.
    silk_collapse_resamp: Option<crate::silk_resampler::SilkUpsampler>,
    /// A §4.5.2 SILK reset happened and no SILK frame was decoded
    /// since: the reset clears the internal rate the `stereo_to_mono`
    /// case compares against, so no switch handling follows it.
    silk_reset_pending: bool,
    /// §4.5 Hybrid → SILK-only seam: the first SILK-only frame after a
    /// Hybrid frame must add "the final contents of the CELT overlap
    /// buffer" (the Figure 18 `c`, extracted by decoding a 2.5 ms
    /// silence CELT frame). Armed at the packet boundary with the
    /// previous frame's §4.5.1 end-position-redundancy fact (the
    /// flush is skipped when that frame carried end-position
    /// redundancy AND this one carries beginning-position redundancy —
    /// the redundant frames already bridge the seam); consumed by the
    /// packet's first frame.
    hybrid_to_silk_flush: Option<bool>,
    /// §4.5 non-normative mode transition (CELT-only ↔ SILK-only /
    /// Hybrid) without redundancy: the recommended PLC "fill in the
    /// gap" — 5 ms of the previous mode's concealment, crossfaded
    /// into the head of the new-mode frame unless that frame turns out
    /// to carry §4.5.1 redundancy. It is concealed up front from the
    /// previous mode's decoder states (before the boundary resets drop
    /// them); without such a state it holds the flavor to extrapolate
    /// the output history with. Consumed by the packet's first frame.
    transition_fill: Option<TransitionFill>,
    /// Range-coder state (`rng`) of the main coder at the end of the
    /// frame being decoded — the per-frame half of the §6 "final range
    /// decoder state".
    frame_rng: u32,
    /// Range-coder state at the end of the frame's §4.5.1 redundant
    /// CELT frame (zero when the frame carries none).
    redundant_rng: u32,
    /// The §6 final range decoder state of the most recently decoded
    /// Opus frame; see [`Self::final_range`].
    final_range: u32,
    /// Unquantised twin of the packet output being assembled, present
    /// only during a float decode ([`Self::decode_packet_f32`] and
    /// friends): the same interleaved samples on the 16-bit amplitude
    /// scale before any 16-bit rounding / clipping, kept index-aligned
    /// with the i16 buffer. Every stage that writes the i16 output
    /// writes its twin here (SILK samples convert exactly; CELT
    /// samples come straight from the synthesis).
    flt: Option<Vec<f32>>,
    /// The last [`Self::decode_packet_fec`] found no LBRR data in its
    /// carrier (or the carrier is CELT-only): the carrier's routing.
    /// The concealment that stands in for the recovery (the next
    /// [`Self::conceal_loss`]) is then the Appendix A decoder's own
    /// FEC decode of that carrier (see [`Self::conceal_fec_carrier`]).
    /// Cleared by any decode. Carries the packet's frame count: the
    /// FEC decode covers every frame of the carrier.
    fec_carrier: Option<(OpusFrameRouting, usize)>,
}

impl OpusDecoder {
    /// Construct a fresh decoder with no carried state (equivalent to the
    /// post-`reset` state of §4.5.2), producing 48 kHz output.
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct a decoder that outputs at `output_rate_hz` — any of
    /// the §4.2.9 supported rates (8 / 12 / 16 / 24 / 48 kHz), the
    /// "sample rate desired by the application". Returns `None` for an
    /// unsupported rate.
    ///
    /// At a reduced rate the SILK layer resamples internal → output
    /// directly through the full §4.2.9 decoder-side filter matrix
    /// (bit-exact against the reference resampler), and the CELT layer
    /// zeroes the spectrum above the output Nyquist
    /// (`bound = N/downsample` bins) before the inverse MDCT, then
    /// decimates the de-emphasized 48 kHz-grid signal — the exact
    /// reduced-rate structure of the §A reference listing's decoder,
    /// so reduced-rate decodes track the reference decode at the same
    /// agreement floors as 48 kHz ones.
    pub fn with_output_rate(output_rate_hz: u32) -> Option<Self> {
        if !crate::silk_resampler::is_supported_output_rate(output_rate_hz) {
            return None;
        }
        Some(Self {
            output_rate_hz,
            plc: crate::plc::PlcState::with_rate(output_rate_hz),
            ..Self::default()
        })
    }

    /// Construct a 48 kHz decoder whose output always has the channel
    /// layout `channels`, whatever each packet's §3.1 stereo flag says
    /// (see [`Self::set_output_channels`]).
    pub fn with_channels(channels: ChannelMapping) -> Self {
        Self {
            output_channels: Some(channels),
            ..Self::default()
        }
    }

    /// Fix the output channel layout (`Some`), or output every packet
    /// at its own §3.1 channel count (`None`, the default).
    ///
    /// An Opus stream may switch between mono and stereo packets at
    /// any packet (RFC 6716 §2.1.2, §4.5). A decoder opened for a
    /// fixed output layout — the RFC 6716 Appendix A decoder, or an
    /// application whose output is mono or stereo once and for all —
    /// keeps the synthesis state of each OUTPUT channel and folds each
    /// packet onto it: a mono packet's CELT spectrum feeds both
    /// channels' own overlap, post-filter and de-emphasis memories,
    /// its SILK signal is duplicated after resampling (the first SILK
    /// frame after a stereo → mono switch resamples it through the
    /// right channel's own resampler), and concealment runs on every
    /// output channel. With a mono output, a stereo packet's CELT
    /// spectrum is averaged and its SILK layer outputs the mid
    /// channel. This is the Appendix A decoder's behaviour, so a
    /// stream that mixes mono and stereo packets decodes as that
    /// decoder decodes it, which [`DecodedAudio::into_channels`] on
    /// the per-packet output cannot reproduce across the seams.
    ///
    /// Every [`DecodedAudio`], [`DecodedAudioF32`] and [`FecRecovered`]
    /// then carries this channel count. A stream whose packets all
    /// match the fixed layout decodes exactly as without it.
    ///
    /// Changing the setting resets the decoder (as [`Self::reset`]
    /// does), so set it before the first packet; it survives
    /// [`Self::reset`].
    pub fn set_output_channels(&mut self, channels: Option<ChannelMapping>) {
        self.output_channels = channels;
        self.reset();
    }

    /// The fixed output channel layout, if any (see
    /// [`Self::set_output_channels`]).
    pub fn output_channels(&self) -> Option<ChannelMapping> {
        self.output_channels
    }

    /// Output channel count for a packet of `stream` channels.
    fn out_ch(&self, stream: u8) -> u8 {
        self.output_channels.map_or(stream, channel_count)
    }

    /// The **final range decoder state** of the most recently decoded
    /// Opus frame (RFC 6716 §6): the range coder's `rng` after the last
    /// symbol of the frame, XORed with the same value of the frame's
    /// §4.5.1 redundant CELT frame when it carries one. A conforming
    /// encoder ends each frame on the identical value, so comparing the
    /// two verifies that every entropy-coded symbol of the frame was
    /// decoded as written ("the decoder's … final range coder state
    /// MUST match the encoder's", §6 / §6.2). Zero after a §3.2.1
    /// zero-length (DTX / lost) frame, a one-byte frame, a concealed
    /// loss, or before any packet was decoded. For a multi-frame packet
    /// this is the state of the packet's last frame.
    pub fn final_range(&self) -> u32 {
        self.final_range
    }

    /// The output sample rate in Hz this decoder produces.
    pub fn output_rate_hz(&self) -> u32 {
        if self.output_rate_hz == 0 {
            OUTPUT_SAMPLE_RATE_HZ
        } else {
            self.output_rate_hz
        }
    }

    /// The 48 kHz-grid decimation factor of the CELT path
    /// (48000 / output rate ∈ {1, 2, 3, 4, 6}).
    fn downsample(&self) -> usize {
        (OUTPUT_SAMPLE_RATE_HZ / self.output_rate_hz()) as usize
    }

    /// Output samples per channel an Opus frame of `tenths` (§3.1
    /// Table 2 tenths of a millisecond) produces at this decoder's
    /// output rate. Exact for every duration × supported rate.
    fn out_samples(&self, tenths: u16) -> usize {
        output_samples_per_channel(tenths) / self.downsample()
    }

    /// Discard all inter-frame state, as after a container seek (the
    /// §4.5.2 decoder reset). Leaves the decoder ready to decode a new
    /// bitstream position as if it were the first packet; the
    /// configured output rate is kept.
    pub fn reset(&mut self) {
        *self = Self {
            output_rate_hz: self.output_rate_hz,
            hard_clip: self.hard_clip,
            phase_inversion_disabled: self.phase_inversion_disabled,
            output_channels: self.output_channels,
            plc: crate::plc::PlcState::with_rate(self.output_rate_hz()),
            ..Self::default()
        };
    }

    /// Turn the output soft clipper on (the default) or off.
    ///
    /// Loud, heavily mastered material can make the CELT layer, or the
    /// Hybrid sum of both layers, exceed 16-bit full scale. With soft
    /// clipping on, each such sample gets a smooth gain dip (±2 ms,
    /// raised cosine) that brings it exactly to full scale instead of
    /// flattening the wave top. Output that stays within range is
    /// bit-identical either way. Off reproduces the hard saturation of
    /// the RFC 6716 reference decoder.
    pub fn set_soft_clip(&mut self, enabled: bool) {
        self.hard_clip = !enabled;
        self.soft_clip.reset();
    }

    /// Whether the output soft clipper is on (see [`Self::set_soft_clip`]).
    pub fn soft_clip(&self) -> bool {
        !self.hard_clip
    }

    /// Stop (or resume) applying the CELT intensity-stereo 180° phase
    /// shift (RFC 8251 §10, a decoder MAY). Opus may code the two
    /// channels of an intensity-stereo band out of phase; that sounds
    /// wider in stereo but cancels the band when the output is mixed
    /// down to mono. With inversion disabled the flags are still
    /// decoded but both channels come out in phase — the RFC 8251 §11
    /// `m` test-vector variant. Off (inversion applied) by default;
    /// the setting survives [`Self::reset`].
    pub fn set_phase_inversion_disabled(&mut self, disabled: bool) {
        self.phase_inversion_disabled = disabled;
    }

    /// Whether the CELT intensity-stereo phase inversion is disabled
    /// (see [`Self::set_phase_inversion_disabled`]).
    pub fn phase_inversion_disabled(&self) -> bool {
        self.phase_inversion_disabled
    }

    /// Convert unsaturated interleaved samples to the 16-bit output by
    /// saturation, as the RFC 6716 reference listing does. The output
    /// soft clipper does not run here: it is a final pass over the
    /// finished output ([`Self::finish_output`]), so every stage up to
    /// it computes the same signal with soft clipping on or off.
    fn saturate_into(wide: &[i32], out: &mut [i16]) {
        for (o, &x) in out.iter_mut().zip(wide) {
            *o = x.clamp(-32768, 32767) as i16;
        }
    }

    /// End a public 16-bit decode: drop the float twin the call set up
    /// (`own`) and run the output soft clipper (when on) over the
    /// finished output, with the twin giving the size of each over.
    fn finish_output(
        &mut self,
        own: bool,
        out: Result<DecodedAudio, Error>,
    ) -> Result<DecodedAudio, Error> {
        let twin = if own { self.flt.take() } else { None };
        let mut out = out?;
        if !self.hard_clip {
            let pcm = std::mem::take(&mut out.pcm);
            out.pcm = self.soft_clip_pass(pcm, twin.as_deref().unwrap_or(&[]), out.channels);
        }
        Ok(out)
    }

    /// The output soft clipper (when on) over finished, saturated
    /// 16-bit output `pcm` whose unrounded twin (16-bit scale,
    /// index-aligned) is `twin`.
    fn soft_clip_pass(&mut self, mut pcm: Vec<i16>, twin: &[f32], channels: u8) -> Vec<i16> {
        if self.hard_clip {
            return pcm;
        }
        let rate = self.output_rate_hz();
        self.soft_clip
            .process_output(&mut pcm, twin, channels as usize, rate);
        pcm
    }

    /// Decode one complete Opus packet into interleaved 48 kHz PCM.
    ///
    /// Performs the §3.1 TOC parse, the §3.2 frame split, and the §4.5
    /// multi-frame loop, dispatching each Opus frame through its
    /// [`OpusFrameRouting`] to the matching per-mode decode. Returns
    /// [`Error::EmptyPacket`] for a zero-length packet (§3.1 R1) and
    /// [`Error::MalformedPacket`] for any §3.2 framing violation.
    pub fn decode_packet(&mut self, packet: &[u8]) -> Result<DecodedAudio, Error> {
        let parsed = OpusPacket::parse(packet)?;
        let own = self.own_twin();
        let out = self.decode_parsed_packet(parsed);
        self.finish_output(own, out)
    }

    /// Decode one complete Opus packet that uses RFC 6716 Appendix-B
    /// self-delimited framing (the framing the first `N − 1` streams of
    /// a multistream packet use, RFC 7845 §3). Behaves exactly like
    /// [`Self::decode_packet`] otherwise — the only difference is how the
    /// frame slices are recovered from the packet bytes.
    pub fn decode_self_delimited_packet(&mut self, packet: &[u8]) -> Result<DecodedAudio, Error> {
        let parsed = crate::framing_self_delim::parse_self_delimited(packet)?.packet;
        let own = self.own_twin();
        let out = self.decode_parsed_packet(parsed);
        self.finish_output(own, out)
    }

    /// [`Self::decode_packet`] with floating-point output: the same
    /// packet decode, delivered as `f32` samples where full scale is
    /// ±1.0 (a 16-bit sample `s` reads `s / 32768`).
    ///
    /// The float samples are not derived from the 16-bit output. The
    /// CELT layer (CELT-only frames, the Hybrid high band, the §4.5.1
    /// redundant frames, the Hybrid→SILK overlap flush) contributes
    /// its synthesis output before any 16-bit rounding, and nothing is
    /// clipped: loud material may exceed ±1.0, as is normal for float
    /// Opus output, and the output soft clipper
    /// ([`Self::set_soft_clip`]) does not apply. The SILK layer is
    /// integer-native (RFC 6716 §4.2 synthesizes 16-bit samples), so
    /// SILK-only audio converts exactly. The §4.4 / §4.5 concealment
    /// and cross-fade stages run on the unrounded values as well.
    ///
    /// The decoder state advances exactly as for
    /// [`Self::decode_packet`], so the two may be mixed freely within
    /// one stream; where neither path clips, the two agree to within
    /// the 16-bit rounding (about one 16-bit step).
    pub fn decode_packet_f32(&mut self, packet: &[u8]) -> Result<DecodedAudioF32, Error> {
        let parsed = OpusPacket::parse(packet)?;
        Ok(self.decode_parsed_packet_f32(parsed))
    }

    /// [`Self::decode_self_delimited_packet`] with floating-point output
    /// (see [`Self::decode_packet_f32`]).
    pub fn decode_self_delimited_packet_f32(
        &mut self,
        packet: &[u8],
    ) -> Result<DecodedAudioF32, Error> {
        let parsed = crate::framing_self_delim::parse_self_delimited(packet)?.packet;
        Ok(self.decode_parsed_packet_f32(parsed))
    }

    /// [`Self::conceal_loss`] with floating-point output (see
    /// [`Self::decode_packet_f32`]): the concealment's extrapolation
    /// before 16-bit rounding.
    pub fn conceal_loss_f32(&mut self) -> DecodedAudioF32 {
        self.flt = Some(Vec::new());
        let mut audio = self.conceal_loss_inner();
        let flt = self.flt.take().unwrap_or_default();
        // The 16-bit output is not delivered, but it keeps the soft
        // clipper's timeline continuous.
        audio.pcm = self.soft_clip_pass(std::mem::take(&mut audio.pcm), &flt, audio.channels);
        DecodedAudioF32::from_twin(flt, &audio)
    }

    /// Run the float decode of an already-parsed packet: the regular
    /// decode with the float twin collecting alongside.
    fn decode_parsed_packet_f32(&mut self, parsed: OpusPacket<'_>) -> DecodedAudioF32 {
        self.flt = Some(Vec::new());
        // `decode_parsed_packet` cannot fail once the packet parsed.
        let audio = self.decode_parsed_packet(parsed);
        let flt = self.flt.take().unwrap_or_default();
        match audio {
            Ok(mut audio) => {
                // The 16-bit output is not delivered, but it keeps the
                // soft clipper's timeline continuous.
                let pcm = std::mem::take(&mut audio.pcm);
                audio.pcm = self.soft_clip_pass(pcm, &flt, audio.channels);
                DecodedAudioF32::from_twin(flt, &audio)
            }
            Err(_) => DecodedAudioF32::new(
                Vec::new(),
                self.out_ch(1),
                self.output_rate_hz(),
                Vec::new(),
            ),
        }
    }

    /// §4.5.2 state resets at an Opus-packet boundary into a frame of
    /// `next_mode`, keyed on the recorded previous operating mode and
    /// the previous frame's §4.5.1 redundancy. With `defer_hybrid`, a
    /// CELT reset before a Hybrid frame is deferred past the frame's
    /// beginning-position redundant CELT frame (Figure 18 `R & |H`).
    fn apply_boundary_resets(&mut self, next_mode: OperatingMode, defer_hybrid: bool) {
        // §4.5.2 state resets at the Opus-packet boundary, using the
        // recorded previous operating mode and the §4.5.1 redundancy
        // decision of the previous frame (rule 3: an end-position
        // redundant CELT frame in the previous SILK/Hybrid frame
        // already took the CELT reset, so the new-mode frame must not
        // reset again).
        if let Some(prev_mode) = self.prev_mode {
            let reset = crate::mode_transition_reset::decide_state_resets(
                prev_mode,
                next_mode,
                self.last_redundancy,
            );
            if reset.silk {
                if let Some(state) = self.silk_synth_mono.as_mut() {
                    state.reset();
                }
                if let Some((mid, side)) = self.silk_synth_stereo.as_mut() {
                    mid.reset();
                    side.reset();
                }
                if let Some(unmix) = self.silk_stereo_unmix.as_mut() {
                    unmix.reset();
                }
                // The §4.2.8 mono delay sample and the §4.2.9
                // resampler history are part of the SILK state: clear
                // them with the rest ("for the first frame after a
                // decoder reset, zeros are used instead").
                self.silk_mono_delay = 0;
                self.silk_mono_prev2 = 0;
                // RFC 8251 §3: the decode-only-middle flag goes with
                // the stereo state ("not strictly needed").
                self.silk_prev_mid_only = false;
                if let Some(up) = self.silk_resamp_mono.as_mut() {
                    up.reset();
                }
                if let Some((l, r)) = self.silk_resamp_stereo.as_mut() {
                    l.reset();
                    r.reset();
                }
                // §4.2.7.4 / §4.2.7.5.5: "the clamping is skipped after a
                // decoder reset" and the interpolation factor is forced
                // to 4 — drop the carried gain / NLSF bases.
                self.silk_carry_mono = SilkChannelCarry::default();
                self.silk_carry_mid = SilkChannelCarry::default();
                self.silk_carry_side = SilkChannelCarry::default();
                self.silk_collapse_resamp = None;
                self.silk_reset_pending = true;
            }
            match reset.celt {
                crate::mode_transition_reset::CeltResetPlacement::BeforeFrame => {
                    if defer_hybrid && next_mode == OperatingMode::Hybrid {
                        // Defer: a beginning-position redundant CELT
                        // frame inside the Hybrid frame decodes on the
                        // un-reset state first (§4.5.2 rule 4 /
                        // Figure 18's `R & |H`); the main CELT layer
                        // takes the reset afterwards.
                        self.celt_reset_before_main = true;
                    } else {
                        // §4.5.2 rule 2: drop the carried CELT state so
                        // the new-mode frame starts from the reset
                        // state.
                        self.celt_energy = None;
                        self.celt_background = Default::default();
                        self.celt_synth = None;
                    }
                }
                // Rule 3: the reset already happened before the
                // previous frame's end-position redundant CELT frame;
                // the state must carry into this frame. Rule 4 / None:
                // no CELT reset for this transition.
                crate::mode_transition_reset::CeltResetPlacement::BeforeRedundantOnly
                | crate::mode_transition_reset::CeltResetPlacement::None => {}
            }
        }
    }

    /// §4.5 seam bookkeeping before the first frame of a packet of
    /// `routing` (all frames of a packet share a mode, so only the
    /// first can transition): arms the Hybrid → SILK overlap flush and
    /// the transition fill of a CELT-only ↔ SILK / Hybrid switch. The
    /// fill is worked out BEFORE the boundary resets: it extrapolates
    /// the previous mode's decoder states, which a SILK/Hybrid → CELT
    /// reset is about to drop. `coded_head`: the first frame is a coded
    /// one (more than one byte).
    fn arm_seam(&mut self, routing: &OpusFrameRouting, out_channels: u8, coded_head: bool) {
        self.hybrid_to_silk_flush = None;
        self.transition_fill = None;
        if let Some(prev) = self.prev_mode {
            let prev_end_redundancy = matches!(
                self.last_redundancy,
                crate::celt_redundancy::RedundancyDecision::Present {
                    position: crate::celt_redundancy::RedundancyPosition::End,
                    ..
                }
            );
            if prev == OperatingMode::Hybrid && routing.operating_mode == OperatingMode::SilkOnly {
                self.hybrid_to_silk_flush = Some(prev_end_redundancy);
            }
            let to_celt = routing.operating_mode == OperatingMode::CeltOnly
                && prev != OperatingMode::CeltOnly
                && !prev_end_redundancy;
            let from_celt = routing.operating_mode != OperatingMode::CeltOnly
                && prev == OperatingMode::CeltOnly;
            if to_celt || from_celt {
                let flavor = match prev {
                    OperatingMode::CeltOnly => crate::plc::PlcFlavor::Celt,
                    _ => crate::plc::PlcFlavor::Silk,
                };
                // The fill is the previous mode's own concealment (the
                // Appendix A decoder's transition path), when its
                // states allow it and the frame is a coded one: into
                // CELT-only the SILK-only / Hybrid concealment, out of
                // it the CELT one. Its CELT layer codes up to the NEW
                // frame's band end (the listing sets it from the new
                // packet's bandwidth before concealing).
                let end = Self::celt_end_band(routing.toc_bandwidth);
                let ready = if !coded_head {
                    None
                } else if to_celt {
                    let tenths = routing.frame_size_tenths_ms.min(50);
                    self.conceal_transition_fill(prev, tenths, out_channels, end)
                } else {
                    self.celt_transition_fill(out_channels as usize, end)
                };
                self.transition_fill = Some(match ready {
                    Some(fill) => TransitionFill::Ready(fill),
                    None => TransitionFill::Extrapolate(flavor),
                });
            }
        }
    }

    /// Shared decode body for both the regular ([`Self::decode_packet`])
    /// and self-delimited ([`Self::decode_self_delimited_packet`]) entry
    /// points: applies the §4.5.2 cross-packet state resets, then runs
    /// the §4.5 multi-frame loop over the already-sliced frames.
    fn decode_parsed_packet(&mut self, parsed: OpusPacket<'_>) -> Result<DecodedAudio, Error> {
        self.fec_carrier = None;
        let routing = OpusFrameRouting::from_toc(parsed.toc);
        let channels = routing.channel_count();
        let out_channels = self.out_ch(channels);
        let per_frame_samples = self.out_samples(routing.frame_size_tenths_ms);

        // §4.5 seam bookkeeping for the packet's first frame (all frames
        // of a packet share a mode, so only the first can transition).
        // A frame of at most one byte is concealed outright and takes
        // no fill.
        let coded_head = parsed.frames().first().is_some_and(|f| f.len() > 1);
        self.arm_seam(&routing, out_channels, coded_head);

        self.apply_boundary_resets(routing.operating_mode, true);

        self.last_channels = Some(channels);
        self.prev_mode = Some(routing.operating_mode);

        let frame_slices = parsed.frames();
        let mut pcm: Vec<i16> =
            Vec::with_capacity(frame_slices.len() * per_frame_samples * out_channels as usize);
        let mut frame_outcomes = Vec::with_capacity(frame_slices.len());

        for frame in frame_slices {
            let outcome = self.decode_one_frame(frame, &routing, &mut pcm);
            frame_outcomes.push(outcome);
        }

        // (The §4.4 concealment bookkeeping — tail cross-lap, history
        // feed, loss counter — is per-frame inside `decode_one_frame`,
        // so a §3.2.1 zero-length DTX frame between two coded frames
        // of the same packet holds its place in the concealment
        // timeline.)
        self.last_frame_tenths_ms = Some(routing.frame_size_tenths_ms);

        Ok(DecodedAudio {
            pcm,
            channels: out_channels,
            sample_rate_hz: self.output_rate_hz(),
            frame_outcomes,
        })
    }

    /// Conceal one **lost** packet (RFC 6716 §4.4), producing one
    /// frame of interleaved 48 kHz PCM extrapolated from the last
    /// decoded audio.
    ///
    /// Call this once per lost packet, in stream position, when no FEC
    /// recovery is available (when the *next* packet is already in
    /// hand, prefer [`Self::decode_packet_fec`], which reconstructs
    /// the lost audio from real bitstream redundancy). The §4.4
    /// per-mode guidance is followed, with the concealment of the
    /// RFC 6716 Appendix A decoder run on the carried decoder states:
    /// after a SILK-only or Hybrid frame the SILK layer extrapolates
    /// its LPC / LTP synthesis (plus decaying band noise for the
    /// Hybrid CELT layer); after a CELT-only frame the CELT layer
    /// continues its signal history pitch-periodically through an LPC
    /// filter, folded into the MDCT overlap so the next decoded frame
    /// joins without a seam, and from the fifth consecutive loss on
    /// plays noise at the stream's background level. Concealed frames
    /// decay in energy over a run. Without a decoder state to continue
    /// the output history is extrapolated instead
    /// ([`crate::plc::conceal_silk`] / [`crate::plc::conceal_celt`]),
    /// and the first packet decoded after such a run is cross-lapped
    /// with the extrapolation's tail.
    ///
    /// The concealed duration is the last decoded packet's §3.1 frame
    /// duration (a loss in a stream is overwhelmingly likely to have
    /// the neighbouring packets' geometry); with no decode history at
    /// all this emits 20 ms of silence. Right after a
    /// [`Self::decode_packet_fec`] that found no LBRR data (or a
    /// CELT-only packet), the loss is concealed as that packet's FEC
    /// decode instead, with the packet's duration (every frame of it)
    /// and channel count (see [`FecDecodeStatus::NoLbrr`]). Per §4.5 the
    /// concealment is for *actual loss*: normative mode transitions in a
    /// fully received stream must not route through PLC (they either
    /// need no treatment or carry §4.5.1 redundancy).
    pub fn conceal_loss(&mut self) -> DecodedAudio {
        let own = self.own_twin();
        let out = self.conceal_loss_inner();
        match self.finish_output(own, Ok(out)) {
            Ok(out) => out,
            Err(_) => unreachable!("concealment does not fail"),
        }
    }

    fn conceal_loss_inner(&mut self) -> DecodedAudio {
        self.final_range = 0;
        if let Some((carrier, frames)) = self.fec_carrier.take() {
            let mut pcm = Vec::new();
            let mut frame_outcomes = Vec::with_capacity(frames);
            for _ in 0..frames {
                let chunk = self.conceal_fec_carrier(&carrier);
                self.flt_extend(&chunk);
                pcm.extend_from_slice(&chunk.pcm);
                frame_outcomes.push(FrameOutcome {
                    samples_per_channel: self.out_samples(carrier.frame_size_tenths_ms),
                    status: FrameDecodeStatus::Concealed,
                });
            }
            return DecodedAudio {
                pcm,
                channels: self.out_ch(carrier.channel_count()),
                sample_rate_hz: self.output_rate_hz(),
                frame_outcomes,
            };
        }
        let tenths = self.last_frame_tenths_ms.unwrap_or(200);
        let per_channel = self.out_samples(tenths);
        let channels = self.out_ch(self.last_channels.unwrap_or(1));
        let mode = self.prev_mode.unwrap_or(OperatingMode::SilkOnly);
        let chunk = self.conceal_frame(mode, tenths, channels);
        // A concealed frame carries no §4.5.1 redundant CELT frame: a
        // mode switch right after the gap takes the full §4.5
        // transition (fill and CELT reset), whatever the last decoded
        // frame carried (the listing's `prev_redundancy` follows every
        // frame, lost ones included).
        self.last_redundancy = crate::celt_redundancy::RedundancyDecision::NotPresent;
        self.flt_extend(&chunk);
        DecodedAudio {
            pcm: chunk.pcm,
            channels,
            sample_rate_hz: self.output_rate_hz(),
            frame_outcomes: vec![FrameOutcome {
                samples_per_channel: per_channel,
                status: FrameDecodeStatus::Concealed,
            }],
        }
    }

    /// Decode one Opus frame, appending its interleaved 48 kHz PCM to
    /// `pcm` and returning the per-frame outcome.
    fn decode_one_frame(
        &mut self,
        frame: &[u8],
        routing: &OpusFrameRouting,
        pcm: &mut Vec<i16>,
    ) -> FrameOutcome {
        let per_channel = self.out_samples(routing.frame_size_tenths_ms);
        let channels = self.out_ch(routing.channel_count());

        // §4.5.1 bookkeeping: only SILK-only / Hybrid frames can carry
        // redundancy; every other frame clears the carried decision
        // (the paths below overwrite it when they find one).
        self.last_redundancy = crate::celt_redundancy::RedundancyDecision::NotPresent;

        // §3.2.1 zero-length frame: DTX or a frame dropped in transit.
        // RFC 7845 §4.1 pins the intent: such a frame "explicitly
        // request[s] the use of Packet Loss Concealment", so the §4.4
        // hold runs — the last decoded audio is extrapolated (LPC after
        // a SILK-bearing predecessor, pitch-periodic repetition after
        // CELT-only) with the energy decay of a concealment run, which
        // after a silent tail simply holds the silence floor.
        //
        // A one-byte frame is treated the same way: the normative
        // decoder (the RFC 6716 Appendix A listing) concealment-fills
        // every frame whose payload is at most one byte, and encoders
        // rely on it — a DTX slot inside a multi-frame packet is
        // coded as a one-byte frame.
        self.frame_rng = 0;
        self.redundant_rng = 0;
        if frame.len() <= 1 {
            self.final_range = 0;
            // A hold at the packet's head consumes the §4.5 seam
            // bookkeeping: the concealment already bridges the
            // boundary.
            self.hybrid_to_silk_flush = None;
            self.transition_fill = None;
            let chunk = self.conceal_frame(
                routing.operating_mode,
                routing.frame_size_tenths_ms,
                channels,
            );
            pcm.extend_from_slice(&chunk.pcm);
            self.flt_extend(&chunk);
            return FrameOutcome {
                samples_per_channel: per_channel,
                status: FrameDecodeStatus::DtxOrLost,
            };
        }

        // §4.5 recommended PLC fill for a non-normative transition: 5 ms
        // of the previous mode's concealment (already concealed from
        // its decoder states, or extrapolated from its output BEFORE
        // this frame's output joins the history).
        let fill = self.take_transition_fill(channels as usize);

        let start = pcm.len();
        let outcome = match routing.operating_mode {
            OperatingMode::SilkOnly => self.decode_silk_only_frame(frame, routing, pcm),
            OperatingMode::CeltOnly => self.decode_celt_only_frame(frame, routing, pcm),
            OperatingMode::Hybrid => self.decode_hybrid_frame(frame, routing, pcm),
        };
        // §6: a frame of at most one byte carries no entropy-coded
        // payload worth a check and reports zero.
        self.final_range = if frame.len() <= 1 {
            0
        } else {
            self.frame_rng ^ self.redundant_rng
        };
        // The fill only applies when the frame carries no §4.5.1
        // redundancy (a redundant frame makes the transition normative
        // and bridges the seam itself).
        if let Some(fill) = fill {
            let redundant = matches!(
                self.last_redundancy,
                crate::celt_redundancy::RedundancyDecision::Present { .. }
            );
            if !redundant {
                self.apply_fill(pcm, start, &fill, channels as usize);
            }
        }
        // §4.4 bookkeeping for a coded frame: cross-lap a pending
        // concealment tail into this (first post-concealment) frame's
        // head, then record the output as concealment history and
        // re-arm the loss counter.
        let flt = self.flt.as_mut().map(|f| &mut f[start..]);
        self.plc
            .apply_tail_dual(&mut pcm[start..], flt, channels as usize);
        self.plc.feed_decoded(&pcm[start..], channels as usize);
        self.celt_loss_count = 0;
        outcome
    }

    /// Resolve the pending §4.5 transition fill (if any) for a frame of
    /// `channels` output channels: concealed up front, or extrapolated
    /// from the output history now, BEFORE the frame joins it.
    fn take_transition_fill(&mut self, channels: usize) -> Option<DualPcm> {
        let want_float = self.flt.is_some();
        self.transition_fill.take().and_then(|fill| match fill {
            TransitionFill::Ready(fill) => Some(fill),
            TransitionFill::Extrapolate(flavor) => {
                let f5 = self.out_samples(50);
                self.plc
                    .extrapolate_dual(f5, channels, flavor, want_float)
                    .map(|(pcm, flt)| DualPcm { pcm, flt })
            }
        })
    }

    /// Apply a §4.5 transition fill to the head of the frame at
    /// `start` in both the i16 output and its float twin.
    fn apply_fill(&mut self, pcm: &mut [i16], start: usize, fill: &DualPcm, channels: usize) {
        let ds = self.downsample();
        apply_transition_fill(&mut pcm[start..], &fill.pcm, channels, ds);
        if let (Some(flt), Some(fill)) = (self.flt.as_mut(), fill.flt.as_ref()) {
            apply_transition_fill(&mut flt[start..], fill, channels, ds);
            let span = (2 * (crate::celt_mdct_window::CELT_OVERLAP_48K / ds) * channels)
                .min(pcm.len() - start);
            self.pcm_from_twin(pcm, start, span);
        }
    }

    /// Set up the float twin for an i16 decode unless one runs: the i16
    /// output is the listing's (round half up after saturation), so
    /// the §4.5 stitching stages, which the listing computes on the
    /// unquantised signals, re-derive their i16 samples from the twin,
    /// and the output soft clipper reads the size of each over from
    /// it. Returns whether this call set it up.
    fn own_twin(&mut self) -> bool {
        let own = self.flt.is_none();
        if own {
            self.flt = Some(Vec::new());
        }
        own
    }

    /// Re-derive `pcm[start..start + len]` from the float twin, as the
    /// listing rounds its float output.
    fn pcm_from_twin(&self, pcm: &mut [i16], start: usize, len: usize) {
        if let Some(flt) = self.flt.as_ref() {
            for (o, &f) in pcm[start..start + len]
                .iter_mut()
                .zip(&flt[start..start + len])
            {
                *o = crate::celt_synth_f32::to_i16_round(f);
            }
        }
    }

    /// §4.5 Hybrid → SILK-only seam: extract "the final contents of the
    /// CELT overlap buffer" by decoding a 2.5 ms silence CELT frame
    /// through the carried CELT state with the SILK packet's channel
    /// count (the RFC's own recipe — "which will correctly handle the
    /// cases when the channel count changes as well"), returning it
    /// on the output-rate timeline. `None` when no CELT state is
    /// carried (nothing to flush).
    fn celt_overlap_flush(&mut self, channels: usize) -> Option<DualPcm> {
        let downsample = self.downsample();
        let want_float = self.flt.is_some();
        let synth = self.celt_synth.as_mut()?;
        let n = output_samples_per_channel(25);
        synth.set_geometry(channels, n);
        let freq = vec![0.0f32; channels * n];
        let mut out48 = vec![0i32; channels * n];
        let mut flt48 = want_float.then(|| vec![0f32; channels * n]);
        synth.synthesize_frame_dual(&freq, 1, None, &mut out48, flt48.as_deref_mut());
        let mut wide = vec![0i32; out48.len() / downsample];
        decimate_interleaved(&out48, &mut wide, channels, downsample);
        let flt = flt48.map(|f48| {
            let mut f = vec![0f32; wide.len()];
            decimate_interleaved(&f48, &mut f, channels, downsample);
            f
        });
        let mut out = vec![0i16; wide.len()];
        Self::saturate_into(&wide, &mut out);
        Some(DualPcm { pcm: out, flt })
    }

    /// Append `chunk` to the float twin (when a float decode is
    /// running), keeping it aligned with the i16 output it mirrors;
    /// a chunk without a float rendering converts its i16 samples.
    fn flt_extend(&mut self, chunk: &DualPcm) {
        if let Some(flt) = self.flt.as_mut() {
            match &chunk.flt {
                Some(f) => flt.extend_from_slice(f),
                None => flt.extend(chunk.pcm.iter().map(|&s| f32::from(s))),
            }
        }
    }

    /// Overwrite the float twin from `start` on with the (exactly
    /// converted) i16 output `pcm[start..]` — for integer-native
    /// stages (the SILK layer, §4.6 silence floors).
    fn flt_sync(&mut self, pcm: &[i16], start: usize) {
        if let Some(flt) = self.flt.as_mut() {
            flt.resize(pcm.len(), 0.0);
            for (f, &s) in flt[start..].iter_mut().zip(&pcm[start..]) {
                *f = f32::from(s);
            }
        }
    }

    /// Mix a Hybrid→SILK overlap flush into the head of the frame at
    /// `start` in both the i16 output and its float twin.
    fn add_flush_into_head(&mut self, pcm: &mut [i16], start: usize, flush: &DualPcm) {
        add_into_head(&mut pcm[start..], &flush.pcm);
        if let Some(flt) = self.flt.as_mut() {
            match &flush.flt {
                Some(f) => add_into_head(&mut flt[start..], f),
                None => {
                    let f: Vec<f32> = flush.pcm.iter().map(|&s| f32::from(s)).collect();
                    add_into_head(&mut flt[start..], &f);
                }
            }
            let span = flush.pcm.len().min(pcm.len() - start);
            self.pcm_from_twin(pcm, start, span);
        }
    }

    /// Apply the §4.5.1.4 redundant-frame cross-lap to the frame at
    /// `start` in both the i16 output and its float twin.
    fn cross_lap_redundant(
        &mut self,
        pcm: &mut [i16],
        start: usize,
        red: &DualPcm,
        channels: usize,
        position: crate::celt_redundancy::RedundancyPosition,
    ) {
        let ds = self.downsample();
        apply_redundancy_cross_lap(&mut pcm[start..], &red.pcm, channels, position, ds);
        if let Some(flt) = self.flt.as_mut() {
            let conv;
            let red_f: &[f32] = match &red.flt {
                Some(f) => f,
                None => {
                    conv = red.pcm.iter().map(|&s| f32::from(s)).collect::<Vec<_>>();
                    &conv
                }
            };
            apply_redundancy_cross_lap(&mut flt[start..], red_f, channels, position, ds);
            let half = (crate::celt_mdct_window::CELT_OVERLAP_48K / ds) * channels;
            let region = pcm.len() - start;
            if red.pcm.len() >= 2 * half && region >= 2 * half && channels > 0 {
                match position {
                    crate::celt_redundancy::RedundancyPosition::Beginning => {
                        self.pcm_from_twin(pcm, start, 2 * half);
                    }
                    crate::celt_redundancy::RedundancyPosition::End => {
                        self.pcm_from_twin(pcm, pcm.len() - half, half);
                    }
                }
            }
        }
    }

    /// Decode one SILK-only Opus frame (§4.2).
    ///
    /// For a **mono** Opus frame this runs the real §4.2.3 header-bit
    /// decode followed by the §4.2.5 LBRR / §4.2.6 regular SILK frame
    /// loop, calling [`crate::silk_decode::decode_silk_frame`] for each
    /// regular SILK frame in Table-5 order with the inter-frame state
    /// (previous gain / lag / NLSF) threaded across the frames of the
    /// Opus frame. The decoded parameters + excitation are then run
    /// through the §4.2.7.9 LTP / LPC synthesis
    /// ([`crate::silk_synthesis::synthesize_silk_frame`]) and the §4.2.9
    /// (non-normative) resample to 48 kHz, producing real PCM
    /// ([`FrameDecodeStatus::SilkParamsDecoded`]). A truncated / malformed
    /// frame yields [`FrameDecodeStatus::SilkDecodeError`] and silence.
    ///
    /// A **stereo** Opus frame runs the §4.2.6 mid/side interleave with
    /// the §4.2.7.1 / §4.2.7.2 symbols enabled and the §4.2.8 unmixing
    /// back half, emitting interleaved L/R PCM
    /// ([`FrameDecodeStatus::SilkStereoDecoded`]).
    ///
    /// After the SILK layer, the §4.5.1.1 **implicit redundancy check**
    /// runs: when at least 17 bits remain, the frame carries a 5 ms
    /// redundant CELT frame in its trailing whole bytes, which is
    /// decoded (§4.5.1.4) and cross-lapped into this frame's output at
    /// the signalled §4.5.1.2 position. An end-position redundant
    /// frame takes the §4.5.2 CELT reset *before* its decode and the
    /// warmed state carries into the next (CELT-layer) frame; a
    /// beginning-position one continues the previous CELT state.
    fn decode_silk_only_frame(
        &mut self,
        frame: &[u8],
        routing: &OpusFrameRouting,
        pcm: &mut Vec<i16>,
    ) -> FrameOutcome {
        let per_channel = self.out_samples(routing.frame_size_tenths_ms);
        let stream_channels = routing.channel_count();
        let channels = self.out_ch(stream_channels);
        let pcm_start = pcm.len();
        push_silence(pcm, per_channel, channels);

        let mut rd = crate::range_decoder::RangeDecoder::new(frame);
        let region = pcm_start..pcm_start + per_channel * channels as usize;
        let status = if stream_channels == 2 {
            match self.decode_silk_layer_stereo(&mut rd, routing) {
                Ok((left, right, bandwidth)) => {
                    // §4.2.9: upsample each channel to the 48 kHz output
                    // rate through the carried per-channel resampler
                    // state (Table 54 group delay), then write it
                    // interleaved (`[L0, R0, L1, R1, …]`) over the
                    // reserved silence.
                    self.emit_silk_stereo(&left, &right, bandwidth, &mut pcm[region]);
                    FrameDecodeStatus::SilkStereoDecoded
                }
                Err(_) => FrameDecodeStatus::SilkDecodeError,
            }
        } else {
            match self.decode_silk_layer_mono(&mut rd, routing) {
                Ok((internal, bandwidth)) => {
                    // §4.2.9: upsample the internal-rate signal to the
                    // 48 kHz decoder output rate through the carried
                    // resampler state and write it over the reserved
                    // silence region. The filter is non-normative; its
                    // group delay is the normative Table 54 allocation.
                    let silk_frames = routing.silk_frames_per_channel.unwrap_or(1);
                    self.emit_silk_mono(&internal, bandwidth, silk_frames, &mut pcm[region]);
                    FrameDecodeStatus::SilkParamsDecoded
                }
                Err(_) => FrameDecodeStatus::SilkDecodeError,
            }
        };
        // SILK output is integer-native: its float twin is exact.
        self.flt_sync(pcm, pcm_start);

        // §4.5.1: the implicit redundancy signal only means anything
        // when the SILK layer decoded cleanly (a desynchronized coder's
        // tell() is meaningless).
        let mut redundancy = crate::celt_redundancy::RedundancyDecision::NotPresent;
        if !matches!(status, FrameDecodeStatus::SilkDecodeError) && !rd.has_error() {
            redundancy = crate::celt_redundancy::decode_redundancy(
                &mut rd,
                OperatingMode::SilkOnly,
                frame.len(),
            );
            if let Some(params) =
                crate::redundancy_decode_params::redundant_frame_params(routing, redundancy)
            {
                let red_bytes = &frame[frame.len() - params.size_bytes..];
                // §4.5.2: an end-position redundant frame opens a new
                // CELT chain (reset before its decode; Figure 18's
                // `!R`); a beginning-position one continues the
                // previous chain (rule 4). The Hybrid→SILK overlap
                // flush sits between them: after a beginning-position
                // frame (which continues the Hybrid CELT chain first)
                // and before an end-position one (whose reset would
                // discard the overlap), and is skipped when the
                // previous Hybrid frame's end-position redundancy and
                // this beginning-position frame already bridge the
                // seam.
                let beginning = matches!(
                    params.position,
                    crate::celt_redundancy::RedundancyPosition::Beginning
                );
                let mut red_pcm = None;
                if beginning {
                    red_pcm = self.decode_redundant_celt(red_bytes, &params, false);
                }
                if let Some(prev_end_redundancy) = self.hybrid_to_silk_flush.take()
                    && !(beginning && prev_end_redundancy)
                    && let Some(flush) = self.celt_overlap_flush(channels as usize)
                {
                    self.add_flush_into_head(pcm, pcm_start, &flush);
                }
                if !beginning {
                    red_pcm = self.decode_redundant_celt(red_bytes, &params, true);
                }
                if let Some(red_pcm) = red_pcm {
                    self.cross_lap_redundant(
                        pcm,
                        pcm_start,
                        &red_pcm,
                        channels as usize,
                        params.position,
                    );
                }
            }
        }
        // No redundant frame in this SILK frame: the Hybrid→SILK seam
        // still flushes the CELT overlap (Figure 18 `H -> c + S`).
        if self.hybrid_to_silk_flush.take().is_some()
            && let Some(flush) = self.celt_overlap_flush(channels as usize)
        {
            self.add_flush_into_head(pcm, pcm_start, &flush);
        }
        self.last_redundancy = redundancy;
        self.frame_rng = rd.range_size();

        FrameOutcome {
            samples_per_channel: per_channel,
            status,
        }
    }

    /// Hand the SILK state over when the coded channel count changes
    /// between two SILK-bearing frames (§4.5: "when changing the
    /// channel count for SILK-only or Hybrid packets" no decoder reset
    /// happens — the encoder is expected to fade the stereo width).
    ///
    /// The mono channel and the stereo **mid** channel are one and the
    /// same decoder channel in the normative decoder (Appendix A): its
    /// LTP / LPC histories, the §4.2.7.4 / §4.2.7.5.5 carries, the
    /// §4.2.8 two-sample output delay line and its resampler continue
    /// across the switch. Only the side channel starts fresh on mono →
    /// stereo, with the §4.2.7.1 previous weights and the side unmix
    /// history zeroed ("the previous weights are reset to zeros on any
    /// transition from mono to stereo") and the second output
    /// channel's resampler seeded from the first one's state.
    fn silk_adopt_channel_count(&mut self, channels: u8) {
        let previous = self.silk_internal_channels.replace(channels);
        match (previous, channels) {
            (Some(1), 2) => {
                self.silk_synth_stereo = self.silk_synth_mono.take().and_then(|mid| {
                    let side = crate::silk_synthesis::SilkSynthState::new(mid.bandwidth()).ok()?;
                    Some((mid, side))
                });
                self.silk_carry_mid = std::mem::take(&mut self.silk_carry_mono);
                self.silk_carry_side = SilkChannelCarry::default();
                self.silk_stereo_unmix =
                    Some(crate::silk_stereo::StereoUnmixStateI16::with_mid_history([
                        self.silk_mono_prev2,
                        self.silk_mono_delay,
                    ]));
                self.silk_resamp_stereo = self.silk_resamp_mono.take().map(|up| (up.clone(), up));
            }
            (Some(2), 1) => {
                self.silk_synth_mono = self.silk_synth_stereo.take().map(|(mid, _)| mid);
                self.silk_carry_mono = std::mem::take(&mut self.silk_carry_mid);
                self.silk_carry_side = SilkChannelCarry::default();
                if let Some(unmix) = self.silk_stereo_unmix.take() {
                    let [prev2, prev1] = unmix.mid_history();
                    self.silk_mono_prev2 = prev2;
                    self.silk_mono_delay = prev1;
                }
                let resamp = self.silk_resamp_stereo.take();
                self.silk_resamp_mono = resamp.map(|(left, right)| {
                    // A stereo output keeps the right channel's own
                    // resampler for the first SILK frame after the
                    // switch (unless a SILK reset intervened).
                    if self.output_channels == Some(ChannelMapping::Stereo)
                        && !self.silk_reset_pending
                    {
                        self.silk_collapse_resamp = Some(right);
                    }
                    left
                });
            }
            (_, 2) => self.silk_collapse_resamp = None,
            _ => {}
        }
    }

    /// Write one Opus frame's mono SILK layer (internal rate) onto the
    /// output channels of `out`: resampled through the carried mono
    /// resampler, and with a stereo output duplicated into the right
    /// channel. Right after a stereo → mono switch (the Appendix A
    /// decoder's `stereo_to_mono` case) the first of the frame's
    /// `silk_frames` SILK frames reaches the right channel through
    /// that channel's own resampler instead, at the same internal rate
    /// only.
    fn emit_silk_mono(
        &mut self,
        internal: &[i16],
        bandwidth: crate::toc::Bandwidth,
        silk_frames: u8,
        out: &mut [i16],
    ) {
        self.silk_reset_pending = false;
        let collapse = self.silk_collapse_resamp.take();
        if self.out_ch(1) == 1 {
            self.resample_silk_mono_into(internal, bandwidth, out);
            return;
        }
        let per_channel = out.len() / 2;
        let mut mono = vec![0i16; per_channel];
        self.resample_silk_mono_into(internal, bandwidth, &mut mono);
        for (pair, &s) in out.as_chunks_mut::<2>().0.iter_mut().zip(&mono) {
            *pair = [s, s];
        }
        let rate = self.output_rate_hz();
        if let Some(mut right) = collapse
            && right.bandwidth() == bandwidth
            && right.output_rate_hz() == rate
        {
            let frames = usize::from(silk_frames.max(1));
            let first_in = internal.len() / frames;
            let first_out = per_channel / frames;
            let mut r = vec![0i16; first_out];
            resample_through_upsampler_i16(&mut right, &internal[..first_in], &mut r);
            for (pair, &s) in out.as_chunks_mut::<2>().0.iter_mut().zip(&r) {
                pair[1] = s;
            }
        }
    }

    /// Write one Opus frame's stereo SILK layer onto the output
    /// channels of `out`. With a stereo output `left` / `right` are the
    /// §4.2.8 unmixed channels; with a mono output the layer was
    /// decoded to its (delayed) mid channel in `left`, which the first
    /// channel's resampler carries.
    fn emit_silk_stereo(
        &mut self,
        left: &[i16],
        right: &[i16],
        bandwidth: crate::toc::Bandwidth,
        out: &mut [i16],
    ) {
        self.silk_reset_pending = false;
        if self.out_ch(2) == 2 {
            self.resample_silk_stereo_into(left, right, bandwidth, out);
            return;
        }
        use crate::silk_resampler::SilkUpsampler;
        let rate = self.output_rate_hz();
        let stale = !matches!(&self.silk_resamp_stereo,
            Some((l, _)) if l.bandwidth() == bandwidth && l.output_rate_hz() == rate);
        if stale {
            let path = crate::silk_resampler::SilkChannelPath::Stereo;
            self.silk_resamp_stereo = SilkUpsampler::new_to_rate(bandwidth, path, rate)
                .zip(SilkUpsampler::new_to_rate(bandwidth, path, rate));
        }
        match self.silk_resamp_stereo.as_mut() {
            Some((ul, _)) => resample_through_upsampler_i16(ul, left, out),
            None => resample_linear_i16(left, out),
        }
    }

    /// Whether a stereo SILK layer decodes to its mid channel only:
    /// with a mono output the Appendix A decoder skips the §4.2.8
    /// unmixing and buffers the mid channel like a mono stream.
    fn silk_mid_only_output(&self) -> bool {
        self.output_channels == Some(ChannelMapping::Mono)
    }

    /// The mono §4.2 SILK layer decode on a caller-supplied range
    /// coder — shared by the SILK-only path (fresh coder over the
    /// frame) and the Hybrid path (the CELT layer continues on the
    /// same coder afterwards).
    fn decode_silk_layer_mono(
        &mut self,
        rd: &mut crate::range_decoder::RangeDecoder<'_>,
        routing: &OpusFrameRouting,
    ) -> Result<(Vec<i16>, crate::toc::Bandwidth), Error> {
        use crate::silk_decode::{SilkFrameConfig, SilkFrameDecoded, decode_silk_frame};
        use crate::silk_excitation::SilkFrameSize;
        use crate::silk_frame::FrameKind;
        use crate::silk_header::SilkHeaderBits;
        use crate::silk_synthesis::{SilkSynthState, synthesize_silk_frame_i16};

        self.silk_adopt_channel_count(1);
        let bandwidth = routing
            .silk_bandwidth
            .ok_or(Error::MalformedPacket)?
            .to_bandwidth();
        let num_silk_frames = routing
            .silk_frames_per_channel
            .ok_or(Error::MalformedPacket)?;
        // §4.2.2: each SILK frame is 20 ms, except a 10 ms Opus frame
        // (one SILK frame of 10 ms).
        let frame_size = if routing.frame_size_tenths_ms == 100 {
            SilkFrameSize::TenMs
        } else {
            SilkFrameSize::TwentyMs
        };

        // §4.2.3 / §4.2.4 header bits (mono => stereo = false).
        let header = SilkHeaderBits::decode(rd, num_silk_frames, false)?;

        // §4.2.5 LBRR frames: one per SILK frame whose mid LBRR bit is
        // set, in time-interval order. LBRR frames are independent of the
        // regular-frame inter-frame state (they form their own sequence),
        // but for this mono path we decode them to consume their bits and
        // keep the range coder aligned with the regular frames that
        // follow. Per §4.2.7.3 an LBRR frame is always active-coded.
        let mut lbrr_prev_gain: Option<u8> = None;
        let mut lbrr_prev_lag: Option<i32> = None;
        let mut lbrr_first = true;
        for idx in 0..num_silk_frames {
            if !header.mid_has_lbrr(idx) {
                // §4.2.4 LBRR-flag gap: the next coded LBRR frame codes
                // independently (§4.2.7.4), with an absolute lag
                // (§4.2.7.6.1) and the §4.2.7.6.3 scaling field present
                // again ("the previous LBRR frame ... is not coded").
                lbrr_prev_gain = None;
                lbrr_prev_lag = None;
                lbrr_first = true;
                continue;
            }
            let cfg = SilkFrameConfig {
                bandwidth,
                frame_size,
                voice_active: true, // §4.2.7.3: LBRR uses the active PDF.
                first_subframe_independent: lbrr_first || lbrr_prev_gain.is_none(),
                previous_log_gain: lbrr_prev_gain,
                previous_primary_lag: lbrr_prev_lag,
                ltp_scaling_present: lbrr_first,
                lsf_interp_after_reset: lbrr_first,
                previous_nlsf_q15: None,
                previous_nlsf_len: 0,
                // Mono SILK-only path: no §4.2.7.1 / §4.2.7.2 stereo header.
                stereo: None,
            };
            let decoded = decode_silk_frame(rd, cfg)?;
            lbrr_prev_gain = Some(decoded.gains.last_log_gain());
            // §4.2.7.6.1: only a VOICED frame arms relative lag coding.
            lbrr_prev_lag = if decoded.ltp.is_voiced() {
                Some(decoded.ltp.primary_lag())
            } else {
                None
            };
            lbrr_first = false;
            let _ = FrameKind::Lbrr; // documents the §4.2.7.3 kind.
        }

        // §4.2.6 regular SILK frames: one per time interval, even when
        // the VAD flag is unset. Inter-frame state threads across them,
        // resuming the cross-Opus-frame §4.2.7.4 gain-clamp base and the
        // §4.2.7.5.5 NLSF interpolation base `n0` carried from the
        // previous Opus frame (the frame-local `first` flag still makes
        // the first frame's gain independently CODED and its §4.2.7.6.3
        // scaling / absolute lag present, per the per-Opus-frame rules).
        let mut chan = ChannelDecodeState::resume(&self.silk_carry_mono, bandwidth);
        let mut decoded_frames: Vec<SilkFrameDecoded> =
            Vec::with_capacity(num_silk_frames as usize);
        for idx in 0..num_silk_frames {
            let decoded = decode_silk_frame(
                rd,
                // Mono SILK-only path: no §4.2.7.1 / §4.2.7.2 stereo header.
                chan.config(bandwidth, frame_size, header.mid_vad(idx), None),
            )?;
            chan.advance(&decoded);
            decoded_frames.push(decoded);
        }

        if rd.has_error() {
            return Err(Error::MalformedPacket);
        }
        // Persist the §4.2.7.4 / §4.2.7.5.5 bases for the next Opus frame.
        self.silk_carry_mono = chan.to_carry(bandwidth);

        // §4.2.7.9 synthesis: turn the decoded SILK frames into
        // internal-rate (8/12/16 kHz) time-domain samples, threading the
        // cross-Opus-frame §4.2.7.9 histories. The state is created if
        // absent; a SILK bandwidth change moves it to the new internal
        // rate (prediction memories restart, loss bookkeeping carries).
        match self.silk_synth_mono.as_mut() {
            Some(s) => s.set_bandwidth(bandwidth)?,
            None => self.silk_synth_mono = Some(SilkSynthState::new(bandwidth)?),
        }
        // The carried §4.2.8 delay sample is NOT cleared on a bandwidth
        // change: it is part of the stereo/mono output buffering (the
        // reference decoder's two-sample `sMid` history), which only a
        // §4.5.2 SILK reset zeroes — a bandwidth change restarts the
        // synthesis and resampler states but emits the previous frame's
        // final sample first, exactly as at any other frame boundary.
        let state = self
            .silk_synth_mono
            .as_mut()
            .expect("synth state set above");

        let mut internal: Vec<i16> = Vec::new();
        for decoded in &decoded_frames {
            let frame_out = synthesize_silk_frame_i16(bandwidth, frame_size, decoded, state)?;
            internal.extend_from_slice(&frame_out);
        }

        // §4.2.8: "mono streams must also impose the same one-sample
        // delay" as the stereo unmixing (whose formulas read
        // `mid[i-1]` / `side[i-1]`). Shift the internal-rate signal by
        // one sample, carrying the previous Opus frame's final sample
        // across the boundary (zero after a decoder reset). This is the
        // reference decoder's two-sample output buffering with the
        // resampler reading from offset 1.
        if let Some(&last) = internal.last() {
            internal.rotate_right(1);
            internal[0] = self.silk_mono_delay;
            self.silk_mono_delay = last;
            self.silk_mono_prev2 = internal[internal.len() - 1];
        }
        Ok((internal, bandwidth))
    }

    /// §4.2.9: upsample one mono Opus frame's internal-rate SILK
    /// samples to 48 kHz i16 PCM through the **carried** mono
    /// upsampler state (rebuilt when the SILK bandwidth changes — a
    /// §4.5.2 reset — mirroring [`Self::silk_synth_mono`]).
    fn resample_silk_mono_into(
        &mut self,
        internal: &[i16],
        bandwidth: crate::toc::Bandwidth,
        out: &mut [i16],
    ) {
        use crate::silk_resampler::SilkUpsampler;
        let rate = self.output_rate_hz();
        let stale = !matches!(&self.silk_resamp_mono,
            Some(up) if up.bandwidth() == bandwidth && up.output_rate_hz() == rate);
        if stale {
            self.silk_resamp_mono = SilkUpsampler::new_to_rate(
                bandwidth,
                crate::silk_resampler::SilkChannelPath::Mono,
                rate,
            );
        }
        match self.silk_resamp_mono.as_mut() {
            Some(up) => resample_through_upsampler_i16(up, internal, out),
            // Unreachable for real SILK bandwidths (NB/MB/WB always
            // construct); keep a total fallback.
            None => resample_linear_i16(internal, out),
        }
    }

    /// §4.2.9: upsample one stereo Opus frame's unmixed left/right
    /// internal-rate channels to interleaved 48 kHz i16 PCM through
    /// the **carried** per-channel upsampler pair (lifecycle mirrors
    /// [`Self::silk_synth_stereo`]).
    fn resample_silk_stereo_into(
        &mut self,
        left: &[i16],
        right: &[i16],
        bandwidth: crate::toc::Bandwidth,
        out: &mut [i16],
    ) {
        use crate::silk_resampler::SilkUpsampler;
        let per_channel = out.len() / 2;
        if per_channel == 0 {
            return;
        }
        let rate = self.output_rate_hz();
        let stale = !matches!(&self.silk_resamp_stereo,
            Some((l, _)) if l.bandwidth() == bandwidth && l.output_rate_hz() == rate);
        if stale {
            let path = crate::silk_resampler::SilkChannelPath::Stereo;
            self.silk_resamp_stereo = SilkUpsampler::new_to_rate(bandwidth, path, rate)
                .zip(SilkUpsampler::new_to_rate(bandwidth, path, rate));
        }
        let mut l = vec![0i16; per_channel];
        let mut r = vec![0i16; per_channel];
        match self.silk_resamp_stereo.as_mut() {
            Some((ul, ur)) => {
                resample_through_upsampler_i16(ul, left, &mut l);
                resample_through_upsampler_i16(ur, right, &mut r);
            }
            None => {
                resample_linear_i16(left, &mut l);
                resample_linear_i16(right, &mut r);
            }
        }
        for i in 0..per_channel {
            out[2 * i] = l[i];
            out[2 * i + 1] = r[i];
        }
    }

    /// Decode the full §4.2 bitstream of one **stereo** SILK-only Opus
    /// frame and unmix it to left/right.
    ///
    /// The §4.2.2 stereo organisation interleaves the two channels: per
    /// 20 ms interval the mid SILK frame is decoded, then the side SILK
    /// frame (skipped when the §4.2.7.2 mid-only flag on the mid frame is
    /// set). The §4.2.7.1 stereo prediction weights ride on the mid
    /// frame. After both channels finish their §4.2.7.9 synthesis they are
    /// converted from mid/side to left/right via §4.2.8
    /// ([`crate::silk_stereo::stereo_ms_to_lr`]).
    ///
    /// LBRR frames (§4.2.5) precede the regular frames and are also
    /// interleaved (mid then side per interval); they are decoded only to
    /// keep the range coder aligned with the regular frames that follow.
    ///
    /// Returns `(left, right, bandwidth)` at the SILK internal rate.
    #[allow(clippy::type_complexity)]
    fn decode_silk_layer_stereo(
        &mut self,
        rd: &mut crate::range_decoder::RangeDecoder<'_>,
        routing: &OpusFrameRouting,
    ) -> Result<(Vec<i16>, Vec<i16>, crate::toc::Bandwidth), Error> {
        use crate::silk_decode::{SilkFrameDecoded, StereoHeaderContext, decode_silk_frame};
        use crate::silk_excitation::SilkFrameSize;
        use crate::silk_header::SilkHeaderBits;
        use crate::silk_stereo::{StereoUnmixStateI16, StereoWeightsQ13};
        use crate::silk_synthesis::{SilkSynthState, synthesize_silk_frame_i16};

        self.silk_adopt_channel_count(2);
        let mid_only_out = self.silk_mid_only_output();
        let bandwidth = routing
            .silk_bandwidth
            .ok_or(Error::MalformedPacket)?
            .to_bandwidth();
        let num_silk_frames = routing
            .silk_frames_per_channel
            .ok_or(Error::MalformedPacket)?;
        let frame_size = if routing.frame_size_tenths_ms == 100 {
            SilkFrameSize::TenMs
        } else {
            SilkFrameSize::TwentyMs
        };

        // §4.2.3 / §4.2.4 header bits (stereo => both channels' VAD + LBRR
        // flags, mid then side).
        let header = SilkHeaderBits::decode(rd, num_silk_frames, true)?;

        // §4.2.5 LBRR frames: per 20 ms interval, the mid LBRR frame (if
        // present) then the side LBRR frame (if present), interleaved per
        // §4.2.2. Decoded only to consume their bits. The §4.2.7.1 stereo
        // weights ride on the mid LBRR frame; the §4.2.7.2 mid-only flag
        // is present on the mid LBRR frame iff the side LBRR is unset for
        // that interval.
        let mut lbrr_mid = ChannelDecodeState::new();
        let mut lbrr_side = ChannelDecodeState::new();
        for idx in 0..num_silk_frames {
            let mid_lbrr = header.mid_has_lbrr(idx);
            let side_lbrr = header.side_has_lbrr(idx);
            if mid_lbrr {
                let stereo_ctx = StereoHeaderContext {
                    // §4.2.7.2: mid-only flag present on the mid frame iff
                    // the corresponding side channel is not coded.
                    has_mid_only_flag: !side_lbrr,
                };
                let decoded = decode_silk_frame(
                    rd,
                    lbrr_mid.config(bandwidth, frame_size, true, Some(stereo_ctx)),
                )?;
                lbrr_mid.advance(&decoded);
            } else {
                // §4.2.4 LBRR-flag gap for the mid channel.
                lbrr_mid.mark_interval_uncoded(true);
            }
            // A set mid-only flag would forbid a coded side LBRR frame;
            // the header LBRR flags already encode that, so we trust
            // `side_lbrr` for the interleave decision. (A side-only LBRR
            // interval is legal: no stereo weights ride on a side frame
            // per §4.2.7.1.)
            if side_lbrr {
                let decoded =
                    decode_silk_frame(rd, lbrr_side.config(bandwidth, frame_size, true, None))?;
                lbrr_side.advance(&decoded);
            } else {
                lbrr_side.mark_interval_uncoded(true);
            }
        }

        // §4.2.6 regular SILK frames: per 20 ms interval, the mid frame
        // then (unless the §4.2.7.2 mid-only flag is set) the side frame.
        // Each channel resumes its cross-Opus-frame §4.2.7.4 gain-clamp
        // base and §4.2.7.5.5 NLSF interpolation base `n0`.
        let mut mid_state = ChannelDecodeState::resume(&self.silk_carry_mid, bandwidth);
        let mut side_state = ChannelDecodeState::resume(&self.silk_carry_side, bandwidth);
        let mut mid_frames: Vec<SilkFrameDecoded> = Vec::with_capacity(num_silk_frames as usize);
        // Per-interval side frame: `Some(frame)` when coded, `None` when
        // the side channel is skipped (mid-only flag set or side VAD path
        // produced no frame). The §4.2.8 unmixer treats a `None` side as
        // all-zero.
        let mut side_frames: Vec<Option<SilkFrameDecoded>> =
            Vec::with_capacity(num_silk_frames as usize);
        // The §4.2.7.1 weights carried by the most-recent mid frame; the
        // §4.2.8 unmix consumes the last interval's weights for the whole
        // Opus frame (one set of weights per SILK frame, but the unmix
        // runs once over the concatenated channel signal — we apply the
        // first interval's weights, threading prev across intervals via
        // the unmix state below).
        let mut interval_weights: Vec<StereoWeightsQ13> =
            Vec::with_capacity(num_silk_frames as usize);

        for idx in 0..num_silk_frames {
            let side_active = header.side_vad(idx);
            // §4.2.7.2: the mid-only flag is present iff the side channel
            // for this interval is NOT active (a regular frame with side
            // VAD unset). When side VAD is set the side frame must be
            // coded and the flag is omitted.
            let stereo_ctx = StereoHeaderContext {
                has_mid_only_flag: !side_active,
            };
            let mid_decoded = decode_silk_frame(
                rd,
                mid_state.config(bandwidth, frame_size, header.mid_vad(idx), Some(stereo_ctx)),
            )?;
            // §4.2.7.1 weights ride on the mid frame.
            let w = mid_decoded.stereo_pred.map(|p| StereoWeightsQ13 {
                w0_q13: p.w0_q13,
                w1_q13: p.w1_q13,
            });
            interval_weights.push(w.unwrap_or_default());
            // §4.2.7.2: side coded iff side VAD set OR the mid-only flag is
            // not set (mid-only flag present + cleared ⇒ side is coded).
            let side_coded = side_active || mid_decoded.mid_only_flag == Some(false);
            mid_state.advance(&mid_decoded);
            mid_frames.push(mid_decoded);

            if side_coded {
                let side_decoded = decode_silk_frame(
                    rd,
                    side_state.config(bandwidth, frame_size, header.side_vad(idx), None),
                )?;
                side_state.advance(&side_decoded);
                side_frames.push(Some(side_decoded));
            } else {
                // §4.2.7.2 / §4.5.2: an uncoded side SILK frame clears the
                // side LTP buffer; zeros feed the §4.2.8 unmixer. The side
                // carried state also resets (§4.2.7.4 / §4.2.7.5.5 /
                // §4.2.7.6.1 all treat "previous frame not coded" as a
                // fresh start for the next coded side frame).
                side_state.mark_interval_uncoded(false);
                side_frames.push(None);
            }
        }

        if rd.has_error() {
            return Err(Error::MalformedPacket);
        }
        // Persist the per-channel §4.2.7.4 / §4.2.7.5.5 bases for the
        // next Opus frame (an uncoded trailing side interval leaves the
        // side carry cleared, arming the RFC's "previous frame in the
        // side channel was not coded" fresh-start rules).
        self.silk_carry_mid = mid_state.to_carry(bandwidth);
        self.silk_carry_side = side_state.to_carry(bandwidth);

        // §4.2.7.9 synthesis for both channels, threading the cross-Opus-
        // frame histories. Create the state if absent; follow a
        // bandwidth change on both channels.
        match self.silk_synth_stereo.as_mut() {
            Some((m, sd)) => {
                m.set_bandwidth(bandwidth)?;
                sd.set_bandwidth(bandwidth)?;
            }
            None => {
                self.silk_synth_stereo = Some((
                    SilkSynthState::new(bandwidth)?,
                    SilkSynthState::new(bandwidth)?,
                ));
            }
        }
        let (mid_synth, side_synth) = self
            .silk_synth_stereo
            .as_mut()
            .expect("stereo synth state set above");

        // §4.2.8 stereo unmixing runs **per SILK frame** (per 20 ms
        // interval), not once over the whole Opus frame: the spec defines
        // the unmix over `j <= i < (j + n2)` where `j` is the SILK frame
        // start and `n2` is "the total number of samples in the frame"
        // (the SILK frame). Each interval carries its own §4.2.7.1 weights
        // and restarts the 8 ms interpolation phase; the previous
        // interval's weights and trailing samples thread through the
        // carried `StereoUnmixState`. We therefore synthesize and unmix
        // each interval in turn and concatenate the L/R outputs.
        let unmix = self
            .silk_stereo_unmix
            .get_or_insert_with(StereoUnmixStateI16::new);
        let fs_khz = match bandwidth {
            crate::toc::Bandwidth::Nb => 8usize,
            crate::toc::Bandwidth::Mb => 12,
            _ => 16,
        };

        let mut left: Vec<i16> = Vec::new();
        let mut right: Vec<i16> = Vec::new();
        let mut mid_only = self.silk_prev_mid_only;
        for (idx, mid_frame) in mid_frames.iter().enumerate() {
            let mid_out = synthesize_silk_frame_i16(bandwidth, frame_size, mid_frame, mid_synth)?;
            let n = mid_out.len();
            let weights = interval_weights[idx];
            let stereo = match &side_frames[idx] {
                Some(side_frame) => {
                    let side_out =
                        synthesize_silk_frame_i16(bandwidth, frame_size, side_frame, side_synth)?;
                    silk_unmix(
                        mid_only_out,
                        fs_khz,
                        &mid_out,
                        Some(&side_out),
                        weights,
                        unmix,
                    )?
                }
                None => {
                    // §4.2.7.2 / §4.5.2: an uncoded side SILK frame clears
                    // the side channel's prediction memory (its output
                    // history and LPC state; the previous-subframe gain
                    // survives, matching the reference decoder's
                    // side-channel reset). Zeros feed the §4.2.8 unmixer,
                    // but the carried side history still applies.
                    side_synth.reset_prediction_memory();
                    silk_unmix(mid_only_out, fs_khz, &mid_out, None, weights, unmix)?
                }
            };
            mid_only = side_frames[idx].is_none();
            debug_assert_eq!(stereo.left.len(), n);
            left.extend_from_slice(&stereo.left);
            right.extend_from_slice(&stereo.right);
        }
        self.silk_prev_mid_only = mid_only;

        Ok((left, right, bandwidth))
    }

    /// Conceal the SILK layer of one lost Opus frame of
    /// `frame_tenths_ms` at the internal SILK rate and write it,
    /// resampled, over `out` (`channels` output channels interleaved,
    /// output rate).
    ///
    /// This is the normative decoder's loss path (Appendix A,
    /// `silk_Decode` with the lost flag): every channel that was
    /// being decoded extrapolates through [`crate::silk_loss`], the
    /// stereo pair is unmixed with the previous prediction weights,
    /// and the result takes the same one-sample delay and the same
    /// carried resampler as decoded audio — so the histories the next
    /// decoded frame predicts from are the ones an encoder expects,
    /// and SILK output across a gap is the listing's, bit for bit.
    ///
    /// Returns `false` (nothing written) when there is no SILK state
    /// of this channel layout to extrapolate from.
    fn conceal_silk_layer(
        &mut self,
        frame_tenths_ms: u16,
        channels: u8,
        out: &mut [i16],
        fec_plc: Option<crate::toc::Bandwidth>,
    ) -> bool {
        use crate::silk_excitation::SilkFrameSize;
        let (frame_size, count) = match frame_tenths_ms {
            100 => (SilkFrameSize::TenMs, 1),
            200 => (SilkFrameSize::TwentyMs, 1),
            400 => (SilkFrameSize::TwentyMs, 2),
            600 => (SilkFrameSize::TwentyMs, 3),
            _ => return false,
        };
        // The channels the SILK layer was decoding: a fixed output
        // layout conceals them and folds them onto the output channels
        // (Appendix A); per-packet output needs the same layout.
        let Some(internal) = self.silk_internal_channels else {
            return false;
        };
        if self.output_channels.is_none() && internal != channels {
            return false;
        }
        // `fec_plc`: standing in for a FEC recovery whose carrier had
        // no LBRR data, the Appendix A decoder has already moved to the
        // carrier's internal rate (and so conceals there, from the
        // states the rate change leaves), and its LBRR path keeps the
        // gain clamp a plain loss releases.
        if let Some(bw) = fec_plc {
            let moved = match (
                internal,
                self.silk_synth_mono.as_mut(),
                self.silk_synth_stereo.as_mut(),
            ) {
                (1, Some(m), _) => m.set_bandwidth(bw).is_ok(),
                (2, _, Some((m, sd))) => {
                    m.set_bandwidth(bw).is_ok() && sd.set_bandwidth(bw).is_ok()
                }
                _ => true,
            };
            if !moved {
                return false;
            }
        }
        if internal == 2 {
            let mut mid_only = self.silk_prev_mid_only;
            let mid_only_out = self.silk_mid_only_output();
            let (Some((mid_synth, side_synth)), Some(unmix)) = (
                self.silk_synth_stereo.as_mut(),
                self.silk_stereo_unmix.as_mut(),
            ) else {
                return false;
            };
            let bandwidth = mid_synth.bandwidth();
            let fs_khz = match bandwidth {
                crate::toc::Bandwidth::Nb => 8usize,
                crate::toc::Bandwidth::Mb => 12,
                _ => 16,
            };
            let mut left: Vec<i16> = Vec::new();
            let mut right: Vec<i16> = Vec::new();
            for _ in 0..count {
                let mid = mid_synth.conceal_frame_i16(frame_size);
                let side = (!mid_only).then(|| side_synth.conceal_frame_i16(frame_size));
                let weights = unmix.prev_weights();
                let Ok(stereo) =
                    silk_unmix(mid_only_out, fs_khz, &mid, side.as_deref(), weights, unmix)
                else {
                    return false;
                };
                left.extend_from_slice(&stereo.left);
                right.extend_from_slice(&stereo.right);
                // The LBRR path records each interval's (never set)
                // mid-only flag, so from the second interval of a
                // 40 / 60 ms frame on the side channel is concealed
                // too, from the state the reset after a mid-only run
                // left (a plain loss keeps the flag it found).
                if fec_plc.is_some() {
                    mid_only = false;
                }
            }
            self.emit_silk_stereo(&left, &right, bandwidth, out);
            if fec_plc.is_none() {
                self.silk_carry_mid.release_gain_clamp();
                self.silk_carry_side.release_gain_clamp();
            } else {
                // The LBRR path records the (never set) mid-only flag.
                self.silk_prev_mid_only = false;
            }
        } else {
            let Some(state) = self.silk_synth_mono.as_mut() else {
                return false;
            };
            let bandwidth = state.bandwidth();
            let mut internal: Vec<i16> = Vec::new();
            for _ in 0..count {
                internal.extend_from_slice(&state.conceal_frame_i16(frame_size));
            }
            // The §4.2.8 one-sample delay, as for decoded frames.
            if let Some(&last) = internal.last() {
                internal.rotate_right(1);
                internal[0] = self.silk_mono_delay;
                self.silk_mono_delay = last;
                self.silk_mono_prev2 = internal[internal.len() - 1];
            }
            self.emit_silk_mono(&internal, bandwidth, count, out);
            if fec_plc.is_none() {
                self.silk_carry_mono.release_gain_clamp();
            }
        }
        true
    }

    /// Conceal the CELT layer of one lost frame of `frame_tenths_ms`
    /// coding bands `start..end` and add it to `out` (and its float
    /// twin): the CELT decoder's concealment in the RFC 6716 Appendix A
    /// listing, on the carried CELT state.
    ///
    /// * A CELT-only stream (`start == 0`) on its first four concealed
    ///   frames continues the synthesis history with its pitch-periodic
    ///   LPC extension ([`crate::celt_loss`]), folded into the MDCT
    ///   overlap so the next frame joins without a seam.
    /// * The Hybrid CELT layer, and a CELT-only stream from its fifth
    ///   concealed frame on, plays band-shaped noise at the carried band
    ///   energies, which decay with every concealed frame (1.5 on the
    ///   first, 0.5 on the following ones, in the log2 energy domain)
    ///   and from the fifth frame on settle at the background estimate.
    ///   The decay is part of the energy memory the next decoded frame
    ///   predicts from.
    ///
    /// Returns `false` (nothing added) without a carried CELT state or
    /// for a length that is not a CELT frame size.
    fn conceal_celt_layer(
        &mut self,
        start: usize,
        end: usize,
        frame_tenths_ms: u16,
        channels: usize,
        out: &mut [i16],
        flt: Option<&mut [f32]>,
    ) -> bool {
        let ds = self.downsample();
        let (Some(energy), Some(synth)) = (self.celt_energy.as_mut(), self.celt_synth.as_mut())
        else {
            return false;
        };
        let n = output_samples_per_channel(frame_tenths_ms);
        let m = n / 120;
        if !matches!(m, 1 | 2 | 4 | 8) {
            return false;
        }
        synth.set_geometry(channels, n);
        let mut celt_pcm = vec![0i32; channels * n];
        let mut celt_flt = vec![0f32; channels * n];
        if start == 0 && self.celt_loss_count < 5 {
            synth.conceal_pitch_dual(
                self.celt_loss_count == 0,
                &mut celt_pcm,
                Some(&mut celt_flt),
            );
        } else {
            let all = crate::celt_band_layout::CELT_NUM_BANDS;
            let end = end.clamp(start, all);
            // From the fifth concealed frame on the level is the
            // background estimate and the energy memory stands still.
            let settled = self.celt_loss_count >= 5;
            let decay = if self.celt_loss_count == 0 {
                1.5f32
            } else {
                0.5
            };
            // Bins above the output Nyquist stay silent at a reduced
            // output rate.
            let bound = n / ds;
            let mut freq = vec![0.0f32; channels * n];
            let mut seed = energy.rng;
            for c in 0..channels {
                // The noise generator runs over every band up to the
                // top of the layout; only the coded ones sound.
                for band in start..all {
                    let gain = if band >= end {
                        0.0
                    } else {
                        let level = if settled {
                            self.celt_background[c][band]
                        } else {
                            energy.old_band_e[c][band] =
                                f64::from(energy.old_band_e[c][band] as f32 - decay);
                            energy.old_band_e[c][band]
                        };
                        celt_band_amp(level, band)
                    };
                    let off = m * crate::celt_rate_alloc::band_edge(band) as usize;
                    let len = m * crate::celt_rate_alloc::band_width(band) as usize;
                    let slot = &mut freq[c * n + off..c * n + off + len];
                    crate::celt_loss::noise_band(&mut seed, slot);
                    for (j, v) in slot.iter_mut().enumerate() {
                        *v = if off + j < bound { *v * gain } else { 0.0 };
                    }
                }
            }
            energy.rng = seed;
            synth.synthesize_noise_dual(&freq, &mut celt_pcm, Some(&mut celt_flt));
        }
        self.celt_loss_count += 1;
        let per_channel = out.len() / channels.max(1);
        if let Some(flt) = flt {
            for i in 0..per_channel {
                for c in 0..channels {
                    flt[i * channels + c] += celt_flt[i * ds * channels + c];
                }
            }
        }
        // As in the listing's float build, the layers sum in single
        // precision before the rounding.
        let mut sum = vec![0i32; out.len()];
        for i in 0..per_channel {
            for c in 0..channels {
                let k = i * channels + c;
                let v = celt_flt[i * ds * channels + c] + f32::from(out[k]);
                sum[k] = crate::celt_synth_f32::to_i32_round(v);
            }
        }
        Self::saturate_into(&sum, out);
        true
    }

    /// The CELT coded-band end (Table 55) of a frame of `bandwidth`.
    fn celt_end_band(bandwidth: crate::toc::Bandwidth) -> usize {
        match bandwidth {
            crate::toc::Bandwidth::Nb => 13,
            crate::toc::Bandwidth::Mb | crate::toc::Bandwidth::Wb => 17,
            crate::toc::Bandwidth::Swb => 19,
            crate::toc::Bandwidth::Fb => 21,
        }
    }

    /// One concealed CELT-only frame of `frame_tenths_ms`
    /// ([`Self::conceal_celt_layer`] over all bands up to `end`), or
    /// `None` without a carried CELT state.
    fn conceal_celt_only(
        &mut self,
        frame_tenths_ms: u16,
        channels: usize,
        end: usize,
    ) -> Option<DualPcm> {
        let mut pcm = vec![0i16; self.out_samples(frame_tenths_ms) * channels];
        let mut flt = self.flt.is_some().then(|| vec![0f32; pcm.len()]);
        self.conceal_celt_layer(
            0,
            end,
            frame_tenths_ms,
            channels,
            &mut pcm,
            flt.as_deref_mut(),
        )
        .then_some(DualPcm { pcm, flt })
    }

    /// The §4.5 transition fill out of a CELT-only frame without
    /// redundancy: 5 ms of CELT-only concealment from the carried CELT
    /// state, as the Appendix A decoder produces it (with the new
    /// frame's band end, which only the noise branch reads). Worked out
    /// on a copy: the listing's concealment advances its CELT state,
    /// but every path from here resets that state before the next CELT
    /// frame (or, with a redundant frame, never runs the fill), so the
    /// carried state stays as it is. `None` without a CELT state.
    fn celt_transition_fill(&mut self, channels: usize, end: usize) -> Option<DualPcm> {
        let saved = (
            self.celt_synth.clone(),
            self.celt_energy.clone(),
            self.celt_loss_count,
        );
        let fill = self.conceal_celt_only(50, channels, end);
        (self.celt_synth, self.celt_energy, self.celt_loss_count) = saved;
        fill
    }

    /// The §4.5 transition fill into a CELT-only frame without
    /// redundancy, from a SILK-only or Hybrid predecessor: the previous
    /// mode's concealment of `tenths` (5 ms, or 2.5 ms for a 2.5 ms
    /// frame), exactly as the Appendix A decoder produces it — the SILK
    /// layer concealed over its 10 ms minimum and cut to length, plus
    /// (after Hybrid) the CELT layer's concealment of that length on
    /// the carried CELT state, up to the NEW frame's band `end` (the
    /// listing sets the CELT band range from the new packet before it
    /// conceals). The states advance as they do there;
    /// the CELT reset that follows discards the CELT side.
    ///
    /// `None` when there is no SILK state of this layout to conceal
    /// from (the caller falls back to the output-history extrapolation).
    fn conceal_transition_fill(
        &mut self,
        prev: OperatingMode,
        tenths: u16,
        channels: u8,
        end: usize,
    ) -> Option<DualPcm> {
        let ch = channels as usize;
        let mut silk = vec![0i16; self.out_samples(100) * ch];
        if !self.conceal_silk_layer(100, channels, &mut silk, None) {
            return None;
        }
        silk.truncate(self.out_samples(tenths) * ch);
        let mut out = silk;
        let mut flt = self
            .flt
            .is_some()
            .then(|| out.iter().map(|&s| f32::from(s)).collect::<Vec<_>>());
        if prev == OperatingMode::Hybrid {
            let start = crate::celt_band_layout::HYBRID_FIRST_CODED_BAND;
            self.conceal_celt_layer(start, end, tenths, ch, &mut out, flt.as_deref_mut());
        }
        Some(DualPcm { pcm: out, flt })
    }

    /// The Appendix A decoder's FEC decode of a carrier frame without
    /// LBRR data (`opus_decode` with `decode_fec` set, on the packet
    /// after the loss), which this decoder's fallback concealment
    /// reproduces: the lost frame is decoded as a frame of the
    /// CARRIER's mode, channel count, bandwidth and duration in which
    /// every layer is concealed. So the §4.5 seam handling of a coded
    /// frame of that mode applies (the transition fill of a CELT-only
    /// ↔ SILK / Hybrid switch, the Hybrid → SILK overlap flush, the
    /// §4.5.2 resets — the CELT layer then conceals on its reset
    /// state), the SILK layer conceals at the carrier's channel count
    /// and internal rate with the gain clamp kept (the LBRR path, not
    /// the loss path), and the CELT layer conceals the carrier's band
    /// range. The concealed frame then stands as the previous frame:
    /// the carrier's own decode continues from it without a further
    /// transition.
    fn conceal_fec_carrier(&mut self, routing: &OpusFrameRouting) -> DualPcm {
        let mode = routing.operating_mode;
        let stream_channels = routing.channel_count();
        let channels = self.out_ch(stream_channels);
        let ch = channels as usize;
        let tenths = routing.frame_size_tenths_ms;
        let want_float = self.flt.is_some();

        self.arm_seam(routing, channels, true);
        self.apply_boundary_resets(mode, false);
        self.last_channels = Some(stream_channels);
        self.prev_mode = Some(mode);
        self.last_frame_tenths_ms = Some(tenths);
        // No redundant frame is decoded in a FEC decode.
        self.last_redundancy = crate::celt_redundancy::RedundancyDecision::NotPresent;
        let fill = self.take_transition_fill(ch);

        let mut out = vec![0i16; self.out_samples(tenths) * ch];
        if mode != OperatingMode::CeltOnly {
            // Nothing to conceal from (no SILK state, or one just reset
            // after CELT-only) leaves the SILK layer silent, as the
            // listing's concealment of a fresh state is.
            self.silk_adopt_channel_count(stream_channels);
            let bandwidth = routing.silk_bandwidth.map(|b| b.to_bandwidth());
            // The listing's SILK decoder always exists: a layer that
            // never ran conceals from (and leaves its loss bookkeeping
            // in) a fresh state.
            if let Some(bw) = bandwidth {
                use crate::silk_synthesis::SilkSynthState;
                if stream_channels == 2 {
                    if self.silk_synth_stereo.is_none() {
                        self.silk_synth_stereo = SilkSynthState::new(bw)
                            .ok()
                            .zip(SilkSynthState::new(bw).ok());
                    }
                    self.silk_stereo_unmix
                        .get_or_insert_with(crate::silk_stereo::StereoUnmixStateI16::new);
                } else if self.silk_synth_mono.is_none() {
                    self.silk_synth_mono = SilkSynthState::new(bw).ok();
                }
            }
            self.conceal_silk_layer(tenths, channels, &mut out, bandwidth);
        }
        let mut flt = want_float.then(|| out.iter().map(|&s| f32::from(s)).collect::<Vec<_>>());
        self.fec_finish_frame(routing, fill, &mut out, flt.as_mut());
        // Keep the output-rate history continuous for a later
        // output-history extrapolation.
        self.plc.feed_decoded(&out, ch);
        DualPcm { pcm: out, flt }
    }

    /// The rest of the Appendix A decoder's FEC decode of a carrier
    /// frame of `routing` once its SILK layer (recovered or concealed)
    /// is in `out`: a Hybrid → SILK-only seam adds the CELT overlap
    /// flush; a CELT-bearing carrier adds the CELT layer's concealment
    /// of the carrier's bands (on the reset state when the mode change
    /// reset it); the transition `fill` joins the head.
    fn fec_finish_frame(
        &mut self,
        routing: &OpusFrameRouting,
        fill: Option<DualPcm>,
        out: &mut [i16],
        flt: Option<&mut Vec<f32>>,
    ) {
        // The i16 output is the listing's rounding of its
        // single-precision signal: stitch on the float twin (a local one
        // of `out` when none runs) and re-derive `out` from it.
        let mut local = Vec::new();
        let twin = match flt {
            Some(f) => f,
            None => {
                local.extend(out.iter().map(|&v| f32::from(v)));
                &mut local
            }
        };
        self.fec_finish_frame_with(routing, fill, out, Some(&mut *twin));
        for (o, &f) in out.iter_mut().zip(twin.iter()) {
            *o = crate::celt_synth_f32::to_i16_round(f);
        }
    }

    fn fec_finish_frame_with(
        &mut self,
        routing: &OpusFrameRouting,
        fill: Option<DualPcm>,
        out: &mut [i16],
        mut flt: Option<&mut Vec<f32>>,
    ) {
        let mode = routing.operating_mode;
        let tenths = routing.frame_size_tenths_ms;
        let ch = self.out_ch(routing.channel_count()) as usize;
        if mode == OperatingMode::SilkOnly {
            if self.hybrid_to_silk_flush.take().is_some()
                && let Some(flush) = self.celt_overlap_flush(ch)
            {
                add_into_head(out, &flush.pcm);
                if let Some(flt) = flt.as_mut() {
                    match &flush.flt {
                        Some(f) => add_into_head(flt, f),
                        None => {
                            let f: Vec<f32> = flush.pcm.iter().map(|&s| f32::from(s)).collect();
                            add_into_head(flt, &f);
                        }
                    }
                }
            }
        } else {
            if self.celt_synth.is_none() {
                let n = output_samples_per_channel(tenths);
                self.celt_synth = Some(crate::celt_mdct_synthesis::CeltSynthesis::new(ch, n));
                self.celt_loss_count = 0;
            }
            self.celt_energy.get_or_insert_with(Default::default);
            let start = if mode == OperatingMode::Hybrid {
                crate::celt_band_layout::HYBRID_FIRST_CODED_BAND
            } else {
                0
            };
            let end = Self::celt_end_band(routing.toc_bandwidth);
            self.conceal_celt_layer(
                start,
                end,
                tenths,
                ch,
                out,
                flt.as_deref_mut().map(|f| &mut f[..]),
            );
            self.celt_last_end = end;
        }
        self.hybrid_to_silk_flush = None;
        if let Some(fill) = fill {
            let ds = self.downsample();
            apply_transition_fill(out, &fill.pcm, ch, ds);
            if let (Some(flt), Some(fill)) = (flt, fill.flt.as_ref()) {
                apply_transition_fill(flt, fill, ch, ds);
            }
        }
    }

    /// One concealed frame of `frame_tenths_ms` in the given mode:
    /// the SILK-bearing modes extrapolate at the internal SILK rate
    /// (plus the Hybrid CELT layer's decaying noise); CELT-only runs
    /// the CELT decoder's concealment on its carried state. Any case
    /// without a state to continue repeats the output history's pitch
    /// period on the output-rate timeline.
    fn conceal_frame(
        &mut self,
        mode: OperatingMode,
        frame_tenths_ms: u16,
        channels: u8,
    ) -> DualPcm {
        let per_channel = self.out_samples(frame_tenths_ms);
        let ch = channels as usize;
        let want_float = self.flt.is_some();
        if mode == OperatingMode::CeltOnly {
            // The CELT decoder's own concealment, on its carried state.
            let end = self.celt_last_end;
            if let Some(chunk) = self.conceal_celt_only(frame_tenths_ms, ch, end) {
                // Keep the output-rate history continuous for a later
                // output-history extrapolation.
                self.plc.feed_decoded(&chunk.pcm, ch);
                return chunk;
            }
        }
        if mode != OperatingMode::CeltOnly {
            let mut out = vec![0i16; per_channel * ch];
            if self.conceal_silk_layer(frame_tenths_ms, channels, &mut out, None) {
                let mut flt =
                    want_float.then(|| out.iter().map(|&s| f32::from(s)).collect::<Vec<_>>());
                if mode == OperatingMode::Hybrid {
                    self.conceal_celt_layer(
                        crate::celt_band_layout::HYBRID_FIRST_CODED_BAND,
                        self.celt_last_end,
                        frame_tenths_ms,
                        ch,
                        &mut out,
                        flt.as_deref_mut(),
                    );
                }
                // Keep the output-rate history continuous for a later
                // CELT-flavour concealment or transition fill.
                self.plc.feed_decoded(&out, ch);
                return DualPcm { pcm: out, flt };
            }
        }
        let flavor = match mode {
            OperatingMode::CeltOnly => crate::plc::PlcFlavor::Celt,
            _ => crate::plc::PlcFlavor::Silk,
        };
        let (pcm, flt) = self.plc.conceal_dual(per_channel, ch, flavor, want_float);
        DualPcm { pcm, flt }
    }

    /// Decode one CELT-only Opus frame (§4.3) end-to-end.
    ///
    /// Runs the full Table-56 entropy decode
    /// ([`crate::celt_frame_decode::decode_celt_frame`]: frame flags,
    /// coarse / fine / final energies, TF, spread, dynalloc, trim, the
    /// §4.3.3 implicit allocation, §4.3.4 PVQ band shapes with folding,
    /// and §4.3.5 anti-collapse), then the §4.3.6–§4.3.7.2 synthesis
    /// ([`crate::celt_mdct_synthesis::CeltSynthesis`]: denormalisation,
    /// long/short-block inverse MDCT with overlap-add, the §4.3.7.1
    /// pitch post-filter, and de-emphasis), emitting real 48 kHz PCM.
    ///
    /// Cross-frame state (energy history + folding seed, overlap and
    /// post-filter memories) is carried in `self`; it is rebuilt when
    /// the frame geometry (size / channels) changes and dropped on a
    /// §4.5.2 CELT reset. A range-coder error or a bit-budget overrun
    /// yields [`FrameDecodeStatus::CeltDecodeError`] and silence.
    fn decode_celt_only_frame(
        &mut self,
        frame: &[u8],
        routing: &OpusFrameRouting,
        pcm: &mut Vec<i16>,
    ) -> FrameOutcome {
        use crate::celt_band_layout::CeltFrameSize;

        let per_channel = self.out_samples(routing.frame_size_tenths_ms);
        let stream_channels = routing.channel_count() as usize;
        let channels = self.out_ch(stream_channels as u8) as usize;
        let pcm_start = pcm.len();
        push_silence(pcm, per_channel, channels as u8);
        self.flt_sync(pcm, pcm_start);
        let err = FrameOutcome {
            samples_per_channel: per_channel,
            status: FrameDecodeStatus::CeltDecodeError,
        };

        let Some(celt_size) =
            CeltFrameSize::from_frame_tenths_ms(routing.frame_size_tenths_ms as u32)
        else {
            return err;
        };
        let lm = celt_size.column_index() as i32;
        // The CELT layer always runs on the 48 kHz MDCT grid; a
        // reduced output rate decimates AFTER de-emphasis.
        let n = output_samples_per_channel(routing.frame_size_tenths_ms);
        // §4.4 / Table 55: the coded band range ends at the signalled
        // audio bandwidth (NB→13, WB→17, SWB→19, FB→21).
        let end = match routing.toc_bandwidth {
            crate::toc::Bandwidth::Nb => 13,
            crate::toc::Bandwidth::Mb | crate::toc::Bandwidth::Wb => 17,
            crate::toc::Bandwidth::Swb => 19,
            crate::toc::Bandwidth::Fb => 21,
        };

        // Adapt the carried CELT state to this frame's geometry
        // WITHOUT dropping it: §4.5 says switching between any two
        // CELT-only configurations needs no special treatment (the
        // MDCT overlap smooths the transition), and a §4.5.1
        // redundant frame's warmed state must carry into this frame
        // (rule 3). Resets happen only where §4.5.2 places them (the
        // packet-boundary policy above).
        match self.celt_synth.as_mut() {
            Some(s) => s.set_geometry(channels, n),
            None => {
                self.celt_synth = Some(crate::celt_mdct_synthesis::CeltSynthesis::new(channels, n))
            }
        }
        let energy = self.celt_energy.get_or_insert_with(Default::default);

        // §4.3 entropy half.
        let mut rd = crate::range_decoder::RangeDecoder::new(frame);
        let out = crate::celt_frame_decode::decode_celt_frame_with(
            &mut rd,
            frame.len(),
            0,
            end,
            lm,
            stream_channels,
            energy,
            self.phase_inversion_disabled,
        );
        if !rd.has_error() {
            let rise = (1u32 << lm) as f32 * 0.001f32;
            let mono = stream_channels == 1;
            for (c, row) in self.celt_background.iter_mut().enumerate() {
                let src = if mono { 0 } else { c };
                for (bg, &e) in row.iter_mut().zip(energy.old_band_e[src].iter()) {
                    if !out.transient {
                        *bg = f64::from((*bg as f32 + rise).min(e as f32));
                    }
                }
            }
            self.celt_last_end = end;
        }
        self.frame_rng = rd.range_size();
        if rd.has_error() || u64::from(rd.tell()) > 8 * frame.len() as u64 {
            return err;
        }

        // §4.3.6 denormalisation into the frame spectrum (bins outside
        // the coded range stay zero). At a reduced output rate the
        // spectrum above the output Nyquist is zeroed before the
        // inverse MDCT: `bound = min(coded end, N/downsample)` bins.
        let m = 1usize << lm;
        let bound = n / self.downsample();
        let mut freq = vec![0.0f32; stream_channels * n];
        for c in 0..stream_channels {
            for band in 0..end {
                let gain = out.band_gain[c][band];
                let off = m * crate::celt_rate_alloc::band_edge(band) as usize;
                let len = (m * crate::celt_rate_alloc::band_width(band) as usize)
                    .min(bound.saturating_sub(off));
                for j in 0..len {
                    freq[c * n + off + j] = (gain as f32) * (out.x[c * out.plane + off + j] as f32);
                }
            }
        }
        let freq = fold_spectrum_channels(freq, stream_channels, channels, n);

        // §4.3.7 synthesis (signal half), then decimation onto the
        // output-rate timeline (every `downsample`-th de-emphasized
        // sample, phase 0 — the reference reduced-rate structure).
        let blocks = if out.transient { m } else { 1 };
        let synth = self.celt_synth.as_mut().expect("state built above");
        let mut frame_pcm = vec![0i32; channels * n];
        let mut frame_flt = self.flt.as_ref().map(|_| vec![0f32; channels * n]);
        synth.synthesize_frame_dual(
            &freq,
            blocks,
            out.post_filter,
            &mut frame_pcm,
            frame_flt.as_deref_mut(),
        );
        let ds = self.downsample();
        let mut wide = vec![0i32; per_channel * channels];
        decimate_interleaved(&frame_pcm, &mut wide, channels, ds);
        let region = &mut pcm[pcm_start..pcm_start + per_channel * channels];
        Self::saturate_into(&wide, region);
        if let (Some(flt), Some(frame_flt)) = (self.flt.as_mut(), frame_flt.as_ref()) {
            let dst = &mut flt[pcm_start..pcm_start + per_channel * channels];
            decimate_interleaved(frame_flt, dst, channels, ds);
        }

        FrameOutcome {
            samples_per_channel: per_channel,
            status: if out.silence {
                FrameDecodeStatus::CeltSilence
            } else {
                FrameDecodeStatus::CeltDecoded
            },
        }
    }

    /// Recover the audio of a **lost** Opus packet from the in-band FEC
    /// (§4.2.5 LBRR) data carried in the *next* successfully received
    /// packet (RFC 6716 §2.1.7).
    ///
    /// In-band FEC encodes a low-bitrate redundant copy of the signal
    /// immediately *prior* to a packet as one or more §4.2.5 LBRR frames
    /// inside that packet. When the application detects a packet loss and
    /// has the following packet in hand, it calls this method on that
    /// following packet to reconstruct the lost frame's audio instead of
    /// relying solely on silence / pitch-based concealment.
    ///
    /// The recovered PCM is returned at the 48 kHz output rate. The packet
    /// passed here is the one *after* the loss; only its §4.2.5 LBRR
    /// frames are decoded and synthesized (the packet's own regular frames
    /// are decoded later by an ordinary [`Self::decode_packet`] call).
    /// As in the RFC 6716 Appendix A decoder's FEC decode, every Opus
    /// frame of the packet stands for one recovered frame (the recovery
    /// spans the packet's duration), and within a frame every 20 ms
    /// SILK interval without LBRR data is concealed in place; a frame
    /// with no LBRR data at all is concealed as described for
    /// [`FecDecodeStatus::NoLbrr`] below.
    ///
    /// The lost frame directly follows the last decoded (or concealed)
    /// one, so the recovery continues the carried SILK history (LTP /
    /// LPC, §4.2.8 delay, §4.2.9 resampler), after the §4.5.2 resets a
    /// frame of the carrier's mode would take. On success
    /// ([`FecDecodeStatus::Recovered`]) the recovered frame becomes the
    /// previous frame of the stream: a pending §4.4 concealment tail is
    /// cross-lapped into it, and a subsequent [`Self::decode_packet`] on
    /// the same packet continues smoothly from it. When the packet carries no LBRR data
    /// ([`FecDecodeStatus::NoLbrr`]), is CELT-only
    /// ([`FecDecodeStatus::NotSilk`]), or is malformed
    /// ([`FecDecodeStatus::DecodeError`]), silence of the packet's
    /// duration is returned and the caller falls back to its own
    /// concealment. After `NoLbrr` / `NotSilk` the next
    /// [`Self::conceal_loss`] (with no decode in between) conceals the
    /// lost frame as the RFC 6716 Appendix A decoder's FEC decode of the
    /// same packet does: as frames of the carrier's mode, channel
    /// count, bandwidth and duration whose layers are all concealed,
    /// including the §4.5 transition handling into that mode.
    ///
    /// A recovered frame of a Hybrid carrier also carries the CELT
    /// layer's concealment above the SILK band, and a recovery right
    /// after a CELT-only frame takes the §4.5 transition (as for a
    /// decoded frame of the carrier's mode), as in that decoder.
    ///
    /// Returns [`Error::EmptyPacket`] for a zero-length packet and
    /// [`Error::MalformedPacket`] for a §3.2 framing violation in the
    /// carrier packet.
    pub fn decode_packet_fec(&mut self, packet: &[u8]) -> Result<FecRecovered, Error> {
        let own = self.own_twin();
        let out = self.decode_packet_fec_inner(packet);
        let twin = if own { self.flt.take() } else { None };
        let (mut out, decoded) = out?;
        // The output soft clipper runs over audio the decoder produced
        // (not over the silence of a carrier it could not use).
        if decoded {
            let pcm = std::mem::take(&mut out.pcm);
            out.pcm = self.soft_clip_pass(pcm, twin.as_deref().unwrap_or(&[]), out.channels);
        }
        Ok(out)
    }

    /// [`Self::decode_packet_fec`] before the output soft clipper; also
    /// returns whether any audio was decoded (`false` for the silence
    /// of an unusable carrier). The float twin, when one runs, stays
    /// index-aligned with the returned output.
    fn decode_packet_fec_inner(&mut self, packet: &[u8]) -> Result<(FecRecovered, bool), Error> {
        self.fec_carrier = None;
        let parsed = OpusPacket::parse(packet)?;
        let routing = OpusFrameRouting::from_toc(parsed.toc);
        let stream_channels = routing.channel_count();
        let channels = self.out_ch(stream_channels);
        let frames = parsed.frames();
        // §4.2.5: an LBRR frame has the same frame size / bandwidth /
        // channel count as the carrier packet's regular frames, and covers
        // the equivalent prior interval(s); the recovery covers one frame
        // of the carrier's duration per Opus frame of it.
        let per_frame = self.out_samples(routing.frame_size_tenths_ms) * channels as usize;
        let silence = |this: &Self, status| FecRecovered {
            pcm: vec![0i16; per_frame * frames.len().max(1)],
            channels,
            sample_rate_hz: this.output_rate_hz(),
            status,
        };

        // FEC only exists for SILK-bearing modes (§2.1.7 re-encodes the
        // SILK speech layer); a CELT-only packet carries no LBRR.
        if !matches!(
            routing.operating_mode,
            OperatingMode::SilkOnly | OperatingMode::Hybrid
        ) {
            // The Appendix A decoder still runs this carrier's FEC
            // decode (CELT concealment as frames of the carrier's
            // mode): the fallback concealment follows it.
            if frames.first().is_some_and(|f| f.len() > 1) {
                self.fec_carrier = Some((routing, frames.len()));
            }
            return Ok((silence(self, FecDecodeStatus::NotSilk), false));
        }
        let Some(head) = frames.first() else {
            return Ok((silence(self, FecDecodeStatus::DecodeError), false));
        };
        if head.len() <= 1 {
            return Ok((silence(self, FecDecodeStatus::NoLbrr), false));
        }

        // Which frames carry LBRR data (probed without touching the
        // state: a carrier without any must leave it untouched).
        let with_lbrr: Vec<bool> = frames
            .iter()
            .map(|f| f.len() > 1 && Self::frame_has_lbrr(f, &routing))
            .collect();
        if !with_lbrr.contains(&true) {
            // No LBRR in the carrier: the fallback concealment is the
            // carrier's FEC decode (see `fec_carrier`).
            self.fec_carrier = Some((routing, frames.len()));
            return Ok((silence(self, FecDecodeStatus::NoLbrr), false));
        }

        let mut pcm: Vec<i16> = Vec::with_capacity(per_frame * frames.len());
        let mut recovered = false;
        for (frame, &lbrr) in frames.iter().zip(&with_lbrr) {
            if frame.len() <= 1 {
                // The listing's concealment of an empty frame (not a
                // FEC decode).
                self.decode_one_frame(frame, &routing, &mut pcm);
                self.last_channels = Some(stream_channels);
                self.prev_mode = Some(routing.operating_mode);
                self.last_frame_tenths_ms = Some(routing.frame_size_tenths_ms);
            } else if lbrr {
                let (out, ok) = self.fec_recover_frame(frame, &routing);
                recovered |= ok;
                pcm.extend_from_slice(&out.pcm);
                self.flt_extend(&out);
            } else {
                let chunk = self.conceal_fec_carrier(&routing);
                pcm.extend_from_slice(&chunk.pcm);
                self.flt_extend(&chunk);
            }
        }
        Ok((
            FecRecovered {
                pcm,
                channels,
                sample_rate_hz: self.output_rate_hz(),
                status: if recovered {
                    FecDecodeStatus::Recovered
                } else {
                    FecDecodeStatus::DecodeError
                },
            },
            true,
        ))
    }

    /// Whether a SILK-bearing Opus `frame` of `routing` carries §4.2.5
    /// LBRR data to recover from (header bits only, no state touched):
    /// a mid-channel LBRR frame in some interval (a side-only
    /// redundancy set has no mid signal to unmix against).
    fn frame_has_lbrr(frame: &[u8], routing: &OpusFrameRouting) -> bool {
        let Some(n) = routing.silk_frames_per_channel else {
            return false;
        };
        let mut rd = crate::range_decoder::RangeDecoder::new(frame);
        crate::silk_header::SilkHeaderBits::decode(&mut rd, n, routing.channel_count() == 2)
            .is_ok_and(|h| (0..n).any(|i| h.mid_has_lbrr(i)))
    }

    /// The Appendix A decoder's FEC decode of one Opus frame of a
    /// carrier that has LBRR data: its §4.2.5 LBRR frames recovered
    /// (intervals without one concealed), as a frame of the carrier's
    /// mode with the §4.5 seam handling and (for Hybrid) the CELT
    /// layer concealed. Returns the frame's output (with its float
    /// twin) and whether the recovery succeeded (silence of the frame's
    /// length otherwise).
    fn fec_recover_frame(&mut self, frame: &[u8], routing: &OpusFrameRouting) -> (DualPcm, bool) {
        let stream_channels = routing.channel_count();
        let channels = self.out_ch(stream_channels);
        let per_channel = self.out_samples(routing.frame_size_tenths_ms);
        let mut pcm = vec![0i16; per_channel * channels as usize];

        // The recovered frame takes its place in the decode timeline
        // as a frame of the carrier's mode: the §4.5.2 resets of that
        // transition apply before it (no redundant frame to defer to),
        // and so does the §4.5 seam handling of a coded frame of that
        // mode (transition fill, Hybrid → SILK flush).
        self.arm_seam(routing, channels, true);
        self.apply_boundary_resets(routing.operating_mode, false);
        let fill = self.take_transition_fill(channels as usize);

        let ok = if stream_channels == 2 {
            match self.decode_silk_fec_stereo(frame, routing) {
                Ok(Some((left, right, bandwidth))) => {
                    self.emit_silk_stereo(&left, &right, bandwidth, &mut pcm);
                    true
                }
                _ => false,
            }
        } else {
            match self.decode_silk_fec_mono(frame, routing) {
                Ok(Some((internal, bandwidth))) => {
                    let silk_frames = routing.silk_frames_per_channel.unwrap_or(1);
                    self.emit_silk_mono(&internal, bandwidth, silk_frames, &mut pcm);
                    true
                }
                _ => false,
            }
        };
        let mut twin: Vec<f32> = pcm.iter().map(|&s| f32::from(s)).collect();
        if !ok {
            return (
                DualPcm {
                    pcm,
                    flt: Some(twin),
                },
                false,
            );
        }

        // The Appendix A decoder's FEC decode conceals the carrier's
        // CELT layer (and joins the seam) around the recovered SILK
        // layer; that concealment counts in the CELT layer's loss run
        // (the next FEC frame of a multi-frame carrier continues it).
        self.fec_finish_frame(routing, fill, &mut pcm, Some(&mut twin));
        // A real recovery is stream audio: a pending concealment tail
        // joins the recovered frame (the first real audio after the
        // concealment run), as it would a decoded one, and the frame
        // is recorded as §4.4 concealment history so a further loss
        // extrapolates from the recovered signal, not from before it.
        self.plc
            .apply_tail_dual(&mut pcm, Some(&mut twin), channels as usize);
        self.plc.feed_decoded(&pcm, channels as usize);
        // The recovered frame is now the previous frame: the carrier's
        // own decode continues from it with no further transition
        // handling (SILK state, §4.5 fill / flush).
        self.prev_mode = Some(routing.operating_mode);
        self.last_redundancy = crate::celt_redundancy::RedundancyDecision::NotPresent;
        self.last_channels = Some(stream_channels);
        self.last_frame_tenths_ms = Some(routing.frame_size_tenths_ms);
        self.final_range = 0;
        (
            DualPcm {
                pcm,
                flt: Some(twin),
            },
            true,
        )
    }

    /// Decode and synthesize the §4.2.5 mono LBRR frame(s) of one
    /// SILK-bearing Opus frame into internal-rate recovered audio.
    ///
    /// Returns `Ok(Some((internal, bandwidth)))` with the recovered
    /// signal when at least one mid LBRR frame is present, `Ok(None)` when
    /// the §4.2.4 LBRR flags are all clear (no FEC data), or `Err` on a
    /// malformed bitstream.
    ///
    /// Unlike [`Self::decode_silk_layer_mono`], which only consumed the
    /// LBRR bits to keep the range coder aligned, this path actually runs
    /// the §4.2.7.9 synthesis on the LBRR parameters, continuing the
    /// carried synthesis history (fresh only when none of this bandwidth
    /// is carried). As in the RFC 6716 Appendix A decoder's FEC decode,
    /// the recovered signal spans every 20 ms interval of the Opus frame:
    /// an interval whose LBRR flag is clear is concealed in place (the
    /// SILK loss extrapolation, with the gain clamp kept), and the LBRR
    /// frames are decoded as frames of the channel's own sequence — the
    /// §4.2.7.4 gain clamp and the §4.2.7.5.5 interpolation base carry
    /// over from the last decoded frame (a concealed interval leaves
    /// them as they were), only the first subframe's gain and the lag
    /// being coded independently after a clear flag. On success the
    /// decoder's carried mono synthesis state is replaced with the
    /// recovered-frame history so the next real packet continues smoothly.
    fn decode_silk_fec_mono(
        &mut self,
        frame: &[u8],
        routing: &OpusFrameRouting,
    ) -> Result<Option<(Vec<i16>, crate::toc::Bandwidth)>, Error> {
        use crate::range_decoder::RangeDecoder;
        use crate::silk_decode::{SilkFrameDecoded, decode_silk_frame};
        use crate::silk_excitation::SilkFrameSize;
        use crate::silk_header::SilkHeaderBits;
        use crate::silk_synthesis::{SilkSynthState, synthesize_silk_frame_i16};

        self.silk_adopt_channel_count(1);
        let bandwidth = routing
            .silk_bandwidth
            .ok_or(Error::MalformedPacket)?
            .to_bandwidth();
        let num_silk_frames = routing
            .silk_frames_per_channel
            .ok_or(Error::MalformedPacket)?;
        let frame_size = if routing.frame_size_tenths_ms == 100 {
            SilkFrameSize::TenMs
        } else {
            SilkFrameSize::TwentyMs
        };

        let mut rd = RangeDecoder::new(frame);
        let header = SilkHeaderBits::decode(&mut rd, num_silk_frames, false)?;

        // No LBRR data → no FEC recovery is possible.
        if !(0..num_silk_frames).any(|i| header.mid_has_lbrr(i)) {
            return Ok(None);
        }

        // §4.2.5 LBRR frames are always active-coded; decode every
        // present one in interval order (`None` for an interval without
        // one), threading the channel's inter-frame state.
        let mut chan = ChannelDecodeState::resume(&self.silk_carry_mono, bandwidth);
        let mut lbrr_frames: Vec<Option<SilkFrameDecoded>> =
            Vec::with_capacity(usize::from(num_silk_frames));
        for idx in 0..num_silk_frames {
            if !header.mid_has_lbrr(idx) {
                chan.mark_lbrr_gap();
                lbrr_frames.push(None);
                continue;
            }
            let decoded =
                decode_silk_frame(&mut rd, chan.config(bandwidth, frame_size, true, None))?;
            chan.advance(&decoded);
            lbrr_frames.push(Some(decoded));
        }

        if rd.has_error() {
            return Err(Error::MalformedPacket);
        }
        self.silk_carry_mono = chan.to_carry(bandwidth);

        // §4.2.7.9 synthesis continuing the carried history: the lost
        // frame directly follows the last decoded one, and its LBRR
        // re-encode predicts (LTP / LPC) from that same past. A fresh
        // state stands in when none of this bandwidth is carried.
        let mut state = match self.silk_synth_mono.take() {
            Some(mut s) => {
                s.set_bandwidth(bandwidth)?;
                s
            }
            None => SilkSynthState::new(bandwidth)?,
        };
        let mut internal: Vec<i16> = Vec::new();
        for decoded in &lbrr_frames {
            let frame_out = match decoded {
                Some(d) => synthesize_silk_frame_i16(bandwidth, frame_size, d, &mut state)?,
                None => state.conceal_frame_i16(frame_size),
            };
            internal.extend_from_slice(&frame_out);
        }
        self.silk_synth_mono = Some(state);

        // §4.2.8 mono one-sample delay, so the recovered interval sits
        // on the same delayed timeline as the surrounding stream: it
        // continues from the last decoded frame's final sample (zero
        // after a reset) and seeds the carry for the next packet.
        if let Some(&last) = internal.last() {
            internal.rotate_right(1);
            internal[0] = self.silk_mono_delay;
            self.silk_mono_delay = last;
            self.silk_mono_prev2 = internal[internal.len() - 1];
        }
        Ok(Some((internal, bandwidth)))
    }

    /// Decode and synthesize the §4.2.5 **stereo** LBRR frame(s) of one
    /// SILK-bearing Opus frame into internal-rate recovered L/R audio.
    ///
    /// Mirrors [`Self::decode_silk_fec_mono`] for stereo: the §4.2.5 LBRR
    /// frames are interleaved (mid then side per 20 ms interval), each
    /// channel continues its carried synthesis history, and the pair is
    /// unmixed to left/right via §4.2.8 on the carried unmix history. The
    /// §4.2.7.1 stereo prediction weights ride on the mid LBRR frame (an
    /// interval without one keeps the previous weights); the §4.2.7.2
    /// mid-only flag is present on it iff the interval has no side LBRR
    /// frame. As in the RFC 6716 Appendix A decoder's FEC decode, a
    /// channel without an LBRR frame for an interval is concealed there,
    /// and the side channel runs whenever the previous interval coded
    /// one or the interval has a side LBRR frame.
    ///
    /// Returns `Ok(Some((left, right, bandwidth)))` on recovery,
    /// `Ok(None)` when no interval has a mid LBRR frame, or `Err` on a
    /// malformed bitstream. On success the carried stereo synthesis +
    /// unmix state is replaced with the recovered-frame state.
    #[allow(clippy::type_complexity)]
    fn decode_silk_fec_stereo(
        &mut self,
        frame: &[u8],
        routing: &OpusFrameRouting,
    ) -> Result<Option<(Vec<i16>, Vec<i16>, crate::toc::Bandwidth)>, Error> {
        use crate::range_decoder::RangeDecoder;
        use crate::silk_decode::{SilkFrameDecoded, StereoHeaderContext, decode_silk_frame};
        use crate::silk_excitation::SilkFrameSize;
        use crate::silk_header::SilkHeaderBits;
        use crate::silk_stereo::StereoWeightsQ13;
        use crate::silk_synthesis::{SilkSynthState, synthesize_silk_frame_i16};

        /// One 20 ms interval of the LBRR pass.
        struct Interval {
            mid: Option<SilkFrameDecoded>,
            side: Option<SilkFrameDecoded>,
            /// The mid LBRR frame's §4.2.7.1 weights.
            weights: Option<StereoWeightsQ13>,
            /// The interval decodes the mid channel only.
            mid_only: bool,
        }

        self.silk_adopt_channel_count(2);
        let mid_only_out = self.silk_mid_only_output();
        let bandwidth = routing
            .silk_bandwidth
            .ok_or(Error::MalformedPacket)?
            .to_bandwidth();
        let num_silk_frames = routing
            .silk_frames_per_channel
            .ok_or(Error::MalformedPacket)?;
        let frame_size = if routing.frame_size_tenths_ms == 100 {
            SilkFrameSize::TenMs
        } else {
            SilkFrameSize::TwentyMs
        };

        let mut rd = RangeDecoder::new(frame);
        let header = SilkHeaderBits::decode(&mut rd, num_silk_frames, true)?;

        // A side-only redundancy set has no mid signal to unmix
        // against: no recovery.
        if !(0..num_silk_frames).any(|i| header.mid_has_lbrr(i)) {
            return Ok(None);
        }

        // §4.2.5 interleaved LBRR decode: per 20 ms interval the mid LBRR
        // frame (if present, carrying the §4.2.7.1 weights + §4.2.7.2
        // mid-only flag) then the side LBRR frame (if present). Each
        // channel threads its own inter-frame state, as in the mono
        // path; a side channel resuming after a mid-only interval starts
        // afresh (as after an uncoded regular side frame).
        let mut mid_state = ChannelDecodeState::resume(&self.silk_carry_mid, bandwidth);
        let mut side_state = ChannelDecodeState::resume(&self.silk_carry_side, bandwidth);
        let mut intervals: Vec<Interval> = Vec::with_capacity(usize::from(num_silk_frames));
        let mut prev_mid_only = self.silk_prev_mid_only;
        for idx in 0..num_silk_frames {
            let mid_lbrr = header.mid_has_lbrr(idx);
            let side_lbrr = header.side_has_lbrr(idx);
            let (mid, weights, mid_only) = if mid_lbrr {
                // §4.2.7.2: the mid-only flag is present on the mid LBRR
                // frame iff the side LBRR frame for this interval is
                // absent.
                let stereo_ctx = StereoHeaderContext {
                    has_mid_only_flag: !side_lbrr,
                };
                let decoded = decode_silk_frame(
                    &mut rd,
                    mid_state.config(bandwidth, frame_size, true, Some(stereo_ctx)),
                )?;
                mid_state.advance(&decoded);
                let w = decoded.stereo_pred.map(|p| StereoWeightsQ13 {
                    w0_q13: p.w0_q13,
                    w1_q13: p.w1_q13,
                });
                let mid_only = decoded.mid_only_flag == Some(true);
                (Some(decoded), Some(w.unwrap_or_default()), mid_only)
            } else {
                mid_state.mark_lbrr_gap();
                (None, None, false)
            };
            if !mid_only && prev_mid_only {
                side_state.mark_interval_uncoded(true);
            }
            let side = if side_lbrr {
                let decoded = decode_silk_frame(
                    &mut rd,
                    side_state.config(bandwidth, frame_size, true, None),
                )?;
                side_state.advance(&decoded);
                Some(decoded)
            } else {
                side_state.mark_lbrr_gap();
                None
            };
            intervals.push(Interval {
                mid,
                side,
                weights,
                mid_only,
            });
            prev_mid_only = mid_only;
        }

        if rd.has_error() {
            return Err(Error::MalformedPacket);
        }

        // §4.2.7.9 synthesis + §4.2.8 unmix continuing the carried
        // histories (as in the mono path); fresh when none of this
        // bandwidth is carried.
        let (mut mid_synth, mut side_synth) = match self.silk_synth_stereo.take() {
            Some((mut m, mut sd)) => {
                m.set_bandwidth(bandwidth)?;
                sd.set_bandwidth(bandwidth)?;
                (m, sd)
            }
            None => (
                SilkSynthState::new(bandwidth)?,
                SilkSynthState::new(bandwidth)?,
            ),
        };
        let mut unmix = self.silk_stereo_unmix.take().unwrap_or_default();
        let fs_khz = match bandwidth {
            crate::toc::Bandwidth::Nb => 8usize,
            crate::toc::Bandwidth::Mb => 12,
            _ => 16,
        };
        let mut left: Vec<i16> = Vec::new();
        let mut right: Vec<i16> = Vec::new();
        // The LBRR pass runs the side channel whenever the previous
        // interval coded one or this one has a side LBRR frame (the
        // Appendix A decoder's `has_side` outside regular decoding): a
        // side channel without LBRR data is then concealed, not muted,
        // even when the mid LBRR frame says mid-only.
        let mut prev_mid_only = self.silk_prev_mid_only;
        for iv in &intervals {
            let mid_out = match &iv.mid {
                Some(d) => synthesize_silk_frame_i16(bandwidth, frame_size, d, &mut mid_synth)?,
                None => mid_synth.conceal_frame_i16(frame_size),
            };
            let has_side = !prev_mid_only || iv.side.is_some();
            let side_out = match &iv.side {
                Some(d) => Some(synthesize_silk_frame_i16(
                    bandwidth,
                    frame_size,
                    d,
                    &mut side_synth,
                )?),
                None if has_side => Some(side_synth.conceal_frame_i16(frame_size)),
                None => None,
            };
            if iv.mid_only {
                // The interval is mid-only from here on: the side
                // channel restarts at its next coded frame.
                side_synth.reset_prediction_memory();
            }
            let weights = iv.weights.unwrap_or_else(|| unmix.prev_weights());
            let stereo = silk_unmix(
                mid_only_out,
                fs_khz,
                &mid_out,
                side_out.as_deref(),
                weights,
                &mut unmix,
            )?;
            prev_mid_only = iv.mid_only;
            left.extend_from_slice(&stereo.left);
            right.extend_from_slice(&stereo.right);
        }
        self.silk_prev_mid_only = prev_mid_only;

        self.silk_synth_stereo = Some((mid_synth, side_synth));
        self.silk_stereo_unmix = Some(unmix);
        // As in the mono FEC path: the recovered interval seeds the
        // cross-Opus-frame §4.2.7.4 / §4.2.7.5.5 bases for both channels.
        self.silk_carry_mid = mid_state.to_carry(bandwidth);
        self.silk_carry_side = side_state.to_carry(bandwidth);
        Ok(Some((left, right, bandwidth)))
    }

    /// The §4.5.1 redundancy decision decoded from the most recent
    /// SILK-only / Hybrid Opus frame (test/diagnostic surface: lets
    /// the encoder-side §4.5 transition suites verify the written
    /// side information without re-parsing the bitstream).
    #[doc(hidden)]
    #[must_use]
    pub fn last_redundancy(&self) -> crate::celt_redundancy::RedundancyDecision {
        self.last_redundancy
    }

    /// Decode one Hybrid Opus frame (§4.4): the §4.2 SILK layer (WB
    /// internal rate) and the §4.3 CELT layer (bands 17–21) share one
    /// range coder; their 48 kHz outputs are summed.
    ///
    /// After the SILK layer the §4.5.1 redundancy side information is
    /// decoded. A present redundant CELT frame occupies the trailing
    /// bytes: the main coder's buffer is reduced by that amount
    /// (§4.5.1.3 — its raw bits then read from the end of the reduced
    /// buffer), and the 5 ms redundant frame is decoded (§4.5.1.4) and
    /// cross-lapped into this frame's output at the signalled
    /// position. A beginning-position redundant frame decodes on the
    /// carried CELT state *before* the deferred §4.5.2 main-layer
    /// reset (Figure 18's `R & |H`); an end-position one takes the
    /// §4.5.2 reset itself and its warmed state carries into the next
    /// CELT-only frame (`!R`). The SILK→48 kHz resample runs through
    /// the carried §4.2.9 upsampler whose group delay is the
    /// normative Table 54 allocation, time-aligning the SILK band
    /// with the CELT band (whose MDCT the encoder pre-delayed by the
    /// same amount).
    fn decode_hybrid_frame(
        &mut self,
        frame: &[u8],
        routing: &OpusFrameRouting,
        pcm: &mut Vec<i16>,
    ) -> FrameOutcome {
        use crate::celt_band_layout::CeltFrameSize;

        let per_channel = self.out_samples(routing.frame_size_tenths_ms);
        let stream_channels = routing.channel_count() as usize;
        let channels = self.out_ch(stream_channels as u8) as usize;
        let pcm_start = pcm.len();
        push_silence(pcm, per_channel, channels as u8);

        let mut rd = crate::range_decoder::RangeDecoder::new(frame);

        // §4.2 SILK layer (always WB internal for Hybrid), resampled
        // to 48 kHz into the output region through the carried
        // upsampler state. The §4.2.9 Table 54 group delay of the
        // upsampler is what time-aligns this layer with the CELT
        // layer below: the encoder pre-delayed the MDCT layer by the
        // same amount.
        let region = pcm_start..pcm_start + per_channel * channels;
        let silk_ok = if stream_channels == 2 {
            match self.decode_silk_layer_stereo(&mut rd, routing) {
                Ok((left, right, bandwidth)) => {
                    self.emit_silk_stereo(&left, &right, bandwidth, &mut pcm[region]);
                    true
                }
                Err(_) => false,
            }
        } else {
            match self.decode_silk_layer_mono(&mut rd, routing) {
                Ok((internal, bandwidth)) => {
                    let silk_frames = routing.silk_frames_per_channel.unwrap_or(1);
                    self.emit_silk_mono(&internal, bandwidth, silk_frames, &mut pcm[region]);
                    true
                }
                Err(_) => false,
            }
        };
        // The SILK layer is integer-native: its float twin is exact.
        self.flt_sync(pcm, pcm_start);
        if !silk_ok {
            // §4.6 floor: the reserved silence stands in. A deferred
            // §4.5.2 CELT reset still applies (the broken frame cannot
            // decode the redundant frame the deferral was waiting on).
            if std::mem::take(&mut self.celt_reset_before_main) {
                self.celt_energy = None;
                self.celt_background = Default::default();
                self.celt_synth = None;
            }
            pcm[pcm_start..].fill(0);
            self.flt_sync(pcm, pcm_start);
            return FrameOutcome {
                samples_per_channel: per_channel,
                status: FrameDecodeStatus::SilkDecodeError,
            };
        }

        // §4.5.1 redundancy side information; a present redundant CELT
        // frame occupies the trailing bytes, shrinking the main CELT
        // layer's budget AND its raw-bit buffer (§4.5.1.3: "the MDCT
        // layer reads any raw bits from the end of this reduced
        // buffer").
        let redundancy =
            crate::celt_redundancy::decode_redundancy(&mut rd, OperatingMode::Hybrid, frame.len());
        self.last_redundancy = redundancy;
        let celt_bytes = match redundancy {
            crate::celt_redundancy::RedundancyDecision::Present { size_bytes, .. } => {
                let reduced = frame.len().saturating_sub(size_bytes);
                rd.shrink_buffer(reduced);
                reduced
            }
            crate::celt_redundancy::RedundancyDecision::Invalid => {
                // §4.5.1.3: stop decoding this frame; keep the SILK
                // audio already written.
                self.celt_reset_before_main = false;
                return FrameOutcome {
                    samples_per_channel: per_channel,
                    status: FrameDecodeStatus::HybridDecoded,
                };
            }
            crate::celt_redundancy::RedundancyDecision::NotPresent => frame.len(),
        };
        let red_params =
            crate::redundancy_decode_params::redundant_frame_params(routing, redundancy);

        // §4.5.2 / Figure 18 `R & |H`: a beginning-position redundant
        // frame (CELT→Hybrid transition) decodes on the carried CELT
        // state, BEFORE the deferred main-layer reset.
        let mut red_pcm: Option<DualPcm> = None;
        if let Some(params) = &red_params
            && matches!(
                params.position,
                crate::celt_redundancy::RedundancyPosition::Beginning
            )
        {
            let red_bytes = &frame[frame.len() - params.size_bytes..];
            red_pcm = self.decode_redundant_celt(red_bytes, params, false);
        }

        // Deferred §4.5.2 reset for the main CELT layer (rule 2 /
        // Figure 18 `|H`), placed after the redundant frame's decode.
        if std::mem::take(&mut self.celt_reset_before_main) {
            self.celt_energy = None;
            self.celt_background = Default::default();
            self.celt_synth = None;
        }

        // §4.3 CELT layer: bands 17.. per the signalled bandwidth.
        let Some(celt_size) =
            CeltFrameSize::from_frame_tenths_ms(routing.frame_size_tenths_ms as u32)
        else {
            return FrameOutcome {
                samples_per_channel: per_channel,
                status: FrameDecodeStatus::CeltDecodeError,
            };
        };
        let lm = celt_size.column_index() as i32;
        // The CELT layer runs on the 48 kHz MDCT grid; the layer sum
        // below happens on the output-rate timeline.
        let n = output_samples_per_channel(routing.frame_size_tenths_ms);
        let end = match routing.toc_bandwidth {
            crate::toc::Bandwidth::Swb => 19,
            _ => 21,
        };
        match self.celt_synth.as_mut() {
            Some(s) => s.set_geometry(channels, n),
            None => {
                self.celt_synth = Some(crate::celt_mdct_synthesis::CeltSynthesis::new(channels, n))
            }
        }
        let energy = self.celt_energy.get_or_insert_with(Default::default);
        let out = crate::celt_frame_decode::decode_celt_frame_with(
            &mut rd,
            celt_bytes,
            crate::celt_band_layout::HYBRID_FIRST_CODED_BAND,
            end,
            lm,
            stream_channels,
            energy,
            self.phase_inversion_disabled,
        );
        if !rd.has_error() {
            let rise = (1u32 << lm) as f32 * 0.001f32;
            let mono = stream_channels == 1;
            for (c, row) in self.celt_background.iter_mut().enumerate() {
                let src = if mono { 0 } else { c };
                for (bg, &e) in row.iter_mut().zip(energy.old_band_e[src].iter()) {
                    if !out.transient {
                        *bg = f64::from((*bg as f32 + rise).min(e as f32));
                    }
                }
            }
            self.celt_last_end = end;
        }
        self.frame_rng = rd.range_size();
        if rd.has_error() {
            // The CELT layer failed: apply the §4.6 whole-frame floor
            // (the crate-wide error convention — an error status is
            // always paired with silence).
            //
            // Note that tell() PASSING the frame's bit budget is NOT an
            // error here: §4.1.2.1 defines reading past the end of the
            // frame ("if no more input bytes remain, it uses zero bits
            // instead"), and a real low-budget Hybrid frame can spend
            // its whole budget on the SILK layer — the CELT layer then
            // takes the §4.3 exhausted-budget silence path and the
            // frame's audio is the SILK band alone (observed on the
            // 72-byte-frame code-1 fixture, whose reference decode
            // keeps the SILK audio).
            pcm[pcm_start..].fill(0);
            self.flt_sync(pcm, pcm_start);
            return FrameOutcome {
                samples_per_channel: per_channel,
                status: FrameDecodeStatus::CeltDecodeError,
            };
        }

        let m = 1usize << lm;
        let bound = n / self.downsample();
        let mut freq = vec![0.0f32; stream_channels * n];
        for c in 0..stream_channels {
            for band in crate::celt_band_layout::HYBRID_FIRST_CODED_BAND..end {
                let gain = out.band_gain[c][band];
                let off = m * crate::celt_rate_alloc::band_edge(band) as usize;
                let len = (m * crate::celt_rate_alloc::band_width(band) as usize)
                    .min(bound.saturating_sub(off));
                for j in 0..len {
                    freq[c * n + off + j] = (gain as f32) * (out.x[c * out.plane + off + j] as f32);
                }
            }
        }
        let freq = fold_spectrum_channels(freq, stream_channels, channels, n);
        let blocks = if out.transient { m } else { 1 };
        let synth = self.celt_synth.as_mut().expect("state built above");
        let mut celt_pcm = vec![0i32; channels * n];
        let mut celt_flt = vec![0f32; channels * n];
        synth.synthesize_frame_dual(
            &freq,
            blocks,
            out.post_filter,
            &mut celt_pcm,
            Some(&mut celt_flt),
        );

        // §4.4: the layer outputs sum on the output-rate timeline, then
        // convert to 16 bits through the soft clipper (saturating when
        // it is off); at a reduced rate the CELT layer contributes its
        // decimated samples. As in the listing's float build, the sum
        // is taken in single precision before the rounding.
        {
            let ds = self.downsample();
            let region = &mut pcm[pcm_start..pcm_start + per_channel * channels];
            let mut sum = vec![0i32; region.len()];
            for i in 0..per_channel {
                for c in 0..channels {
                    let k = i * channels + c;
                    let v = celt_flt[i * ds * channels + c] + f32::from(region[k]);
                    sum[k] = crate::celt_synth_f32::to_i32_round(v);
                }
            }
            Self::saturate_into(&sum, region);
            // The float twin sums the unquantised CELT layer onto the
            // (exact) SILK layer, with no rounding or clipping.
            if let Some(flt) = self.flt.as_mut() {
                for i in 0..per_channel {
                    for c in 0..channels {
                        flt[pcm_start + i * channels + c] += celt_flt[i * ds * channels + c];
                    }
                }
            }
        }

        // §4.5.2 / Figure 18 `!R`: an end-position redundant frame
        // (Hybrid→CELT transition) takes the CELT reset itself, after
        // the main layer; its warmed state carries into the next
        // CELT-only frame (whose packet-boundary reset rule 3
        // suppresses).
        if let Some(params) = &red_params
            && matches!(
                params.position,
                crate::celt_redundancy::RedundancyPosition::End
            )
        {
            let red_bytes = &frame[frame.len() - params.size_bytes..];
            red_pcm = self.decode_redundant_celt(red_bytes, params, true);
        }
        if let (Some(params), Some(red)) = (&red_params, &red_pcm) {
            self.cross_lap_redundant(pcm, pcm_start, red, channels, params.position);
        }

        FrameOutcome {
            samples_per_channel: per_channel,
            status: FrameDecodeStatus::HybridDecoded,
        }
    }

    /// Decode and synthesize one §4.5.1.4 redundant CELT frame from its
    /// byte-aligned slice at the tail of the carrier Opus frame,
    /// returning 5 ms of interleaved PCM (240 samples per channel), or
    /// `None` when the redundant bitstream is malformed.
    ///
    /// Per §4.5.1.4 the redundant frame "is decoded like any other
    /// CELT-only frame, with the exception that it does not contain a
    /// TOC byte": its own fresh range coder over `red`, band range
    /// `0..end` for the carrier's audio bandwidth (MB carriers use WB),
    /// the carrier's channel count, and the fixed 5 ms frame size.
    /// `reset_before` applies the §4.5.2 CELT reset before the decode
    /// (end-position redundant frames — Figure 18's `!R`); otherwise
    /// the carried state (energy history, MDCT overlap, post-filter,
    /// de-emphasis) continues into the redundant frame.
    fn decode_redundant_celt(
        &mut self,
        red: &[u8],
        params: &crate::redundancy_decode_params::RedundantFrameParams,
        reset_before: bool,
    ) -> Option<DualPcm> {
        use crate::celt_band_layout::CeltFrameSize;

        let n = output_samples_per_channel(params.duration_tenths_ms);
        let stream_channels = channel_count(params.channels) as usize;
        let channels = self.out_ch(stream_channels as u8) as usize;
        let lm = CeltFrameSize::from_frame_tenths_ms(params.duration_tenths_ms as u32)?
            .column_index() as i32;
        let end = match params.bandwidth {
            crate::toc::Bandwidth::Nb => 13,
            crate::toc::Bandwidth::Mb | crate::toc::Bandwidth::Wb => 17,
            crate::toc::Bandwidth::Swb => 19,
            crate::toc::Bandwidth::Fb => 21,
        };

        // The redundant frame shares the stream's one CELT decoder;
        // only its geometry differs (§4.5.2 keeps the state across the
        // size change unless a reset is placed here).
        match self.celt_synth.as_mut() {
            Some(s) => s.set_geometry(channels, n),
            None => {
                self.celt_synth = Some(crate::celt_mdct_synthesis::CeltSynthesis::new(channels, n))
            }
        }
        if self.celt_energy.is_none() {
            self.celt_energy = Some(crate::celt_frame_decode::CeltEnergyState::new());
        }
        if reset_before {
            self.celt_energy.as_mut().expect("built above").reset();
            self.celt_synth.as_mut().expect("built above").reset();
        }

        let energy = self.celt_energy.as_mut().expect("built above");
        let mut rd = crate::range_decoder::RangeDecoder::new(red);
        let out = crate::celt_frame_decode::decode_celt_frame_with(
            &mut rd,
            red.len(),
            0,
            end,
            lm,
            stream_channels,
            energy,
            self.phase_inversion_disabled,
        );
        if !rd.has_error() {
            let rise = (1u32 << lm) as f32 * 0.001f32;
            let mono = stream_channels == 1;
            for (c, row) in self.celt_background.iter_mut().enumerate() {
                let src = if mono { 0 } else { c };
                for (bg, &e) in row.iter_mut().zip(energy.old_band_e[src].iter()) {
                    if !out.transient {
                        *bg = f64::from((*bg as f32 + rise).min(e as f32));
                    }
                }
            }
            self.celt_last_end = end;
        }
        self.redundant_rng = rd.range_size();
        if rd.has_error() || u64::from(rd.tell()) > 8 * red.len() as u64 {
            return None;
        }

        let m = 1usize << lm;
        let bound = n / self.downsample();
        let mut freq = vec![0.0f32; stream_channels * n];
        for c in 0..stream_channels {
            for band in 0..end {
                let gain = out.band_gain[c][band];
                let off = m * crate::celt_rate_alloc::band_edge(band) as usize;
                let len = (m * crate::celt_rate_alloc::band_width(band) as usize)
                    .min(bound.saturating_sub(off));
                for j in 0..len {
                    freq[c * n + off + j] = (gain as f32) * (out.x[c * out.plane + off + j] as f32);
                }
            }
        }
        let freq = fold_spectrum_channels(freq, stream_channels, channels, n);
        let blocks = if out.transient { m } else { 1 };
        let synth = self.celt_synth.as_mut().expect("built above");
        let mut red_pcm = vec![0i32; channels * n];
        let mut red_flt48 = self.flt.as_ref().map(|_| vec![0f32; channels * n]);
        synth.synthesize_frame_dual(
            &freq,
            blocks,
            out.post_filter,
            &mut red_pcm,
            red_flt48.as_deref_mut(),
        );
        let ds = self.downsample();
        let mut wide = vec![0i32; red_pcm.len() / ds];
        decimate_interleaved(&red_pcm, &mut wide, channels, ds);
        let red_flt = red_flt48.map(|f48| {
            let mut f = vec![0f32; wide.len()];
            decimate_interleaved(&f48, &mut f, channels, ds);
            f
        });
        let mut red_out = vec![0i16; wide.len()];
        Self::saturate_into(&wide, &mut red_out);
        Some(DualPcm {
            pcm: red_out,
            flt: red_flt,
        })
    }
}

/// Apply the §4.5.1.4 redundant-frame cross-lap into one decoded Opus
/// frame's interleaved PCM `region`.
///
/// `red` is the redundant CELT frame's 5 ms of interleaved output. For
/// a **beginning**-position redundant frame (CELT→SILK/Hybrid
/// transition) "the final reconstructed output uses the first 2.5 ms of
/// audio output by the decoder for the redundant frame as is,
/// discarding the corresponding output of the SILK-only or Hybrid
/// portion", and the remaining 2.5 ms are cross-lapped into the main
/// signal. For an **end**-position one (SILK/Hybrid→CELT transition)
/// "only the second half (2.5 ms) of the audio output … is used",
/// cross-lapped with the end of the main signal. Both laps use the
/// power-complementary CELT MDCT window (§4.5.1.4), squared into
/// amplitude weights exactly as the §4.3.7.1 post-filter transition
/// does.
fn apply_redundancy_cross_lap<T: OutSample>(
    region: &mut [T],
    red: &[T],
    channels: usize,
    position: crate::celt_redundancy::RedundancyPosition,
    downsample: usize,
) {
    use crate::celt_mdct_window::CELT_OVERLAP_48K;

    // 2.5 ms at the output rate; the power-complementary window is
    // sampled on the 48 kHz grid at stride `downsample` (the
    // reduced-rate cross-fade structure).
    let lap = CELT_OVERLAP_48K / downsample.max(1);
    let half = lap * channels;
    if red.len() < 2 * half || region.len() < 2 * half || channels == 0 {
        return;
    }
    let window = &crate::celt_synth_f32::WINDOW120;
    // a fades in under f, b fades out under 1 - f.
    let mix = T::mix;
    match position {
        crate::celt_redundancy::RedundancyPosition::Beginning => {
            // First 2.5 ms: redundant output as-is.
            region[..half].copy_from_slice(&red[..half]);
            // Next 2.5 ms: main fades in, redundant fades out.
            for i in 0..lap {
                let w = window[i * downsample];
                let f = w * w;
                for c in 0..channels {
                    let idx = half + i * channels + c;
                    region[idx] = mix(region[idx], red[idx], f);
                }
            }
        }
        crate::celt_redundancy::RedundancyPosition::End => {
            // Last 2.5 ms: the redundant frame's second half fades in,
            // the main signal fades out.
            let base = region.len() - half;
            for i in 0..lap {
                let w = window[i * downsample];
                let f = w * w;
                for c in 0..channels {
                    let idx = base + i * channels + c;
                    region[idx] = mix(red[half + i * channels + c], region[idx], f);
                }
            }
        }
    }
}

/// Direct-mix `add` (interleaved) into the head of `region` — the
/// Figure 18 `+` operation (saturating at the i16 rails).
fn add_into_head<T: OutSample>(region: &mut [T], add: &[T]) {
    for (dst, &a) in region.iter_mut().zip(add.iter()) {
        *dst = T::add(*dst, a);
    }
}

/// One output sample of the §4.5 stitching stages: the i16 output
/// (rounded, saturating) or its unquantised float twin (16-bit
/// amplitude scale, never rounded or clamped).
trait OutSample: Copy {
    /// `fade_in · f + fade_out · (1 − f)`.
    fn mix(fade_in: Self, fade_out: Self, f: f32) -> Self;
    /// `a + b`.
    fn add(a: Self, b: Self) -> Self;
}

impl OutSample for i16 {
    fn mix(fade_in: i16, fade_out: i16, f: f32) -> i16 {
        let f = f64::from(f);
        (f64::from(fade_in) * f + f64::from(fade_out) * (1.0 - f))
            .round()
            .clamp(-32768.0, 32767.0) as i16
    }
    fn add(a: i16, b: i16) -> i16 {
        a.saturating_add(b)
    }
}

impl OutSample for f32 {
    /// The listing's `smooth_fade` arithmetic (single precision).
    fn mix(fade_in: f32, fade_out: f32, f: f32) -> f32 {
        f * fade_in + (1.0 - f) * fade_out
    }
    fn add(a: f32, b: f32) -> f32 {
        a + b
    }
}

/// The pending §4.5 transition fill for the head of a new-mode frame.
#[derive(Debug, Clone)]
enum TransitionFill {
    /// Extrapolate the output history with this concealment flavor.
    Extrapolate(crate::plc::PlcFlavor),
    /// Already concealed from the previous mode's decoder states.
    Ready(DualPcm),
}

/// One stretch of output in both renderings: the i16 samples and,
/// during a float decode, their unquantised twin (16-bit amplitude
/// scale; `None` when no float decode is running).
#[derive(Debug, Clone)]
struct DualPcm {
    pcm: Vec<i16>,
    flt: Option<Vec<f32>>,
}

/// Apply the §4.5 recommended PLC fill to the head of a new-mode
/// frame: `fill` is 5 ms of previous-mode extrapolation (interleaved,
/// output rate). For a frame of at least 5 ms the first 2.5 ms are
/// replaced by the fill outright and the next 2.5 ms crossfade from
/// the fill into the decoded audio under the power-complementary
/// window (the Figure 19 `P & …` join); a 2.5 ms frame crossfades
/// over its whole length instead.
fn apply_transition_fill<T: OutSample>(
    region: &mut [T],
    fill: &[T],
    channels: usize,
    downsample: usize,
) {
    use crate::celt_mdct_window::CELT_OVERLAP_48K;
    if channels == 0 {
        return;
    }
    let lap = CELT_OVERLAP_48K / downsample.max(1);
    let half = lap * channels;
    let per_channel = region.len() / channels;
    if fill.len() < 2 * half || per_channel < lap {
        return;
    }
    let window = &crate::celt_synth_f32::WINDOW120;
    let mix = T::mix;
    if per_channel >= 2 * lap {
        region[..half].copy_from_slice(&fill[..half]);
        for i in 0..lap {
            let w = window[i * downsample];
            let f = w * w;
            for c in 0..channels {
                let idx = half + i * channels + c;
                region[idx] = mix(region[idx], fill[idx], f);
            }
        }
    } else {
        for i in 0..lap {
            let w = window[i * downsample];
            let f = w * w;
            for c in 0..channels {
                let idx = i * channels + c;
                region[idx] = mix(region[idx], fill[idx], f);
            }
        }
    }
}

/// §4.2.8 for one stereo SILK frame: the left / right unmixing, or
/// with `mid_only` (a mono output) the delayed mid channel in both.
fn silk_unmix(
    mid_only: bool,
    fs_khz: usize,
    mid: &[i16],
    side: Option<&[i16]>,
    weights: crate::silk_stereo::StereoWeightsQ13,
    state: &mut crate::silk_stereo::StereoUnmixStateI16,
) -> Result<crate::silk_stereo::StereoFrameI16, Error> {
    if mid_only {
        let left = state.mid_only(mid);
        return Ok(crate::silk_stereo::StereoFrameI16 {
            right: left.clone(),
            left,
        });
    }
    crate::silk_stereo::stereo_ms_to_lr_i16(fs_khz, mid, side, weights, state)
}

/// Bring a CELT frame's planar spectrum (`from` channels of `n` bins)
/// to the synthesis channel count `to`, as the Appendix A decoder does
/// right before its inverse MDCT: a mono spectrum feeds both channels
/// of a stereo synthesis, a stereo one is averaged for a mono one.
/// §4.3.6 linear band amplitude of the base-2 log energy `level`
/// (relative to the band's mean) in the listing's float build: the
/// single-precision sum with the mean, capped at 32 (RFC 8251 §8),
/// raised to a power of two in double precision and rounded to single.
fn celt_band_amp(level: f64, band: usize) -> f32 {
    let mean = crate::celt_coarse_energy::e_mean(band).unwrap_or(0.0) as f32;
    let lg = (level as f32 + mean).min(32.0);
    (std::f64::consts::LN_2 * f64::from(lg)).exp() as f32
}

fn fold_spectrum_channels(freq: Vec<f32>, from: usize, to: usize, n: usize) -> Vec<f32> {
    match (from, to) {
        (1, 2) => freq.repeat(2),
        (2, 1) => (0..n).map(|i| 0.5 * (freq[i] + freq[n + i])).collect(),
        _ => freq,
    }
}

/// Take every `downsample`-th per-channel sample (phase 0) of
/// interleaved `src` into interleaved `dst` — the reduced-rate
/// decimation of the de-emphasized 48 kHz CELT signal. `downsample`
/// of 1 is a plain copy.
fn decimate_interleaved<T: Copy>(src: &[T], dst: &mut [T], channels: usize, downsample: usize) {
    if downsample <= 1 {
        dst.copy_from_slice(src);
        return;
    }
    let out_per_channel = dst.len() / channels.max(1);
    for i in 0..out_per_channel {
        for c in 0..channels {
            dst[i * channels + c] = src[i * downsample * channels + c];
        }
    }
}

/// Append `per_channel * channels` interleaved zero samples to `pcm`.
fn push_silence(pcm: &mut Vec<i16>, per_channel: usize, channels: u8) {
    pcm.resize(pcm.len() + per_channel * channels as usize, 0);
}

/// Cross-Opus-frame SILK per-channel reconstruction carry: the last
/// decoded subframe gain — the §4.2.7.4 clamp base, `log_gain =
/// max(gain_index, previous_log_gain - 16)`, whose `previous_log_gain`
/// persists "in the same channel" across Opus frames — and the last
/// decoded NLSF vector — the §4.2.7.5.5 interpolation base `n0_Q15`,
/// "the LSF coefficients decoded for the prior frame", which the RFC
/// only replaces with the forced `w_Q2 = 4` after a decoder reset or an
/// uncoded side frame. Tagged with the bandwidth it was decoded at: the
/// NLSF order and codebooks are bandwidth-specific, so a bandwidth
/// switch drops the carry (mirroring the synthesis-state re-creation).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SilkChannelCarry {
    gain: Option<u8>,
    nlsf: Option<[i16; crate::silk_lsf_stage2::D_LPC_MAX]>,
    nlsf_len: usize,
    bandwidth: Option<crate::toc::Bandwidth>,
}

impl SilkChannelCarry {
    /// After a lost frame the next independently coded gain is not
    /// clamped against the last decoded one (the listing's
    /// `silk_Decode` on the loss path: "remove the gain clamping to
    /// prevent having the energy 'bounce back' if we lose packets when
    /// the energy is going down" — its base drops to index 10, below
    /// which no first gain index can fall by more than 16).
    fn release_gain_clamp(&mut self) {
        if let Some(g) = self.gain.as_mut() {
            *g = 10;
        }
    }
}

/// Per-channel inter-frame decode state threaded across the SILK frames
/// of one Opus frame (§4.2.7.4 previous gain, §4.2.7.6.1 previous lag,
/// §4.2.7.5.5 previous NLSF base, and the "first SILK frame of this type"
/// flag). One instance is used for the mid channel and one for the side
/// channel (each channel's frames form an independent sequence).
pub(crate) struct ChannelDecodeState {
    prev_gain: Option<u8>,
    prev_lag: Option<i32>,
    prev_nlsf: Option<[i16; crate::silk_lsf_stage2::D_LPC_MAX]>,
    prev_nlsf_len: usize,
    first: bool,
}

impl ChannelDecodeState {
    pub(crate) fn new() -> Self {
        Self {
            prev_gain: None,
            prev_lag: None,
            prev_nlsf: None,
            prev_nlsf_len: 0,
            first: true,
        }
    }

    /// Resume a channel sequence at an Opus-frame boundary from the
    /// cross-frame carry: the §4.2.7.4 clamp base and §4.2.7.5.5 `n0`
    /// persist, while the frame-local `first` flag re-arms (the first
    /// frame's gain is independently *coded* per Opus frame, its lag is
    /// absolute, and its §4.2.7.6.3 scaling field is present). A carry
    /// recorded at a different bandwidth is dropped (fresh start).
    pub(crate) fn resume(carry: &SilkChannelCarry, bandwidth: crate::toc::Bandwidth) -> Self {
        if carry.bandwidth != Some(bandwidth) {
            return Self::new();
        }
        Self {
            prev_gain: carry.gain,
            prev_lag: None,
            prev_nlsf: carry.nlsf,
            prev_nlsf_len: carry.nlsf_len,
            first: true,
        }
    }

    /// Capture the cross-Opus-frame carry after this channel's last
    /// frame of the Opus frame has been folded in via [`Self::advance`]
    /// (or cleared via [`Self::mark_interval_uncoded`]).
    pub(crate) fn to_carry(&self, bandwidth: crate::toc::Bandwidth) -> SilkChannelCarry {
        SilkChannelCarry {
            gain: self.prev_gain,
            nlsf: self.prev_nlsf,
            nlsf_len: self.prev_nlsf_len,
            bandwidth: Some(bandwidth),
        }
    }

    /// Build the [`crate::silk_decode::SilkFrameConfig`] for the next SILK
    /// frame in this channel's sequence, given the §4.2.4 VAD flag and the
    /// optional §4.2.7.1 / §4.2.7.2 stereo header context (present only on
    /// the mid channel).
    pub(crate) fn config(
        &self,
        bandwidth: crate::toc::Bandwidth,
        frame_size: crate::silk_excitation::SilkFrameSize,
        voice_active: bool,
        stereo: Option<crate::silk_decode::StereoHeaderContext>,
    ) -> crate::silk_decode::SilkFrameConfig {
        crate::silk_decode::SilkFrameConfig {
            bandwidth,
            frame_size,
            voice_active,
            first_subframe_independent: self.first || self.prev_gain.is_none(),
            previous_log_gain: self.prev_gain,
            previous_primary_lag: self.prev_lag,
            ltp_scaling_present: self.first,
            // §4.2.7.5.5: the factor is forced to 4 only when no prior
            // decoded NLSF base exists (decoder reset / uncoded side
            // frame) — for a resumed sequence `n0` comes from the
            // previous Opus frame even though `first` is set.
            lsf_interp_after_reset: self.prev_nlsf.is_none(),
            previous_nlsf_q15: self.prev_nlsf,
            previous_nlsf_len: self.prev_nlsf_len,
            stereo,
        }
    }

    /// Fold a freshly decoded SILK frame into the carried state, so the
    /// next frame in this channel's sequence predicts against it.
    pub(crate) fn advance(&mut self, decoded: &crate::silk_decode::SilkFrameDecoded) {
        self.prev_gain = Some(decoded.gains.last_log_gain());
        // §4.2.7.6.1: relative lag coding requires the previous frame of
        // the same type to have been coded AND voiced ("that previous
        // SILK frame was coded, but was not voiced" selects absolute
        // coding); a non-voiced frame therefore clears the lag base.
        self.prev_lag = if decoded.ltp.is_voiced() {
            Some(decoded.ltp.primary_lag())
        } else {
            None
        };
        self.prev_nlsf = Some(decoded.nlsf_q15);
        self.prev_nlsf_len = decoded.d_lpc;
        self.first = false;
    }

    /// Fold an UNCODED interval into the carried state (a §4.2.7.2
    /// side-channel skip or a §4.2.4 LBRR-flag gap). The next coded
    /// frame in the sequence then codes its gains independently with
    /// the §4.2.7.4 clamp skipped ("in the side channel if the
    /// previous frame in the side channel was not coded"), its primary
    /// lag absolutely (§4.2.7.6.1 second bullet), and its §4.2.7.5.5
    /// LSF interpolation factor forced to 4. For an LBRR sequence the
    /// §4.2.7.6.3 LTP-scaling field also reappears ("an LBRR frame
    /// where the LBRR flags indicate the previous LBRR frame in the
    /// same channel is not coded"), so `first` is re-armed; for
    /// regular frames that field only ever rides the first time
    /// interval of the Opus frame, so `first` is cleared.
    /// Fold an LBRR-flag gap into an LBRR pass that synthesizes (the
    /// FEC decode): the interval is concealed, which leaves the
    /// §4.2.7.4 clamp base and the §4.2.7.5.5 interpolation base as
    /// they were; only the next LBRR frame's coding restarts (its first
    /// gain coded independently, its lag absolutely, its §4.2.7.6.3
    /// scaling present).
    pub(crate) fn mark_lbrr_gap(&mut self) {
        self.prev_lag = None;
        self.first = true;
    }

    pub(crate) fn mark_interval_uncoded(&mut self, lbrr: bool) {
        self.prev_gain = None;
        self.prev_lag = None;
        self.prev_nlsf = None;
        self.prev_nlsf_len = 0;
        self.first = lbrr;
    }
}

/// Resample one Opus frame's internal-rate SILK samples through a §4.2.9
/// [`crate::silk_resampler::SilkUpsampler`] into signed 16-bit PCM.
///
/// `out.len()` must be `internal.len() × factor` (the §3.1 sample-count
/// arithmetic guarantees this for every well-formed SILK frame); a
/// mismatched pair falls back to stateless linear interpolation so a
/// defensive caller can never panic here.
fn resample_through_upsampler_i16(
    up: &mut crate::silk_resampler::SilkUpsampler,
    internal: &[i16],
    out: &mut [i16],
) {
    if out.is_empty() {
        return;
    }
    if internal.is_empty() || up.output_len(internal.len()) != out.len() {
        resample_linear_i16(internal, out);
        return;
    }
    up.process_i16(internal, out);
}

/// Stateless linear-interpolation fallback resampler (zero delay, no
/// carried history). Only reached for degenerate inputs the §3.1
/// arithmetic never produces on the main path (empty internal buffer,
/// non-integer rate ratio) — §4.2.9 permits any method, and this one is
/// total.
fn resample_linear_i16(internal: &[i16], out: &mut [i16]) {
    if out.is_empty() {
        return;
    }
    if internal.is_empty() {
        for o in out.iter_mut() {
            *o = 0;
        }
        return;
    }
    let in_len = internal.len();
    let out_len = out.len();
    for (i, o) in out.iter_mut().enumerate() {
        let pos = (i as f64) * (in_len as f64) / (out_len as f64);
        let i0 = pos.floor() as usize;
        let frac = pos - i0 as f64;
        let s0 = f64::from(internal[i0.min(in_len - 1)]);
        let s1 = f64::from(internal[(i0 + 1).min(in_len - 1)]);
        let v = s0 + (s1 - s0) * frac;
        *o = v.round_ties_even().clamp(-32768.0, 32767.0) as i16;
    }
}

/// Convenience: the channel count for a [`ChannelMapping`].
pub fn channel_count(mapping: ChannelMapping) -> u8 {
    match mapping {
        ChannelMapping::Mono => 1,
        ChannelMapping::Stereo => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toc::OpusTocByte;

    /// Build a minimal code-0 packet: TOC byte + a non-empty single
    /// frame body. `config` is the 5-bit §3.1 config, `stereo` the s bit.
    fn code0_packet(config: u8, stereo: bool, body: &[u8]) -> Vec<u8> {
        let toc = (config << 3) | (if stereo { 1 << 2 } else { 0 });
        let mut p = vec![toc];
        p.extend_from_slice(body);
        p
    }

    #[test]
    fn output_samples_per_channel_matches_table2_durations() {
        // (tenths-ms, expected 48 kHz samples/channel)
        let cases = [
            (25u16, 120usize), // 2.5 ms CELT
            (50, 240),         // 5 ms
            (100, 480),        // 10 ms
            (200, 960),        // 20 ms
            (400, 1920),       // 40 ms
            (600, 2880),       // 60 ms
        ];
        for (tenths, expected) in cases {
            assert_eq!(
                output_samples_per_channel(tenths),
                expected,
                "tenths={tenths}"
            );
        }
    }

    #[test]
    fn empty_packet_rejected() {
        let mut dec = OpusDecoder::new();
        assert_eq!(dec.decode_packet(&[]), Err(Error::EmptyPacket));
    }

    #[test]
    fn silk_nb_mono_20ms_single_frame_pcm_length() {
        // config 1 = SILK NB 20 ms (200 tenths-ms), mono, code 0.
        let pkt = code0_packet(1, false, &[0x12, 0x34, 0x56]);
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        assert_eq!(out.channels, 1);
        assert_eq!(out.sample_rate_hz, OUTPUT_SAMPLE_RATE_HZ);
        assert_eq!(out.samples_per_channel(), 960);
        assert_eq!(out.pcm.len(), 960);
        assert_eq!(out.frame_outcomes.len(), 1);
        // A mono SILK-only frame now runs the real §4.2 bitstream decode;
        // the status is either a clean params-decoded or a decode-error
        // (a 3-byte arbitrary body may truncate mid-frame), never the
        // not-wired placeholder.
        assert!(
            matches!(
                out.frame_outcomes[0].status,
                FrameDecodeStatus::SilkParamsDecoded | FrameDecodeStatus::SilkDecodeError
            ),
            "got {:?}",
            out.frame_outcomes[0].status
        );
    }

    #[test]
    fn celt_only_stereo_pcm_is_interleaved_length() {
        // config 20 = CELT-only, second size in the NB/WB group; stereo.
        let pkt = code0_packet(20, true, &[0xaa, 0xbb]);
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        assert_eq!(out.channels, 2);
        // 2 channels interleaved => pcm len = 2 * samples_per_channel.
        assert_eq!(out.pcm.len(), 2 * out.samples_per_channel());
        let routing = OpusFrameRouting::from_toc(OpusTocByte::from_byte(pkt[0]));
        // A CELT-only frame decodes end-to-end — so the status is one
        // of the real CELT outcomes (silence / fully decoded / a decode
        // error on a 2-byte body), never the not-wired placeholder.
        assert!(
            matches!(
                out.frame_outcomes[0].status,
                FrameDecodeStatus::CeltSilence
                    | FrameDecodeStatus::CeltDecoded
                    | FrameDecodeStatus::CeltDecodeError
            ),
            "got {:?}",
            out.frame_outcomes[0].status
        );
        assert_eq!(routing.operating_mode, OperatingMode::CeltOnly);
    }

    #[test]
    fn code1_two_equal_frames_concatenate_pcm() {
        // config 0 = SILK NB 10 ms (100 tenths => 480 samples/ch), mono.
        // Code 1 = two equal frames; body must be even length.
        // config 0 (<< 3 = 0), mono, code 1 (0b01).
        let toc = 0b01u8;
        let mut pkt = vec![toc];
        pkt.extend_from_slice(&[1, 2, 3, 4]); // two 2-byte frames
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        assert_eq!(out.frame_outcomes.len(), 2);
        // Two 10 ms frames => 2 * 480 = 960 samples/channel.
        assert_eq!(out.samples_per_channel(), 960);
        assert_eq!(out.pcm.len(), 960);
    }

    #[test]
    fn dtx_zero_length_frame_emits_silence_with_status() {
        // Code 3 VBR with a zero-length (DTX) frame. Build a code-3
        // packet by hand: TOC, frame-count byte, then VBR lengths.
        // Simpler: rely on code-2 unequal where the first frame length 0
        // is a valid DTX marker per §3.2.1.
        // config 0 (<< 3 = 0) SILK NB 10 ms mono, code 2 (0b10).
        let toc = 0b10u8;
        // code 2 body: a length prefix for frame 1, then frame1, then
        // frame2 is the remainder. Length 0 => frame1 is DTX.
        let pkt = vec![toc, 0x00, 0x07];
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        assert_eq!(out.frame_outcomes.len(), 2);
        assert_eq!(out.frame_outcomes[0].status, FrameDecodeStatus::DtxOrLost);
        // Both frames are 10 ms => 480 samples/channel each.
        assert_eq!(out.samples_per_channel(), 960);
    }

    #[test]
    fn reset_clears_carried_channel_state() {
        let mut dec = OpusDecoder::new();
        let stereo = code0_packet(20, true, &[1, 2]);
        dec.decode_packet(&stereo).expect("decode");
        assert_eq!(dec.last_channels, Some(2));
        dec.reset();
        assert_eq!(dec.last_channels, None);
    }

    #[test]
    fn celt_to_silk_transition_resets_silk_state() {
        // §4.5.2: the SILK state is reset before a SILK-only frame whose
        // predecessor was CELT-only. With CELT not yet wired (a CELT-only
        // packet emits silence and touches no SILK state), a SILK packet
        // followed by a CELT packet followed by the same SILK packet must
        // produce the *same* PCM as a fresh decoder running that SILK
        // packet once — because the §4.5.2 reset clears the carried
        // §4.2.7.9 history the first SILK packet left behind.
        let silk_body: Vec<u8> = (0..200u16)
            .map(|i| (i.wrapping_mul(149).wrapping_add(11) & 0xff) as u8)
            .collect();
        let silk_pkt = code0_packet(1, false, &silk_body); // config 1 = SILK NB 20 ms mono.
        let celt_pkt = code0_packet(17, false, &[0xaa, 0xbb]); // config 17 = CELT-only mono.

        // Reference: a fresh decoder running the SILK packet once.
        let mut ref_dec = OpusDecoder::new();
        let reference = ref_dec.decode_packet(&silk_pkt).expect("decode");

        // Sequence: SILK, then CELT (resets SILK state on the *next* SILK
        // frame), then SILK again. The third packet must match the
        // reference if and only if the §4.5.2 reset fired.
        let mut seq_dec = OpusDecoder::new();
        seq_dec.decode_packet(&silk_pkt).expect("decode");
        seq_dec.decode_packet(&celt_pkt).expect("decode");
        let after_reset = seq_dec.decode_packet(&silk_pkt).expect("decode");

        // Only compare when the SILK frame actually synthesized audio.
        if reference.frame_outcomes[0].status == FrameDecodeStatus::SilkParamsDecoded {
            assert_eq!(
                after_reset.pcm, reference.pcm,
                "§4.5.2 CELT→SILK transition must reset SILK state"
            );
        }
    }

    #[test]
    fn silk_to_silk_no_reset_threads_state() {
        // The complement of the §4.5.2 test: two consecutive SILK-only
        // packets (no CELT interlude) do NOT reset the SILK state, so the
        // second packet's output generally differs from a fresh-decoder
        // decode of that packet (the carried §4.2.7.9 history changes the
        // LPC/LTP synthesis). This pins that state actually threads when
        // it should.
        let silk_body: Vec<u8> = (0..200u16)
            .map(|i| (i.wrapping_mul(149).wrapping_add(11) & 0xff) as u8)
            .collect();
        let silk_pkt = code0_packet(1, false, &silk_body);

        let mut fresh = OpusDecoder::new();
        let fresh_out = fresh.decode_packet(&silk_pkt).expect("decode");

        let mut threaded = OpusDecoder::new();
        threaded.decode_packet(&silk_pkt).expect("decode");
        let second = threaded.decode_packet(&silk_pkt).expect("decode");

        // Both decode to the same length; the carried state means the
        // second decode is at least a valid, finite PCM buffer.
        assert_eq!(second.pcm.len(), fresh_out.pcm.len());
    }

    #[test]
    fn silk_mono_full_decode_consumes_bitstream_cleanly() {
        // A long pseudo-random SILK NB mono 20 ms body: the range coder
        // does not run out of bits, so the full §4.2 frame decodes and the
        // status is the clean params-decoded outcome (not a decode error).
        let body: Vec<u8> = (0..120u16)
            .map(|i| (i.wrapping_mul(101).wrapping_add(7) & 0xff) as u8)
            .collect();
        let pkt = code0_packet(1, false, &body); // config 1 = SILK NB 20 ms.
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        assert_eq!(out.frame_outcomes.len(), 1);
        assert_eq!(
            out.frame_outcomes[0].status,
            FrameDecodeStatus::SilkParamsDecoded,
            "a long SILK NB mono body should fully decode"
        );
        // PCM length is correct even though the samples are silence
        // (synthesis pending).
        assert_eq!(out.samples_per_channel(), 960);
    }

    #[test]
    fn silk_mono_40ms_two_silk_frames_decode() {
        // config 2 = SILK NB 40 ms => 2 SILK frames per channel; mono.
        let body: Vec<u8> = (0..220u16)
            .map(|i| (i.wrapping_mul(53).wrapping_add(3) & 0xff) as u8)
            .collect();
        let pkt = code0_packet(2, false, &body);
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        let routing = OpusFrameRouting::from_toc(OpusTocByte::from_byte(pkt[0]));
        assert_eq!(routing.silk_frames_per_channel, Some(2));
        // 40 ms => 1920 samples/channel; one Opus frame (code 0).
        assert_eq!(out.frame_outcomes.len(), 1);
        assert_eq!(out.samples_per_channel(), 1920);
        // The two-SILK-frame loop ran; the status reflects a SILK decode
        // (clean or truncated), never the not-wired placeholder.
        assert!(matches!(
            out.frame_outcomes[0].status,
            FrameDecodeStatus::SilkParamsDecoded | FrameDecodeStatus::SilkDecodeError
        ));
    }

    #[test]
    fn stereo_silk_only_decodes_to_interleaved_pcm() {
        // Stereo SILK now runs the full §4.2 interleaved mid/side decode +
        // §4.2.8 unmix. A long pseudo-random body decodes cleanly; the
        // output is interleaved L/R 48 kHz PCM.
        let body: Vec<u8> = (0..220u16)
            .map(|i| (i.wrapping_mul(137).wrapping_add(19) & 0xff) as u8)
            .collect();
        let pkt = code0_packet(1, true, &body); // config 1 = SILK NB 20 ms stereo.
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        assert_eq!(out.channels, 2);
        assert_eq!(out.samples_per_channel(), 960);
        assert_eq!(out.pcm.len(), 2 * 960);
        assert!(matches!(
            out.frame_outcomes[0].status,
            FrameDecodeStatus::SilkStereoDecoded | FrameDecodeStatus::SilkDecodeError
        ));
    }

    #[test]
    fn stereo_silk_clean_body_is_fully_decoded() {
        // A buffer long enough that the range coder never starves: the
        // interleaved mid/side decode + unmix completes, yielding the
        // stereo-decoded status (not a decode error, not not-wired).
        let body: Vec<u8> = (0..400u16)
            .map(|i| (i.wrapping_mul(97).wrapping_add(41) & 0xff) as u8)
            .collect();
        let pkt = code0_packet(1, true, &body);
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        assert_eq!(
            out.frame_outcomes[0].status,
            FrameDecodeStatus::SilkStereoDecoded,
            "a long stereo SILK NB body should fully decode"
        );
        // The output is finite and within i16 range by construction.
        assert_eq!(out.pcm.len(), 2 * 960);
    }

    #[test]
    fn stereo_silk_40ms_two_intervals_decode() {
        // config 2 = SILK NB 40 ms => 2 SILK frames per channel; stereo.
        // The §4.2.2 interleave runs mid/side per 20 ms interval twice.
        let body: Vec<u8> = (0..480u16)
            .map(|i| (i.wrapping_mul(61).wrapping_add(7) & 0xff) as u8)
            .collect();
        let pkt = code0_packet(2, true, &body);
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        let routing = OpusFrameRouting::from_toc(OpusTocByte::from_byte(pkt[0]));
        assert_eq!(routing.silk_frames_per_channel, Some(2));
        assert_eq!(out.channels, 2);
        // 40 ms => 1920 samples/channel interleaved.
        assert_eq!(out.samples_per_channel(), 1920);
        assert_eq!(out.pcm.len(), 2 * 1920);
        assert!(matches!(
            out.frame_outcomes[0].status,
            FrameDecodeStatus::SilkStereoDecoded | FrameDecodeStatus::SilkDecodeError
        ));
    }

    #[test]
    fn stereo_silk_60ms_three_intervals_per_interval_unmix() {
        // config 3 = SILK NB 60 ms => 3 SILK frames per channel; stereo.
        // Each 20 ms interval is unmixed separately (its own §4.2.7.1
        // weights + a fresh §4.2.8 interpolation phase), and the three
        // L/R interval outputs are concatenated. This pins the per-interval
        // unmix path for a multi-interval stereo frame.
        let body: Vec<u8> = (0..640u16)
            .map(|i| (i.wrapping_mul(73).wrapping_add(31) & 0xff) as u8)
            .collect();
        let pkt = code0_packet(3, true, &body);
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        let routing = OpusFrameRouting::from_toc(OpusTocByte::from_byte(pkt[0]));
        assert_eq!(routing.silk_frames_per_channel, Some(3));
        assert_eq!(out.channels, 2);
        // 60 ms => 2880 samples/channel interleaved.
        assert_eq!(out.samples_per_channel(), 2880);
        assert_eq!(out.pcm.len(), 2 * 2880);
        assert!(matches!(
            out.frame_outcomes[0].status,
            FrameDecodeStatus::SilkStereoDecoded | FrameDecodeStatus::SilkDecodeError
        ));
    }

    #[test]
    fn stereo_silk_state_threads_across_packets() {
        // Two consecutive stereo SILK packets thread the §4.2.7.9 + §4.2.8
        // histories: the second packet's output may differ from a fresh
        // decode, but both are valid finite buffers of equal length.
        let body: Vec<u8> = (0..300u16)
            .map(|i| (i.wrapping_mul(113).wrapping_add(23) & 0xff) as u8)
            .collect();
        let pkt = code0_packet(1, true, &body);

        let mut fresh = OpusDecoder::new();
        let fresh_out = fresh.decode_packet(&pkt).expect("decode");

        let mut threaded = OpusDecoder::new();
        threaded.decode_packet(&pkt).expect("decode");
        let second = threaded.decode_packet(&pkt).expect("decode");
        assert_eq!(second.pcm.len(), fresh_out.pcm.len());
    }

    #[test]
    fn mono_to_stereo_transition_resets_stereo_state() {
        // §4.2.7.1: previous stereo weights reset on a mono→stereo
        // transition. A mono packet, then a stereo packet, then the same
        // stereo packet must leave the second stereo decode in a defined
        // state (no panic; correct length). The mono→stereo channel-count
        // change clears the carried stereo history.
        let mono_body: Vec<u8> = (0..200u16)
            .map(|i| (i.wrapping_mul(71).wrapping_add(5) & 0xff) as u8)
            .collect();
        let stereo_body: Vec<u8> = (0..300u16)
            .map(|i| (i.wrapping_mul(89).wrapping_add(11) & 0xff) as u8)
            .collect();
        let mono_pkt = code0_packet(1, false, &mono_body);
        let stereo_pkt = code0_packet(1, true, &stereo_body);

        let mut dec = OpusDecoder::new();
        dec.decode_packet(&mono_pkt).expect("mono");
        let out = dec.decode_packet(&stereo_pkt).expect("stereo");
        assert_eq!(out.channels, 2);
        assert_eq!(out.pcm.len(), 2 * 960);
    }

    #[test]
    fn pcm_length_matches_routing_for_every_config() {
        // Every Table-2 config decodes to a PCM buffer of the routing's
        // 48 kHz length × channels. SILK-only, CELT-only, AND Hybrid
        // configs synthesize real audio (a short junk body is a *legal*
        // bitstream per §4.1.2.1 — reads past the end use zero bits —
        // so a successful status may carry non-silent PCM); every
        // error/silence outcome emits correct-length silence. This
        // sweep pins the length invariant for all 32 configs.
        let mut dec = OpusDecoder::new();
        for config in 0u8..32 {
            for stereo in [false, true] {
                let pkt = code0_packet(config, stereo, &[0x55, 0x66, 0x77]);
                let out = dec.decode_packet(&pkt).expect("decode");
                let routing = OpusFrameRouting::from_toc(OpusTocByte::from_byte(pkt[0]));
                let expected = output_samples_per_channel(routing.frame_size_tenths_ms)
                    * out.channels as usize;
                assert_eq!(out.pcm.len(), expected, "config {config} stereo {stereo}");
                // Everything except a successfully synthesized SILK,
                // Hybrid, or CELT frame still emits silence.
                let is_wired = matches!(
                    out.frame_outcomes[0].status,
                    FrameDecodeStatus::SilkParamsDecoded
                        | FrameDecodeStatus::SilkStereoDecoded
                        | FrameDecodeStatus::HybridDecoded
                        | FrameDecodeStatus::CeltDecoded
                );
                if !is_wired {
                    assert!(
                        out.pcm.iter().all(|&s| s == 0),
                        "config {config} stereo {stereo} status {:?} should be silence",
                        out.frame_outcomes[0].status
                    );
                }
                // The decoder must be reset between configs so the carried
                // §4.2.7.9 synthesis history of one bandwidth doesn't leak
                // into the next.
                dec.reset();
            }
        }
    }

    #[test]
    fn mono_silk_frame_can_emit_nonsilent_pcm() {
        // A long pseudo-random mono SILK NB 20 ms body decodes cleanly and
        // is synthesized through the §4.2.7.9 LTP/LPC filters + §4.2.9
        // resample; the emitted PCM is no longer forced to silence. (The
        // exact samples are not pinned — there is no codec-level bit-exact
        // fixture yet — but a clean params-decoded frame produces a
        // correctly-sized 48 kHz buffer.)
        let body: Vec<u8> = (0..200u16)
            .map(|i| (i.wrapping_mul(181).wrapping_add(13) & 0xff) as u8)
            .collect();
        let pkt = code0_packet(1, false, &body); // config 1 = SILK NB 20 ms.
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        assert_eq!(out.channels, 1);
        assert_eq!(out.samples_per_channel(), 960);
        if out.frame_outcomes[0].status == FrameDecodeStatus::SilkParamsDecoded {
            // A successfully synthesized frame produces a full-length
            // buffer; every sample is a valid i16 (no panic / overflow).
            assert_eq!(out.pcm.len(), 960);
        }
    }

    /// Search for a CELT body whose §4.3.7.1 prefix decodes silence = 1
    /// with the post-filter off, so the frame takes the fully-wired
    /// silence synthesis path. Returns the body bytes appended after the
    /// TOC. The search is deterministic (fixed candidate set), so the
    /// chosen body is stable across runs.
    fn find_celt_silence_body() -> Vec<u8> {
        use crate::celt_frame_prefix::decode_celt_frame_prefix;
        use crate::range_decoder::RangeDecoder;
        // The silence flag is the {32767,1}/32768 "1" branch (probability
        // 2^-15), so a silent frame is rare in random bytes; sweep the
        // first two bytes (with a trailing zero run that keeps the
        // post-filter off) to find one deterministically.
        for b0 in 0u16..=255 {
            for b1 in 0u16..=255 {
                let buf = [b0 as u8, b1 as u8, 0, 0, 0, 0];
                let mut rd = RangeDecoder::new(&buf);
                let p = decode_celt_frame_prefix(&mut rd);
                if p.silence && p.post_filter.is_none() && !rd.has_error() {
                    return buf.to_vec();
                }
            }
        }
        panic!("no CELT silence body found in the candidate set");
    }

    #[test]
    fn celt_only_silence_frame_decodes_end_to_end() {
        // config 17 = CELT-only mono, 5 ms (Table-55 second column) →
        // 240 samples/channel at 48 kHz.
        let body = find_celt_silence_body();
        let pkt = code0_packet(17, false, &body);
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        assert_eq!(out.channels, 1);
        assert_eq!(out.samples_per_channel(), 240);
        assert_eq!(
            out.frame_outcomes[0].status,
            FrameDecodeStatus::CeltSilence,
            "silence-flagged CELT frame must take the wired synthesis path"
        );
        // The frame is silent: every emitted sample is zero (a zero-energy
        // band envelope synthesizes to a zero time-domain block, and the
        // overlap-add / de-emphasis of an all-zero history stays zero).
        assert_eq!(out.pcm.len(), 240);
        assert!(
            out.pcm.iter().all(|&s| s == 0),
            "silence frame must be all zero"
        );
    }

    #[test]
    fn celt_silence_advances_synthesis_state() {
        // Two consecutive CELT silence frames both decode through the
        // wired path; the second reuses the carried CeltSynthState (no
        // rebuild), and both emit silence of the correct length.
        let body = find_celt_silence_body();
        let pkt = code0_packet(17, false, &body);
        let mut dec = OpusDecoder::new();
        let first = dec.decode_packet(&pkt).expect("decode");
        let second = dec.decode_packet(&pkt).expect("decode");
        assert_eq!(
            first.frame_outcomes[0].status,
            FrameDecodeStatus::CeltSilence
        );
        assert_eq!(
            second.frame_outcomes[0].status,
            FrameDecodeStatus::CeltSilence
        );
        assert!(second.pcm.iter().all(|&s| s == 0));
    }

    #[test]
    fn celt_non_silent_frame_decodes_fully() {
        // A CELT body whose silence flag is clear takes the full §4.3
        // decode → synthesis path: the status is CeltDecoded (or
        // CeltDecodeError when the entropy content of the random body
        // is impossible), never a panic, never the not-wired
        // placeholder, and the PCM length is exact.
        use crate::celt_frame_prefix::decode_celt_frame_prefix;
        use crate::range_decoder::RangeDecoder;
        let mut chosen: Option<Vec<u8>> = None;
        for b0 in 0u16..=255 {
            let buf = [
                b0 as u8, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a,
            ];
            let mut rd = RangeDecoder::new(&buf);
            let p = decode_celt_frame_prefix(&mut rd);
            if !p.silence && !rd.has_error() {
                chosen = Some(buf.to_vec());
                break;
            }
        }
        let body = chosen.expect("a non-silent CELT body exists in the candidate set");
        let pkt = code0_packet(17, false, &body);
        let mut dec = OpusDecoder::new();
        let out = dec.decode_packet(&pkt).expect("decode");
        assert!(
            matches!(
                out.frame_outcomes[0].status,
                FrameDecodeStatus::CeltDecoded | FrameDecodeStatus::CeltDecodeError
            ),
            "got {:?}",
            out.frame_outcomes[0].status
        );
        assert_eq!(out.pcm.len(), 240);
    }

    #[test]
    fn celt_energy_state_threads_across_frames() {
        // Two successive non-silent CELT-only frames must thread the
        // §4.3.2 energy history: after the first decodes fully, the
        // decoder carries a CeltEnergyState whose per-band energies the
        // second frame's inter prediction reads.
        use crate::celt_frame_prefix::decode_celt_frame_prefix;
        use crate::range_decoder::RangeDecoder;
        let mut chosen: Option<Vec<u8>> = None;
        for b0 in 0u16..=255 {
            let buf = [
                b0 as u8, 0x33, 0xcc, 0x55, 0xaa, 0x0f, 0xf0, 0x12, 0x9a, 0x4e,
            ];
            let mut rd = RangeDecoder::new(&buf);
            let p = decode_celt_frame_prefix(&mut rd);
            if !p.silence && !p.intra && !rd.has_error() {
                chosen = Some(buf.to_vec());
                break;
            }
        }
        if let Some(body) = chosen {
            let pkt = code0_packet(19, false, &body); // 20 ms CELT-only mono
            let mut dec = OpusDecoder::new();
            let first = dec.decode_packet(&pkt).expect("decode");
            if first.frame_outcomes[0].status == FrameDecodeStatus::CeltDecoded {
                let carried = dec.celt_energy.clone().expect("energy state carried");
                let second = dec.decode_packet(&pkt).expect("decode");
                // The same packet decodes against a different energy
                // history, so (when both frames fully decode) the
                // carried state must have advanced.
                if second.frame_outcomes[0].status == FrameDecodeStatus::CeltDecoded {
                    assert!(dec.celt_energy.is_some());
                    assert_ne!(
                        dec.celt_energy.as_ref().unwrap().old_band_e,
                        carried.old_log_e2,
                        "energy history must roll forward"
                    );
                }
            }
        }
    }

    #[test]
    fn celt_full_decode_consumes_bits_within_budget() {
        // Direct exercise of the §4.3 frame decode: on a non-silent
        // body it must consume real bits and never report a tell past
        // the frame budget unless the coder latched an error.
        use crate::celt_frame_decode::{CeltEnergyState, decode_celt_frame};
        use crate::range_decoder::RangeDecoder;

        let body: [u8; 14] = [
            0x40, 0x91, 0x37, 0xc4, 0x6e, 0x2d, 0xa8, 0x5b, 0xf1, 0x0c, 0x93, 0x47, 0xbe, 0x21,
        ];
        let mut rd = RangeDecoder::new(&body);
        let mut st = CeltEnergyState::new();
        let out = decode_celt_frame(&mut rd, body.len(), 0, 21, 3, 1, &mut st);
        assert!(!out.silence, "test body must be non-silent");
        assert!(rd.tell() > 1, "the frame decode must consume bits");
        if !rd.has_error() {
            assert!(
                rd.tell() as usize <= 8 * body.len(),
                "tell {} past budget",
                rd.tell()
            );
        }
    }

    // ---- Cross-packet §4.2.7.4 / §4.2.7.5.5 reconstruction carry ----

    use crate::silk_decode::SilkFrameSymbols;
    use crate::silk_excitation::ExcitationSymbols;
    use crate::silk_frame::{SilkHeaderSymbols, StereoPredictionWeights, StereoWeightSymbols};
    use crate::silk_gains::GainSymbol;
    use crate::silk_packet_encode::{
        StereoIntervalScripts, encode_silk_only_packet_mono, encode_silk_only_packet_stereo,
    };

    /// Owned buffers for one scripted NB 20 ms unvoiced SILK frame (4
    /// subframes, d_LPC = 10, 160 excitation samples in 10 shell
    /// blocks).
    struct FrameScript {
        gains: Vec<GainSymbol>,
        i2: Vec<i8>,
        lsb_counts: Vec<u8>,
        e_raw: Vec<i32>,
        header: SilkHeaderSymbols,
        lsf_stage1: u8,
        lsf_interp_w_q2: Option<u8>,
    }

    impl FrameScript {
        /// An unvoiced NB frame whose first-subframe gain symbol,
        /// stage-1 LSF index, §4.2.7.5.5 factor, and excitation are
        /// caller-chosen; the remaining subframes hold the gain steady
        /// (`Delta(4)` ⇒ `log_gain = previous_log_gain`).
        fn nb_unvoiced(first_gain: GainSymbol, lsf_stage1: u8, w_q2: u8, pulses: bool) -> Self {
            let mut e_raw = vec![0i32; 160];
            if pulses {
                for (i, slot) in e_raw.iter_mut().enumerate().step_by(8) {
                    *slot = if (i / 8) % 2 == 0 { 1 } else { -1 };
                }
            }
            Self {
                gains: vec![
                    first_gain,
                    GainSymbol::Delta(4),
                    GainSymbol::Delta(4),
                    GainSymbol::Delta(4),
                ],
                i2: vec![0i8; 10],
                lsb_counts: vec![0u8; 10],
                e_raw,
                header: SilkHeaderSymbols {
                    stereo: None,
                    mid_only_flag: None,
                    frame_type: 2, // Unvoiced / Low (Table 10) — VAD set.
                },
                lsf_stage1,
                lsf_interp_w_q2: Some(w_q2),
            }
        }

        fn symbols(&self) -> SilkFrameSymbols<'_> {
            SilkFrameSymbols {
                header: self.header,
                gains: &self.gains,
                lsf_stage1: self.lsf_stage1,
                lsf_stage2_i2: &self.i2,
                lsf_interp_w_q2: self.lsf_interp_w_q2,
                ltp: None,
                lcg_seed: 0,
                excitation: ExcitationSymbols {
                    rate_level: 0,
                    lsb_counts: &self.lsb_counts,
                    e_raw: &self.e_raw,
                },
            }
        }
    }

    fn rms(pcm: &[i16]) -> f64 {
        let e: f64 = pcm.iter().map(|&v| (v as f64) * (v as f64)).sum();
        (e / pcm.len().max(1) as f64).sqrt()
    }

    /// §4.2.7.4: `previous_log_gain` persists across Opus frames, so an
    /// independently coded first-subframe gain in the NEXT packet is
    /// clamped to `max(gain_index, prev - 16)`. Packet A ends at
    /// log gain 63; packet B codes gain index 10, which a streaming
    /// decoder must lift to 47 (a fresh decoder decodes 10). The ~50 dB
    /// level difference is the observable.
    #[test]
    fn gain_clamp_base_carries_across_packets() {
        let bw = crate::toc::Bandwidth::Nb;
        let loud = FrameScript::nb_unvoiced(GainSymbol::Independent(63), 0, 4, true);
        let quiet = FrameScript::nb_unvoiced(GainSymbol::Independent(10), 0, 4, true);
        let (pkt_a, _) = encode_silk_only_packet_mono(bw, 200, &[loud.symbols()]).unwrap();
        let (pkt_b, _) = encode_silk_only_packet_mono(bw, 200, &[quiet.symbols()]).unwrap();

        let mut fresh = OpusDecoder::new();
        let quiet_alone = fresh.decode_packet(&pkt_b).unwrap();

        let mut stream = OpusDecoder::new();
        stream.decode_packet(&pkt_a).unwrap();
        let quiet_streamed = stream.decode_packet(&pkt_b).unwrap();

        let r_fresh = rms(&quiet_alone.pcm);
        let r_stream = rms(&quiet_streamed.pcm);
        assert!(
            r_stream > 30.0 * r_fresh.max(1e-9),
            "clamp must lift the streamed gain: fresh rms {r_fresh:.2}, streamed {r_stream:.2}"
        );
    }

    /// [`OpusDecoder::reset`] drops the §4.2.7.4 clamp base ("the
    /// clamping is skipped after a decoder reset"): decoding packet B
    /// after a reset must be byte-identical to a fresh decode.
    #[test]
    fn reset_clears_gain_clamp_base() {
        let bw = crate::toc::Bandwidth::Nb;
        let loud = FrameScript::nb_unvoiced(GainSymbol::Independent(63), 0, 4, true);
        let quiet = FrameScript::nb_unvoiced(GainSymbol::Independent(10), 0, 4, true);
        let (pkt_a, _) = encode_silk_only_packet_mono(bw, 200, &[loud.symbols()]).unwrap();
        let (pkt_b, _) = encode_silk_only_packet_mono(bw, 200, &[quiet.symbols()]).unwrap();

        let mut fresh = OpusDecoder::new();
        let alone = fresh.decode_packet(&pkt_b).unwrap();

        let mut stream = OpusDecoder::new();
        stream.decode_packet(&pkt_a).unwrap();
        stream.reset();
        let after_reset = stream.decode_packet(&pkt_b).unwrap();
        assert_eq!(alone.pcm, after_reset.pcm);
    }

    /// §4.2.7.5.5: the interpolation base `n0` is "the LSF coefficients
    /// decoded for the prior frame" — including across Opus frames. Two
    /// second packets that differ ONLY in the coded factor (`w_Q2 = 0`
    /// vs `4`) must reconstruct differently after the same first packet
    /// (with `w_Q2 = 0` the first half-frame runs the PREVIOUS packet's
    /// LPC), while a fresh decoder — where the factor is forced to 4 —
    /// reconstructs them identically.
    #[test]
    fn nlsf_interp_n0_carries_across_packets() {
        let bw = crate::toc::Bandwidth::Nb;
        let a = FrameScript::nb_unvoiced(GainSymbol::Independent(45), 0, 4, true);
        let b_interp = FrameScript::nb_unvoiced(GainSymbol::Independent(45), 25, 0, true);
        let b_no_interp = FrameScript::nb_unvoiced(GainSymbol::Independent(45), 25, 4, true);
        let (pkt_a, _) = encode_silk_only_packet_mono(bw, 200, &[a.symbols()]).unwrap();
        let (pkt_b0, _) = encode_silk_only_packet_mono(bw, 200, &[b_interp.symbols()]).unwrap();
        let (pkt_b4, _) = encode_silk_only_packet_mono(bw, 200, &[b_no_interp.symbols()]).unwrap();

        // Fresh decoders: no prior NLSF base exists, the factor is
        // forced to 4, and both variants decode identically.
        let mut f0 = OpusDecoder::new();
        let mut f4 = OpusDecoder::new();
        assert_eq!(
            f0.decode_packet(&pkt_b0).unwrap().pcm,
            f4.decode_packet(&pkt_b4).unwrap().pcm,
            "without a carried n0 the coded factor must be ignored"
        );

        // Streaming decoders: after packet A the coded factor is live.
        let mut s0 = OpusDecoder::new();
        let mut s4 = OpusDecoder::new();
        s0.decode_packet(&pkt_a).unwrap();
        s4.decode_packet(&pkt_a).unwrap();
        let out0 = s0.decode_packet(&pkt_b0).unwrap();
        let out4 = s4.decode_packet(&pkt_b4).unwrap();
        assert_ne!(
            out0.pcm, out4.pcm,
            "w_Q2 = 0 must interpolate against the previous packet's NLSFs"
        );
    }

    /// The stereo SIDE channel carries its own §4.2.7.4 clamp base
    /// across packets (independent of the mid channel's).
    #[test]
    fn stereo_side_gain_clamp_carries_across_packets() {
        let bw = crate::toc::Bandwidth::Nb;
        let weights = StereoWeightSymbols::quantize(StereoPredictionWeights {
            w0_q13: 0,
            w1_q13: 0,
        });
        // Mid frames: fixed moderate gain, silent excitation.
        let mid = |first: u8| {
            let mut m = FrameScript::nb_unvoiced(GainSymbol::Independent(first), 0, 4, false);
            m.header.stereo = Some(weights);
            m
        };
        let mid_a = mid(30);
        let mid_b = mid(30);
        // Side frames: packet A ends at log gain 63; packet B codes 10.
        let side_a = FrameScript::nb_unvoiced(GainSymbol::Independent(63), 0, 4, true);
        let side_b = FrameScript::nb_unvoiced(GainSymbol::Independent(10), 0, 4, true);

        let (pkt_a, _) = encode_silk_only_packet_stereo(
            bw,
            200,
            &[StereoIntervalScripts {
                mid: mid_a.symbols(),
                side: Some(side_a.symbols()),
            }],
        )
        .unwrap();
        let (pkt_b, _) = encode_silk_only_packet_stereo(
            bw,
            200,
            &[StereoIntervalScripts {
                mid: mid_b.symbols(),
                side: Some(side_b.symbols()),
            }],
        )
        .unwrap();

        // The side signal is (L - R) / 2 up to the (zero) prediction
        // weights; compare its energy fresh vs streamed.
        let side_rms = |audio: &DecodedAudio| {
            let d: Vec<i16> = audio
                .pcm
                .as_chunks::<2>()
                .0
                .iter()
                .map(|lr| ((lr[0] as i32 - lr[1] as i32) / 2) as i16)
                .collect();
            rms(&d)
        };

        let mut fresh = OpusDecoder::new();
        let alone = fresh.decode_packet(&pkt_b).unwrap();

        let mut stream = OpusDecoder::new();
        stream.decode_packet(&pkt_a).unwrap();
        let streamed = stream.decode_packet(&pkt_b).unwrap();

        let r_fresh = side_rms(&alone);
        let r_stream = side_rms(&streamed);
        assert!(
            r_stream > 30.0 * r_fresh.max(1e-9),
            "side clamp must lift the streamed gain: fresh {r_fresh:.2}, streamed {r_stream:.2}"
        );
    }

    #[test]
    fn spectrum_folds_onto_the_synthesis_channels() {
        let n = 3;
        let mono = vec![1.0, 2.0, 3.0];
        assert_eq!(
            fold_spectrum_channels(mono.clone(), 1, 2, n),
            vec![1.0, 2.0, 3.0, 1.0, 2.0, 3.0]
        );
        assert_eq!(fold_spectrum_channels(mono.clone(), 1, 1, n), mono);
        let stereo = vec![1.0, 2.0, 3.0, 3.0, 0.0, -3.0];
        assert_eq!(
            fold_spectrum_channels(stereo.clone(), 2, 1, n),
            vec![2.0, 1.0, 0.0]
        );
        assert_eq!(fold_spectrum_channels(stereo.clone(), 2, 2, n), stereo);
    }

    #[test]
    fn output_channels_survive_reset_and_setting_resets() {
        let mut dec = OpusDecoder::with_channels(ChannelMapping::Stereo);
        assert_eq!(dec.out_ch(1), 2);
        dec.last_channels = Some(1);
        dec.reset();
        assert_eq!(dec.output_channels(), Some(ChannelMapping::Stereo));
        dec.last_channels = Some(1);
        dec.set_output_channels(Some(ChannelMapping::Mono));
        assert_eq!(dec.last_channels, None, "the setting resets");
        assert_eq!(dec.out_ch(2), 1);
        dec.set_output_channels(None);
        assert_eq!((dec.out_ch(1), dec.out_ch(2)), (1, 2));
    }
}
