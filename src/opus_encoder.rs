//! Unified streaming Opus encoder — RFC 6716 §2.1 knobs over the
//! crate's SILK-only / Hybrid / CELT-only packet arms, with the
//! **§4.5 configuration-switching machinery on the write side**:
//! bitrate-driven operating-mode and audio-bandwidth selection
//! (§2.1.1 / §2.1.3 — "by default, the reference encoder attempts to
//! make the best decision possible given the current bitrate"), and
//! the §4.5.3 Figure 18 **normative transitions with redundancy**:
//! an extra 5 ms redundant CELT frame is embedded in the last
//! SILK-only/Hybrid Opus frame before a transition to CELT (or a
//! SILK bandwidth / LP↔MDCT model change) and/or in the first one
//! after it, with the §4.5.2 encoder-side state placement mirroring
//! the decoder rule for rule:
//!
//! * one **CELT state** threads the whole stream: the CELT-only
//!   arm's, the Hybrid arm's, and every §4.5.1 redundant frame's —
//!   moved across arms at each switch so an end-position redundant
//!   frame's freshly-reset-then-warmed state (Figure 18 `!R`) is
//!   exactly what the following CELT-only / Hybrid frames continue
//!   from, and a beginning-position frame (`R`) continues the
//!   carried chain before the new mode's own reset (`|H`) lands;
//! * the **SILK analyzer state** carries across the WB SILK ↔ Hybrid
//!   transitions (which reset neither side per §4.5.2 rule 1) and is
//!   rebuilt fresh wherever the decoder resets or clears carries
//!   (from CELT-only, and on any SILK bandwidth change);
//! * transitions the encoder cannot make normative (a §2.1.9 DTX
//!   marker at the seam, redundancy disabled) fall back to the
//!   §4.5.3 Figure 19 recommended forms, which the decoder conceals.
//!
//! Because the §4.5.1 side information for a transition must ride in
//! the LAST old-configuration packet, configuration changes take
//! effect **one packet after** the knob moves: the packet coded when
//! a change is first observed is the transition carrier.
//!
//! With [`OpusEncoder::set_signal_adaptive`] the decision also takes
//! the §5 "type of signal (speech vs. music)" input from the crate's
//! own [`SignalAnalyser`]: the per-frame class selects a speech or a
//! music rate ladder under the application profile, and the analyser's
//! content-bandwidth estimate caps the coded bandwidth (§2.1.3 "the
//! best bandwidth decision possible given the current bitrate" — and
//! the content). Signal-driven changes are rate-limited to one per
//! [`SIGNAL_SWITCH_DWELL_MS`] on top of the analyser's own hysteresis
//! and go through exactly the same §4.5 transition machinery as
//! knob-driven ones, so every switch stays conformant.
//!
//! §2.1.2: stereo input below 11 kb/s is coded as **mono packets**
//! (the `(L+R)/2` downmix; stereo again from 12 kb/s — see
//! [`OpusEncoder::set_force_channels`]). The switch is an ordinary
//! configuration change: the carried CELT state converts the way the
//! decoder's does (no §4.5.2 reset applies), the SILK mid channel
//! continues as the mono one and back, and the stereo width fades
//! across the seam (§4.5: the encoder "SHOULD" vary it smoothly).
//!
//! §2.1.4 / §3.2: 40 and 60 ms packets are native single frames on
//! the SILK-only arm and **code-3 multi-frame packets** of 20 ms frames
//! on the CELT-only and Hybrid arms (two or three frames sharing one
//! TOC; a transition's §4.5.1 redundancy rides in the first or last
//! frame of the packet exactly as it would in a 20 ms packet; hard CBR
//! pads the code-3 framing itself).
//!
//! The SILK-only arms consume internal-rate PCM, so this module owns
//! the 48 kHz → 8/12/16 kHz decimators; their tap counts put each
//! SILK-only chain (decimator group delay + the decoder's §4.2.9
//! Table 54 resampler delay + the §4.2.8 delay) on the same
//! 120-sample / 2.5 ms stream timeline as the CELT MDCT overlap and
//! the Hybrid arm, so every mode switch is time-aligned at the
//! decoder's output.
//!
//! No external library source was consulted: every rule here is
//! transcribed from RFC 6716 §2.1, §4.5.1–§4.5.3 and §5
//! (`docs/audio/opus/rfc6716-opus.txt`).

use crate::Error;
use crate::celt_frame_encode::CeltEncoderState;
use crate::celt_mdct_window::CELT_OVERLAP_48K;
use crate::celt_packet_encode::{
    CeltEncoder, REDUNDANT_FRAME_MAX_BYTES, REDUNDANT_FRAME_MIN_BYTES, REDUNDANT_FRAME_SAMPLES,
    encode_redundant_celt_frame,
};
use crate::celt_redundancy::{RedundancyDecision, RedundancyPosition};
use crate::framing::OperatingMode;
use crate::hybrid_packet_encode::{
    Decimator48, HybridEncoderMono, HybridEncoderStereo, RedundancyPlan,
};
use crate::mode_transition_reset::{CeltResetPlacement, decide_state_resets};
use crate::packet_compose::{compose_packet, compose_packet_code3, pad_packet_to};
use crate::pcm_sample::PcmSample;
use crate::signal_analysis::{SignalAnalyser, SignalClass, SignalVerdict};
use crate::silk_encoder::{ChannelAnalyzer, DtxState, SilkEncoderMono, SilkEncoderStereo};
use crate::silk_stereo::StereoDownmixState;
use crate::toc::{Bandwidth, FrameCountCode, Mode, OpusTocByte};
use crate::vbr::{TransientPredetect, VbrRateControl};

/// VBR: extra bits granted to an MDCT-layer packet holding an onset,
/// as a fraction of the packet target (measured on the README's
/// quality matrix — see `elect_packet_bytes`).
const ONSET_BOOST_FRACTION: f64 = 0.5;

/// §3.2.1 maximum Opus frame payload.
const MAX_FRAME_BYTES: usize = 1275;

/// Stereo input is coded as mono packets (RFC 6716 §2.1.2) below this
/// stream bitrate, once it is coding stereo ones...
const MONO_BELOW_BPS: u32 = 11_000;

/// ...and goes back to stereo packets from this rate on once it is
/// coding mono ones (the 1 kb/s band between the two keeps whatever is
/// being coded, so a rate hovering at the threshold does not make the
/// stream flap between channel counts).
const STEREO_FROM_BPS: u32 = 12_000;

/// Under [`Application::Voip`], music the analyser detects keeps the
/// speech ladder below this stream bitrate and goes CELT-only from it
/// (see [`OpusEncoder::rate_ladder`]).
const VOIP_MUSIC_CELT_FROM_BPS: u32 = 28_000;

/// Under [`Application::Audio`], one-channel speech the analyser
/// detects takes CELT-only from this bitrate (SILK-only below; see
/// [`OpusEncoder::rate_ladder`]).
const AUDIO_MONO_SPEECH_MDCT_FROM_BPS: u32 = 16_000;

/// SILK-only bandwidth ladder, `(MB from, WB from)` on the effective
/// per-stream rate of [`OpusEncoder::decide`] (two-thirds of the
/// bitrate for stereo packets). Measured with the configuration forced
/// on the README's Voip matrix (hard CBR, mean of four input gains),
/// the wider SILK band buys LSD but pays more in segmental SNR and
/// noise-to-mask than it buys:
///
/// * mono at 16 kb/s, speech: MB 12.1 dB segmental SNR / 7.4 dB LSD /
///   8.0 dB noise-to-mask against WB's 9.8 / 6.0 / 8.6 dB (the
///   click-train and low-level clips side with MB too); at 20 kb/s the
///   two are within 0.5 dB on the combined score and WB stays;
/// * stereo at 24 kb/s, speech: MB 7.1 / 7.8 / 10.0 dB against WB's
///   5.4 / 6.6 / 10.9 dB. The old WB step there made stereo speech
///   lose 0.9 dB of segmental SNR from 20 to 24 kb/s; with MB it gains
///   0.8 dB. At 28–32 kb/s MB still leads on speech (segmental SNR
///   +1.6 dB) and ties WB over the whole speech-class set, so the
///   stereo SILK layer stays MB up to its Hybrid row; at 12–16 kb/s
///   NB and MB are within 0.6 dB and NB stays.
const SILK_MONO_MB_WB_FROM: (u32, u32) = (12_000, 20_000);
const SILK_STEREO_MB_WB_FROM: (u32, u32) = (12_000, 24_000);

/// Smallest electable code-0 packet (TOC + 2-byte CELT minimum).
const MIN_PACKET_BYTES: usize = 3;

/// Bits of the smallest mono SILK frame the floor encoding produces
/// (unvoiced, no pulses, the cheapest §4.2.7.5 index set; §4.2.7.3
/// frame type, §4.2.7.4 gains, §4.2.7.7 seed and the §4.2.7.8 rate
/// level plus a zero pulse count per shell block), with a few bits of
/// margin: `[20 ms, 10 ms] × [NB, MB, WB]`.
const SILK_FLOOR_BITS: [[usize; 3]; 2] = [[44, 48, 54], [32, 35, 38]];

/// Extra bits a stereo SILK frame interval costs at the floor (the
/// §4.2.7.1 weights and the §4.2.7.2 mid-only flag).
const SILK_FLOOR_STEREO_BITS: usize = 13;

/// Minimum spacing of signal-driven configuration changes (the
/// analyser's hysteresis already delays each decision by ~0.5 s; this
/// bounds the switch rate on content that keeps hovering at a class
/// boundary, e.g. speech over a music bed).
pub const SIGNAL_SWITCH_DWELL_MS: u32 = 1_500;

/// 48 kHz input history kept per channel for re-priming decimators at
/// a configuration switch (longest FIR is 177 taps).
const HIST48_SAMPLES: usize = 256;

/// Decimator tap counts per SILK bandwidth for the MONO SILK-only
/// arm, about twice the delay the decimator must contribute so that
/// it + the §4.2.9 resampler (NB ≈ 26, MB ≈ 33, WB ≈ 34 samples at
/// 48 kHz, rising toward each band edge) + the §4.2.8 one-sample
/// internal delay (6 / 4 / 3 at 48 kHz) lands on the 120-sample CELT
/// timeline; the taps themselves are designed against the resampler's
/// response (`hybrid_packet_encode::aligned_decimator_taps`). WB uses
/// the Hybrid arm's 165 taps so the WB SILK ↔ Hybrid transitions
/// share one input chain.
const fn mono_decim_taps(ratio: usize) -> usize {
    match ratio {
        6 => 177, // NB: 88 + 26 + 6 = 120
        4 => 167, // MB: 83 + 33 + 4 = 120
        _ => 165, // WB: 82 + 35 + 3 = 120
    }
}

/// Stereo SILK-only decimators are one internal sample shorter: the
/// §4.2.8 one-sample-lookahead hold (see [`SilkArmStereo`]) adds one
/// internal-rate sample of delay, repaid here.
const fn stereo_decim_taps(ratio: usize) -> usize {
    mono_decim_taps(ratio) - 2 * ratio
}

/// §2.1 application profile: steers the automatic §2.1.1/§2.1.3
/// mode-and-bandwidth decision (the split is this encoder's
/// documented freedom — RFC 6716 §2.1 leaves the policy to the
/// implementation and §2.1.1 pins the sweet spots).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Application {
    /// Speech-leaning: SILK-only up to wideband speech rates, Hybrid
    /// through the §2.1.1 "28-40 kbit/s FB speech" band, CELT above.
    /// With the signal-adaptive election on, music the analyser
    /// detects stays on this ladder below 28 kb/s and takes CELT from
    /// there.
    Voip,
    /// Music-leaning (the default): switches to Hybrid and CELT-only
    /// at lower rates than [`Self::Voip`].
    #[default]
    Audio,
    /// Always CELT-only (RFC 6716 §5's "restricted low-delay" demo
    /// mode): no SILK and no mode transitions.
    RestrictedLowDelay,
}

/// The knob settings [`OpusEncoder::decide`] reads besides the
/// analyser's verdict: bitrate, forced mode, forced bandwidth,
/// forced channel count, bandwidth ceiling, FEC, DTX, packet duration.
type KnobInputs = (
    u32,
    Option<Mode>,
    Option<Bandwidth>,
    Option<usize>,
    Bandwidth,
    bool,
    bool,
    u16,
);

/// One resolved stream configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamConfig {
    mode: Mode,
    bandwidth: Bandwidth,
    /// The packets carry two channels (§3.1 stereo flag).
    stereo: bool,
}

impl StreamConfig {
    fn operating_mode(self) -> OperatingMode {
        match self.mode {
            Mode::SilkOnly => OperatingMode::SilkOnly,
            Mode::Hybrid => OperatingMode::Hybrid,
            Mode::CeltOnly => OperatingMode::CeltOnly,
        }
    }

    /// Coded channels.
    fn channels(self) -> usize {
        1 + usize::from(self.stereo)
    }

    /// The SILK layer's internal bandwidth, when the mode has one.
    fn silk_bandwidth(self) -> Option<Bandwidth> {
        match self.mode {
            Mode::SilkOnly => Some(self.bandwidth),
            Mode::Hybrid => Some(Bandwidth::Wb),
            Mode::CeltOnly => None,
        }
    }
}

/// The 48 kHz → internal-rate ratio for a SILK bandwidth.
fn silk_ratio(bw: Bandwidth) -> usize {
    match bw {
        Bandwidth::Nb => 6,
        Bandwidth::Mb => 4,
        _ => 3,
    }
}

/// Mono SILK-only arm: encoder + input decimator.
#[derive(Debug, Clone)]
struct SilkArmMono {
    enc: SilkEncoderMono,
    decim: Decimator48,
}

/// Stereo SILK-only arm. `held` is the previous packet's final
/// decimated L/R pair: each packet encodes `[held | out[..n-1]]` with
/// `next_lr = out[n-1]`, giving [`SilkEncoderStereo::encode_packet`]
/// its exact §4.2.8 one-sample lookahead at the cost of one
/// internal-rate sample of delay (repaid by the shorter decimator —
/// see [`stereo_decim_taps`]).
#[derive(Debug, Clone)]
struct SilkArmStereo {
    enc: SilkEncoderStereo,
    decim_l: Decimator48,
    decim_r: Decimator48,
    held: (f32, f32),
}

/// The active per-mode packet arm.
#[derive(Debug, Clone)]
enum Arm {
    SilkMono(Box<SilkArmMono>),
    SilkStereo(Box<SilkArmStereo>),
    HybridMono(Box<HybridEncoderMono>),
    HybridStereo(Box<HybridEncoderStereo>),
    Celt(Box<CeltEncoder>),
}

/// Unified streaming Opus encoder: 48 kHz interleaved S16 in, one
/// Opus packet per [`Self::frame_samples`] samples per channel out.
///
/// See the module docs for the §4.5 transition machinery. Every knob
/// below only affects the encoder (§2.1: "any impact they have on
/// the bitstream is signaled in-band").
///
/// **Stereo input at very low rates is sent as mono packets** (RFC
/// 6716 §2.1.2): below 11 kb/s a stereo encoder codes the `(L+R)/2`
/// downmix with the TOC stereo flag clear, and from 12 kb/s it codes
/// stereo again (in between, the channel count in use stays). At such
/// rates a stereo frame spends nearly all of its bits on the two
/// channels' band energies, and one well-coded channel measures
/// better than two starved ones (see [`Self::set_force_channels`],
/// which also overrides the choice). Decoders that output each
/// packet's own channel count — [`crate::OpusDecoder::decode_packet`]
/// does by default — then return mono audio for those packets. For a
/// fixed layout open the decoder with
/// [`crate::OpusDecoder::with_channels`] (or call
/// [`crate::OpusDecoder::set_output_channels`]), which keeps each
/// output channel's state across the seams and matches the reference
/// decoder there; [`crate::DecodedAudio::into_channels`] is the
/// per-packet alternative. The registry decoder already outputs the
/// stream's channel count.
#[derive(Debug, Clone)]
pub struct OpusEncoder {
    channels: usize,
    application: Application,
    frame_tenths_ms: u16,
    bitrate_bps: u32,
    forced_mode: Option<Mode>,
    forced_bandwidth: Option<Bandwidth>,
    /// Forced coded channel count (`None` = by bitrate).
    forced_channels: Option<usize>,
    /// Ceiling on the automatically decided audio bandwidth: the
    /// signal's own band limit when the 48 kHz input was upsampled
    /// from a lower rate (§2.1.3 — there is nothing to code above the
    /// source's Nyquist frequency). `Fb` = no ceiling.
    max_bandwidth: Bandwidth,
    vbr: bool,
    constrained_vbr: bool,
    dtx: bool,
    fec: bool,
    loss_perc: u8,
    complexity: u8,
    redundancy: bool,
    tapset_election: bool,

    rc: VbrRateControl,
    /// Onset detector feeding the VBR election of the MDCT layer.
    predetect: TransientPredetect,
    cur: Option<StreamConfig>,
    arm: Option<Arm>,
    /// The stream's carried CELT state while the active arm is
    /// SILK-only (no CELT layer of its own); `None` until something
    /// warms it (a CELT/Hybrid arm handing over, or an end-position
    /// redundant frame's reset-then-encode).
    celt_carry: Option<CeltEncoderState>,
    /// A §4.5.1.2 beginning-position redundant frame is due in the
    /// next packet (the first one of the new configuration).
    begin_r_pending: bool,
    /// Its §4.5.1.3 size, fixed at the switch (the richer seam side).
    begin_r_bytes: usize,
    /// §4.5.2: the new Hybrid configuration's main-layer CELT reset
    /// is deferred until after the beginning-position redundant frame
    /// is coded (Figure 18 `R & |H`).
    reset_celt_after_begin_r: bool,
    /// §2.1.9 DTX driver for the CELT-only arm (the SILK-bearing
    /// arms carry their own).
    celt_dtx: DtxState,
    /// Recent raw 48 kHz input per channel (planar, oldest first) for
    /// re-priming decimators at a switch.
    hist48: Vec<Vec<f64>>,
    /// The bitrate the PREVIOUS packet was coded at: §4.5.1 redundant
    /// frames around a rate-driven transition are sized from the
    /// richer side of the seam (a downward switch would otherwise
    /// starve the redundancy below the concealment it replaces).
    prev_bitrate_bps: u32,
    /// The §5 signal-type input (`None` = bitrate-only election).
    signal: Option<SignalAnalyser>,
    /// Packets coded since the last configuration change.
    packets_since_switch: u32,
    /// The previous packet's knob-only decision and the knob settings
    /// behind it (signal-driven changes are the ones made while both
    /// stand still).
    prev_knob_target: Option<(StreamConfig, KnobInputs)>,
    /// Configuration changes the analyser (not a knob) caused.
    signal_switches: u32,
    /// Hybrid SILK-layer share.
    hybrid_silk_share: f64,
    /// The analyser found the current packet inactive (CELT DTX gate).
    celt_inactive: bool,
    /// §6 final range of the most recently encoded packet.
    final_range: u32,
    /// The packet being coded holds a frame suppressed because hard
    /// CBR could not fit it (padded, unlike a §2.1.9 DTX marker).
    forced_suppression: bool,
    /// The packet duration the current arm was built for; a
    /// [`Self::set_frame_tenths_ms`] since then re-frames the arm
    /// before the next packet.
    arm_packet_tenths: u16,
    /// The first stereo packet after mono ones is due: it fades the
    /// stereo width in (§4.5).
    width_fade_in: bool,
    /// Channel count of the most recent packet.
    last_coded_channels: Option<usize>,
}

impl OpusEncoder {
    /// New unified encoder: `channels` 1 or 2, at `bitrate_bps`
    /// (§2.1.1: 6 000..=510 000) with 20 ms packets.
    pub fn new(channels: usize, application: Application, bitrate_bps: u32) -> Result<Self, Error> {
        if !(1..=2).contains(&channels) {
            return Err(Error::MalformedPacket);
        }
        let bitrate_bps = bitrate_bps.clamp(6_000, 510_000);
        let frame_tenths_ms = 200;
        Ok(Self {
            channels,
            application,
            frame_tenths_ms,
            bitrate_bps,
            forced_mode: None,
            forced_bandwidth: None,
            forced_channels: None,
            max_bandwidth: Bandwidth::Fb,
            vbr: true,
            constrained_vbr: false,
            dtx: false,
            fec: false,
            loss_perc: 0,
            complexity: 4,
            redundancy: true,
            tapset_election: false,
            rc: Self::rate_control(bitrate_bps, frame_tenths_ms, false),
            predetect: TransientPredetect::new(channels),
            cur: None,
            arm: None,
            celt_carry: None,
            begin_r_pending: false,
            begin_r_bytes: 0,
            reset_celt_after_begin_r: false,
            celt_dtx: DtxState::default(),
            hist48: vec![Vec::new(); channels],
            prev_bitrate_bps: bitrate_bps,
            signal: None,
            packets_since_switch: 0,
            prev_knob_target: None,
            signal_switches: 0,
            hybrid_silk_share: crate::hybrid_packet_encode::HYBRID_SILK_SHARE,
            celt_inactive: false,
            final_range: 0,
            forced_suppression: false,
            arm_packet_tenths: frame_tenths_ms,
            width_fade_in: false,
            last_coded_channels: None,
        })
    }

    /// Share of a Hybrid packet's elected payload the WB SILK layer
    /// targets (see [`crate::hybrid_packet_encode::HYBRID_SILK_SHARE`]).
    pub fn set_hybrid_silk_share(&mut self, share: f64) {
        self.hybrid_silk_share = share.clamp(0.3, 0.9);
        match self.arm.as_mut() {
            Some(Arm::HybridMono(h)) => h.set_silk_share(self.hybrid_silk_share),
            Some(Arm::HybridStereo(h)) => h.set_silk_share(self.hybrid_silk_share),
            _ => {}
        }
    }

    /// Enable the signal-adaptive election (§5 "type of signal"):
    /// the encoder's own analyser classifies the input as speech or
    /// music and estimates its content bandwidth per frame, and the
    /// automatic mode / bandwidth decision follows (forced mode and
    /// bandwidth knobs still win; `RestrictedLowDelay` stays
    /// CELT-only). Off by default.
    pub fn set_signal_adaptive(&mut self, enabled: bool) {
        match (enabled, self.signal.is_some()) {
            (true, false) => self.signal = Some(SignalAnalyser::new(self.channels)),
            (false, true) => self.signal = None,
            _ => {}
        }
    }

    /// Whether the signal-adaptive election is on.
    #[must_use]
    pub fn signal_adaptive(&self) -> bool {
        self.signal.is_some()
    }

    /// The analyser's current verdict (class, probability, content
    /// bandwidth, features) when the adaptive election is on.
    #[must_use]
    pub fn signal_verdict(&self) -> Option<SignalVerdict> {
        self.signal.as_ref().map(SignalAnalyser::verdict)
    }

    /// Configuration changes the signal analyser caused so far.
    #[must_use]
    pub fn signal_switches(&self) -> u32 {
        self.signal_switches
    }

    /// Samples **per channel** consumed by one [`Self::encode_frame`].
    #[must_use]
    pub fn frame_samples(&self) -> usize {
        usize::from(self.frame_tenths_ms) * 48 / 10
    }

    /// Input channel count (the PCM layout [`Self::encode_frame`]
    /// takes). The packets may carry fewer: see
    /// [`Self::coded_channels`].
    #[must_use]
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Channel count of the packets being coded (the §3.1 TOC stereo
    /// flag): that of the most recent packet, or the one the first
    /// packet will have before any was coded. Equal to
    /// [`Self::channels`] except when stereo input is sent as mono
    /// packets (see [`Self::set_force_channels`]).
    #[must_use]
    pub fn coded_channels(&self) -> usize {
        self.last_coded_channels
            .unwrap_or_else(|| self.decide(None).channels())
    }

    /// Force the packets' channel count (`None`, the default =
    /// automatic). RFC 6716 §2.1.2 lets a stereo stream carry mono
    /// packets, "because the bitrate is too low to encode stereo with
    /// sufficient quality"; automatically, stereo input is coded as
    /// mono packets (the `(L+R)/2` downmix) below 11 kb/s, and goes
    /// back to stereo packets from 12 kb/s (in between, the channel
    /// count in use stays, so a rate hovering at the threshold does
    /// not flap). `Some(2)` keeps stereo packets at every rate;
    /// `Some(1)` always sends mono ones.
    ///
    /// A change takes effect one packet later, like every other
    /// configuration change, and the stereo width fades across the
    /// seam (§4.5). Every decoder handles the switch (§2.1.2: "When
    /// decoding a mono frame in a stereo decoder, the left and right
    /// channels are identical"); a decoder that outputs each packet's
    /// own channel count, like [`crate::OpusDecoder::decode_packet`],
    /// returns mono audio for mono packets. For a fixed layout open the
    /// decoder with [`crate::OpusDecoder::with_channels`] or call
    /// [`crate::OpusDecoder::set_output_channels`] (exact at the seams);
    /// [`crate::DecodedAudio::into_channels`] is the per-packet
    /// alternative.
    ///
    /// Fails for a count other than 1 or 2, or 2 on mono input.
    pub fn set_force_channels(&mut self, channels: Option<usize>) -> Result<(), Error> {
        if let Some(c) = channels
            && !(1..=self.channels).contains(&c)
        {
            return Err(Error::MalformedPacket);
        }
        self.forced_channels = channels;
        Ok(())
    }

    /// The forced channel count set by [`Self::set_force_channels`].
    #[must_use]
    pub fn force_channels(&self) -> Option<usize> {
        self.forced_channels
    }

    /// §2.1.1 target bitrate (clamped to 6 000..=510 000 b/s; takes
    /// effect from the next packet — with the §4.5 one-packet
    /// transition latency when it moves the mode/bandwidth decision).
    /// On stereo input it also decides whether the packets carry
    /// stereo (see [`Self::set_force_channels`]).
    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), Error> {
        self.bitrate_bps = bitrate_bps.clamp(6_000, 510_000);
        self.rc = Self::rate_control(self.bitrate_bps, self.frame_tenths_ms, self.constrained_vbr);
        Ok(())
    }

    /// §2.1.4 packet duration in tenths of a millisecond (25 / 50 /
    /// 100 / 200 / 400 / 600). 2.5 / 5 ms frames exist only in
    /// CELT-only mode, so they force it; 40 / 60 ms packets are single
    /// SILK frames on the SILK-only arm and §3.2 code-3 packets of two
    /// / three 20 ms frames on the CELT-only and Hybrid arms.
    pub fn set_frame_tenths_ms(&mut self, tenths: u16) -> Result<(), Error> {
        if !matches!(tenths, 25 | 50 | 100 | 200 | 400 | 600) {
            return Err(Error::MalformedPacket);
        }
        if matches!(tenths, 25 | 50)
            && matches!(self.forced_mode, Some(Mode::SilkOnly | Mode::Hybrid))
        {
            return Err(Error::MalformedPacket);
        }
        self.frame_tenths_ms = tenths;
        self.rc = Self::rate_control(self.bitrate_bps, tenths, self.constrained_vbr);
        Ok(())
    }

    /// Force the §3.1 operating mode (`None` = automatic §2.1.1
    /// selection). Must be compatible with the frame duration (see
    /// [`Self::set_frame_tenths_ms`]).
    pub fn set_mode(&mut self, mode: Option<Mode>) -> Result<(), Error> {
        if matches!(mode, Some(Mode::SilkOnly | Mode::Hybrid))
            && matches!(self.frame_tenths_ms, 25 | 50)
        {
            return Err(Error::MalformedPacket);
        }
        self.forced_mode = mode;
        Ok(())
    }

    /// Force the §2.1.3 audio bandwidth (`None` = automatic). The
    /// resolved mode clamps it to a codable one (SILK-only tops out
    /// at WB, Hybrid needs SWB/FB, CELT-only has no MB).
    pub fn set_bandwidth(&mut self, bandwidth: Option<Bandwidth>) {
        self.forced_bandwidth = bandwidth;
    }

    /// Cap the automatically decided audio bandwidth at `bandwidth`
    /// (default `Fb`, no cap). Used when the source signal is band
    /// limited by its sample rate — 8 / 12 / 16 / 24 kHz input carries
    /// nothing above NB / MB / WB / SWB (RFC 6716 §2.1.3 Table 1), so
    /// the encoder spends no bits on empty bands and elects the mode
    /// that suits the narrower signal. A forced bandwidth
    /// ([`Self::set_bandwidth`]) is not capped.
    pub fn set_max_bandwidth(&mut self, bandwidth: Bandwidth) {
        self.max_bandwidth = bandwidth;
    }

    /// The bandwidth ceiling set by [`Self::set_max_bandwidth`].
    pub fn max_bandwidth(&self) -> Bandwidth {
        self.max_bandwidth
    }

    /// §2.1.8 VBR (the default) vs. hard CBR (§3.2.5 code-3 padding
    /// to the exact per-packet byte target).
    pub fn set_vbr(&mut self, vbr: bool) {
        self.vbr = vbr;
        match self.arm.as_mut() {
            Some(Arm::SilkMono(a)) => a.enc.set_hard_ceiling(!vbr),
            Some(Arm::SilkStereo(a)) => a.enc.set_hard_ceiling(!vbr),
            Some(Arm::HybridMono(h)) => h.set_hard_ceiling(!vbr),
            Some(Arm::HybridStereo(h)) => h.set_hard_ceiling(!vbr),
            Some(Arm::Celt(_)) | None => {}
        }
    }

    /// §2.1.8 constrained VBR (bit-reservoir discipline).
    pub fn set_constrained_vbr(&mut self, constrained: bool) -> Result<(), Error> {
        self.constrained_vbr = constrained;
        self.rc = Self::rate_control(self.bitrate_bps, self.frame_tenths_ms, constrained);
        Ok(())
    }

    /// §2.1.9 discontinuous transmission on every arm.
    pub fn set_dtx(&mut self, dtx: bool) {
        self.dtx = dtx;
        self.celt_dtx.enabled = dtx;
        self.celt_dtx.reset();
        match self.arm.as_mut() {
            Some(Arm::SilkMono(a)) => a.enc.set_dtx(dtx),
            Some(Arm::SilkStereo(a)) => a.enc.set_dtx(dtx),
            Some(Arm::HybridMono(h)) => h.set_dtx(dtx),
            Some(Arm::HybridStereo(h)) => h.set_dtx(dtx),
            Some(Arm::Celt(_)) | None => {}
        }
    }

    /// §2.1.7 in-band FEC (§4.2.5 LBRR) on the SILK-bearing arms.
    pub fn set_fec(&mut self, fec: bool) {
        self.fec = fec;
        match self.arm.as_mut() {
            Some(Arm::SilkMono(a)) => a.enc.set_fec(fec),
            Some(Arm::SilkStereo(a)) => a.enc.set_fec(fec),
            Some(Arm::HybridMono(h)) => h.set_fec(fec),
            Some(Arm::HybridStereo(h)) => h.set_fec(fec),
            Some(Arm::Celt(_)) | None => {}
        }
    }

    /// §2.1.7 expected packet-loss percentage (shapes LBRR).
    pub fn set_packet_loss_perc(&mut self, loss_perc: u8) {
        self.loss_perc = loss_perc.min(100);
        match self.arm.as_mut() {
            Some(Arm::SilkMono(a)) => a.enc.set_packet_loss_perc(self.loss_perc),
            Some(Arm::SilkStereo(a)) => a.enc.set_packet_loss_perc(self.loss_perc),
            Some(Arm::HybridMono(h)) => h.set_packet_loss_perc(self.loss_perc),
            Some(Arm::HybridStereo(h)) => h.set_packet_loss_perc(self.loss_perc),
            Some(Arm::Celt(_)) | None => {}
        }
    }

    /// §2.1.5 complexity rung (0..=10) on every arm.
    pub fn set_complexity(&mut self, complexity: u8) {
        self.complexity = complexity.min(10);
        match self.arm.as_mut() {
            Some(Arm::SilkMono(a)) => a.enc.set_complexity(self.complexity),
            Some(Arm::SilkStereo(a)) => a.enc.set_complexity(self.complexity),
            Some(Arm::HybridMono(h)) => h.set_complexity(self.complexity),
            Some(Arm::HybridStereo(h)) => h.set_complexity(self.complexity),
            Some(Arm::Celt(c)) => c.set_complexity(self.complexity),
            None => {}
        }
    }

    /// §5.3.1 tapset election on the CELT-only arm (three trial
    /// encodes + mirror decodes per pre-filter-firing frame; carried
    /// across mode switches and re-applied whenever the CELT arm is
    /// rebuilt).
    pub fn set_tapset_election(&mut self, enabled: bool) {
        self.tapset_election = enabled;
        if let Some(Arm::Celt(c)) = self.arm.as_mut() {
            c.set_tapset_election(enabled);
        }
    }

    /// Enable / disable the §4.5.1 transition side information
    /// (default on). Off, configuration switches use the §4.5.3
    /// Figure 19 non-normative forms (decoder-side concealment fills
    /// the seam).
    pub fn set_transition_redundancy(&mut self, redundancy: bool) {
        self.redundancy = redundancy;
    }

    /// The §4.5.1.3 redundant-frame size: about 5 ms worth of the
    /// richer of the current and previous packets' target bitrates
    /// (see [`Self::prev_bitrate_bps`]), in the codable range.
    fn redundant_frame_bytes(&self) -> usize {
        (self.bitrate_bps.max(self.prev_bitrate_bps) as usize / 1600)
            .clamp(REDUNDANT_FRAME_MIN_BYTES, REDUNDANT_FRAME_MAX_BYTES)
    }

    /// Resolve the §2.1.1 / §2.1.3 configuration for the current
    /// knobs (see [`Application`]) and, when given, the analyser's
    /// verdict. Pure in its inputs: the decision only moves when a
    /// knob or the verdict does.
    fn decide(&self, verdict: Option<SignalVerdict>) -> StreamConfig {
        let stereo = self.decide_stereo();
        // Stereo spends bits on the second channel; compare on an
        // effective per-stream rate so stereo switches up later.
        let eff = if stereo {
            self.bitrate_bps.saturating_mul(2) / 3
        } else {
            self.bitrate_bps
        };
        let class = verdict.map_or(SignalClass::Unknown, |v| v.class);
        let analysed = verdict.is_some();
        // The content-bandwidth cap applies once the analyser has
        // decided a class AND its hold-down memory has heard a full
        // window of active input (sparse content — a fricative every
        // few syllables — must have had its chance to register);
        // before that a stream opening on a narrowband onset would
        // start capped and pay a §4.5 bandwidth transition (plus the
        // immediate raise) a few packets in.
        let cap = verdict
            .filter(|v| {
                v.class != SignalClass::Unknown
                    && v.active_blocks >= crate::signal_analysis::BANDWIDTH_HOLD_BLOCKS
            })
            .map_or(Bandwidth::Fb, |v| v.bandwidth);
        // The input-rate ceiling applies from the first packet on.
        let cap = if Self::bw_rank(self.max_bandwidth) < Self::bw_rank(cap) {
            self.max_bandwidth
        } else {
            cap
        };
        let celt_only_duration = matches!(self.frame_tenths_ms, 25 | 50);
        let mut mode = self.forced_mode.unwrap_or_else(|| {
            if celt_only_duration || self.application == Application::RestrictedLowDelay {
                Mode::CeltOnly
            } else {
                let (hybrid_at, celt_at) = self.rate_ladder(class, analysed);
                // The MDCT-first rows compare the stream's total rate
                // (they are not a per-channel budget question).
                let eff = if celt_at == 0 { self.bitrate_bps } else { eff };
                if eff < hybrid_at {
                    Mode::SilkOnly
                } else if eff < celt_at {
                    Mode::Hybrid
                } else {
                    Mode::CeltOnly
                }
            }
        });
        // Hybrid codes only what lies above 8 kHz in its CELT layer:
        // content capped at WB or below has nothing for it, so the
        // automatic decision falls back to the WB arm of the class.
        if mode == Mode::Hybrid
            && self.forced_mode.is_none()
            && matches!(cap, Bandwidth::Nb | Bandwidth::Mb | Bandwidth::Wb)
        {
            mode = if class == SignalClass::Music && !self.voip_holds_lp() {
                Mode::CeltOnly
            } else {
                Mode::SilkOnly
            };
        }
        let bandwidth = match mode {
            Mode::SilkOnly => self.silk_fit_bandwidth(
                stereo,
                match self.forced_bandwidth {
                    Some(Bandwidth::Nb) => Bandwidth::Nb,
                    Some(Bandwidth::Mb) => Bandwidth::Mb,
                    Some(_) => Bandwidth::Wb,
                    None => {
                        let (mb_from, wb_from) = if stereo {
                            SILK_STEREO_MB_WB_FROM
                        } else {
                            SILK_MONO_MB_WB_FROM
                        };
                        let ladder = if eff < mb_from {
                            Bandwidth::Nb
                        } else if eff < wb_from {
                            Bandwidth::Mb
                        } else {
                            Bandwidth::Wb
                        };
                        match cap {
                            Bandwidth::Nb => Bandwidth::Nb,
                            Bandwidth::Mb if ladder != Bandwidth::Nb => Bandwidth::Mb,
                            _ => ladder,
                        }
                    }
                },
            ),
            Mode::Hybrid => match self.forced_bandwidth {
                Some(Bandwidth::Fb) => Bandwidth::Fb,
                Some(_) => Bandwidth::Swb,
                // FB at every rate unless the content stops at SWB.
                // Measured against SWB on the README's Voip matrix
                // (Hybrid forced, 24 kb/s mono, mean of four input
                // gains): speech LSD 4.1 → 3.1 dB, noise 6.7 → 3.7
                // dB, music 5.0 → 4.8 dB, with segmental SNR and the
                // noise-to-mask figure within 0.1 dB on speech and
                // music (noise: 0.8 dB less segmental SNR); the
                // click-train signal alone loses 0.3–0.4 dB.
                None => {
                    if cap == Bandwidth::Swb {
                        Bandwidth::Swb
                    } else {
                        Bandwidth::Fb
                    }
                }
            },
            Mode::CeltOnly => match self.forced_bandwidth {
                Some(Bandwidth::Nb) => Bandwidth::Nb,
                Some(Bandwidth::Mb) | Some(Bandwidth::Wb) => Bandwidth::Wb,
                Some(bw) => bw,
                None => {
                    // The MDCT layer's bandwidth follows the stream's
                    // total rate, mono or stereo alike. Measured on
                    // the README's quality matrix with the bandwidth
                    // forced: each step up costs 0–0.5 dB of
                    // segmental SNR and wins 1–10 dB of log-spectral
                    // distance (speech 12 kb/s: 4.7 dB at WB, 3.4 at
                    // SWB, 2.7 at FB; music 16 kb/s: 4.4 / 3.1 / 2.9;
                    // noise 16 kb/s: 16.1 / 5.7 / 1.6), because the
                    // bands above the cut cost little more than their
                    // energy. Narrowband never pays (8 kb/s speech:
                    // 9.3 dB at NB, 5.2 at WB, same segmental SNR) —
                    // nor on the mono packets of stereo input at 6–8
                    // kb/s: against WB, NB gains 0–1 dB of segmental
                    // SNR and 0.7–1.3 dB of noise-to-mask ratio, and
                    // loses 3.7–11 dB of LSD (speech 6.3 → 10.0, music
                    // 6.8 → 11.6, noise 16.9 → 28.0, sweep 15.6 →
                    // 23.9 dB at 6 kb/s).
                    let ladder = if self.bitrate_bps < 10_000 {
                        Bandwidth::Wb
                    } else if self.bitrate_bps < 16_000 {
                        Bandwidth::Swb
                    } else {
                        Bandwidth::Fb
                    };
                    // CELT has no MB row: MB content codes as WB.
                    let cap = if cap == Bandwidth::Mb {
                        Bandwidth::Wb
                    } else {
                        cap
                    };
                    if Self::bw_rank(cap) < Self::bw_rank(ladder) {
                        cap
                    } else {
                        ladder
                    }
                }
            },
        };
        StreamConfig {
            mode,
            bandwidth,
            stereo,
        }
    }

    /// Whether the packets carry stereo (§2.1.2: "it is desirable to
    /// encode a stereo input stream in mono ... because the bitrate is
    /// too low to encode stereo with sufficient quality").
    ///
    /// Stereo input goes to mono packets below [`MONO_BELOW_BPS`] and
    /// back to stereo ones from [`STEREO_FROM_BPS`] (in between, the
    /// current channel count stays). Measured on 6 s stereo speech,
    /// music, noise and a −12 dBFS sweep against the stereo source
    /// (the mono decode upmixed), stereo vs. mono packets:
    ///
    /// * at 6–8 kb/s the stereo MDCT frame spends nearly all its bits
    ///   on the two channels' band energies: mono packets cut the
    ///   noise-to-mask figure by 1–10 dB (sweep 8 kb/s 17.1 → 6.6 dB,
    ///   music 13.7 → 11.3 dB), lift segmental SNR by 1–5 dB on
    ///   music, noise and tones, and take the tonal overshoot down
    ///   (sweep peaks 4.0× → 2.2× the input, no samples clipped); on
    ///   the LP layer the noise-to-mask figure drops 0.5–3 dB with
    ///   segmental SNR up to 1.5 dB better;
    /// * at 10 kb/s mono still wins every figure on music and noise,
    ///   on LP-coded speech and on MDCT-coded tones; LP-coded tones
    ///   keep 3 dB more segmental SNR in stereo but 2 dB more
    ///   noise-to-mask, and on MDCT-coded speech the figures split;
    /// * from 12 kb/s stereo packets win segmental SNR on speech and
    ///   tones (by 1–4 dB) and keep the stereo image, which mono
    ///   packets lose (a panned voice pair: 0.7 dB of inter-channel
    ///   level error with stereo packets, 4.8 dB with mono ones).
    ///
    /// [`Self::set_force_channels`] overrides the decision.
    fn decide_stereo(&self) -> bool {
        if self.channels == 1 {
            return false;
        }
        if let Some(forced) = self.forced_channels {
            return forced == 2;
        }
        let stereo_now = self.cur.is_none_or(|c| c.stereo);
        if stereo_now {
            self.bitrate_bps >= MONO_BELOW_BPS
        } else {
            self.bitrate_bps >= STEREO_FROM_BPS
        }
    }

    /// The (Hybrid-from, CELT-from) rate thresholds for the signal
    /// class under the current knobs.
    ///
    /// Speech follows §2.1.1's sweet spots — the LP
    /// layer through the WB speech band, Hybrid across the "28–40
    /// kbit/s FB speech" band, CELT above — with the Voip profile
    /// holding the LP layer longer, and in-band FEC and DTX (LP-layer
    /// features, §2.1.7 / §2.1.9: redundancy, comfort noise and a
    /// concealment every decoder reproduces) keeping that ladder
    /// whatever else is set.
    ///
    /// Under the Voip profile the analyser biases the decision rather
    /// than overriding the profile: below [`VOIP_MUSIC_CELT_FROM_BPS`]
    /// music follows the speech ladder, and from it music takes the
    /// MDCT layer. Everything a Voip stream is fed is presumed speech
    /// until the rate makes a wrong music verdict cheap: on the
    /// README's matrix the analyser calls low-level speech music on
    /// 100 % of its decided frames and the two-talker stereo speech
    /// clip on 43 %, and the MDCT layer at 12–24 kb/s is no place for
    /// speech. The cost on music is real and measured (mono music at
    /// 16 kb/s, mean of four input gains: segmental SNR 13.5 → 7.4 dB
    /// and LSD 3.7 → 8.8 dB against the MDCT layer, noise-to-mask 8.4 →
    /// 7.9 dB). Hybrid for the music verdict at 16–24 kb/s was measured
    /// too and rejected: it cuts LSD on every clip the analyser calls
    /// music, but on the combined score (segmental SNR minus LSD minus
    /// noise-to-mask) it loses 0.8–3.2 dB on the music, low-level
    /// speech and two-talker clips and wins only on the noise clips.
    ///
    /// Everything else takes the MDCT layer at every rate (§2: "the
    /// MDCT layer should be used for music signals"). That covers
    /// music (under the Voip profile from 28 kb/s), and under the
    /// Audio profile also a signal the analyser has not classified yet and
    /// two-channel speech from 12 kb/s.
    /// Measured against the source on the README's quality matrix
    /// (10 s clips, hard CBR, decoded by a black-box decoder):
    ///
    /// * music at 12 / 16 kb/s stereo: LSD 14.8 / 12.7 dB on the LP
    ///   layer → 5.5 / 4.8 dB on the MDCT layer, level −5.0 / −3.4 dB →
    ///   +0.1 dB, segmental SNR 0.2 / 2.5 → 9.6 / 13.2 dB; at 8 kb/s
    ///   mono 12.9 → 5.4 dB;
    /// * two-channel speech at 12 / 16 / 24 / 32 kb/s: LSD 11.3 / 10.1
    ///   / 5.0 / 4.0 dB → 3.9 / 2.6 / 2.1 / 1.9 dB and segmental SNR
    ///   2.5 / 5.7 / 8.1 / 9.3 → 8.2 / 12.0 / 15.3 / 17.5 dB, with the
    ///   noise-to-mask figure within 0.5 dB either way;
    /// * the 1.5 s an unclassified music stream used to spend on the LP
    ///   layer at 12–24 kb/s was its worst stretch.
    ///
    /// With the analyser switched off the configuration follows the
    /// knobs alone, on the speech ladder.
    ///
    /// One-channel speech under the Audio profile keeps the LP layer
    /// below [`AUDIO_MONO_SPEECH_MDCT_FROM_BPS`] and takes the MDCT
    /// layer from it. Measured on the README's matrix (mono speech,
    /// configuration forced, mean of four input gains), the MDCT layer
    /// against the best LP row: at 16 kb/s segmental SNR 16.2 vs. 12.1
    /// dB and LSD 2.1 vs. 7.4 dB for 0.9 dB more noise-to-mask (8.9 vs.
    /// 8.0); at 20 / 24 kb/s it leads on all three (18.2 / 20.2 dB
    /// segmental SNR, 1.7 / 1.5 dB LSD, 7.8 / 6.7 dB noise-to-mask
    /// against Hybrid's 11.4 / 12.7, 3.3 / 3.1 and 8.6 / 8.0 dB), and
    /// the click-train signal the analyser also calls speech gains
    /// 12–16 dB of segmental SNR. At 8–12 kb/s the noise-to-mask figure
    /// favours the LP layer by 2.1 dB, so it stays there. In-band
    /// FEC and DTX still keep the LP ladder (above).
    ///
    /// Two-channel speech sent as mono packets (below 11 kb/s, see
    /// [`Self::decide_stereo`]) stays on the two-channel ladder: on the
    /// panned speech pair at 6 kb/s the mono MDCT layer measures 3.95
    /// dB segmental SNR and 6.3 dB LSD against the mono LP layer's 2.4
    /// and 9.8 dB (noise-to-mask 13.8 vs. 12.9 dB).
    fn rate_ladder(&self, class: SignalClass, analysed: bool) -> (u32, u32) {
        let lp_speech = match self.application {
            Application::Voip => (24_000, 48_000),
            _ => (20_000, 32_000),
        };
        match (self.application, class) {
            (Application::RestrictedLowDelay, _) => (0, 0),
            (_, SignalClass::Music) if !self.voip_holds_lp() => (0, 0),
            _ if self.fec || self.dtx || !analysed => lp_speech,
            (Application::Voip, _) => lp_speech,
            (_, SignalClass::Unknown) => (0, 0),
            _ if self.channels == 2 => (0, 0),
            _ => (
                AUDIO_MONO_SPEECH_MDCT_FROM_BPS,
                AUDIO_MONO_SPEECH_MDCT_FROM_BPS,
            ),
        }
    }

    /// Under [`Application::Voip`], whether the rate is below
    /// [`VOIP_MUSIC_CELT_FROM_BPS`], where music keeps the LP layer.
    fn voip_holds_lp(&self) -> bool {
        self.application == Application::Voip && self.bitrate_bps < VOIP_MUSIC_CELT_FROM_BPS
    }

    /// Under hard CBR, the widest SILK bandwidth up to `bw` whose
    /// smallest frames (the floor encoding at its cheapest — see
    /// [`SILK_FLOOR_BITS`]) fit the fixed packet size: a 10 ms stereo
    /// packet at the lowest rates holds a narrowband frame where a
    /// wideband one could only be sent as a zero-length frame the
    /// decoder conceals. The bandwidth knob is honoured otherwise.
    fn silk_fit_bandwidth(&self, stereo: bool, bw: Bandwidth) -> Bandwidth {
        if self.vbr {
            return bw;
        }
        let packet = self.bitrate_bps as usize * usize::from(self.frame_tenths_ms) / 80_000;
        let budget_bits = packet.saturating_sub(1) * 8;
        let frames = usize::from(self.frame_tenths_ms).div_ceil(200);
        let floor_bits = |b: Bandwidth| {
            let row = match b {
                Bandwidth::Nb => 0,
                Bandwidth::Mb => 1,
                _ => 2,
            };
            let ten_ms = usize::from(self.frame_tenths_ms == 100);
            let per_frame =
                SILK_FLOOR_BITS[ten_ms][row] + if stereo { SILK_FLOOR_STEREO_BITS } else { 0 };
            2 * (1 + usize::from(stereo)) + frames * per_frame
        };
        let mut fit = bw;
        while floor_bits(fit) > budget_bits {
            fit = match fit {
                Bandwidth::Wb => Bandwidth::Mb,
                Bandwidth::Mb => Bandwidth::Nb,
                _ => return fit,
            };
        }
        fit
    }

    fn bw_rank(bw: Bandwidth) -> u8 {
        match bw {
            Bandwidth::Nb => 0,
            Bandwidth::Mb => 1,
            Bandwidth::Wb => 2,
            Bandwidth::Swb => 3,
            Bandwidth::Fb => 4,
        }
    }

    /// §4.5.3: does the (old → new) transition carry an END-position
    /// redundant frame in the last old-configuration packet?
    fn end_r_applies(old: StreamConfig, new: StreamConfig) -> bool {
        match (old.mode, new.mode) {
            // "SILK to SILK with Redundancy" — a bandwidth change.
            (Mode::SilkOnly, Mode::SilkOnly) => old.bandwidth != new.bandwidth,
            // "NB or MB SILK to Hybrid with Redundancy" ("WB SILK to
            // Hybrid" carries none).
            (Mode::SilkOnly, Mode::Hybrid) => old.bandwidth != Bandwidth::Wb,
            // "SILK to CELT with Redundancy" / "Hybrid to CELT with
            // Redundancy".
            (Mode::SilkOnly | Mode::Hybrid, Mode::CeltOnly) => true,
            // "Hybrid to NB or MB SILK with Redundancy" ("Hybrid to
            // WB SILK" uses the overlap flush instead).
            (Mode::Hybrid, Mode::SilkOnly) => new.bandwidth != Bandwidth::Wb,
            _ => false,
        }
    }

    /// §4.5.3: does the (old → new) transition carry a
    /// BEGINNING-position redundant frame in the first
    /// new-configuration packet?
    fn begin_r_applies(old: StreamConfig, new: StreamConfig) -> bool {
        match (old.mode, new.mode) {
            (Mode::SilkOnly, Mode::SilkOnly) => old.bandwidth != new.bandwidth,
            (Mode::Hybrid, Mode::SilkOnly) => new.bandwidth != Bandwidth::Wb,
            // "CELT to SILK with Redundancy" / "CELT to Hybrid with
            // Redundancy".
            (Mode::CeltOnly, Mode::SilkOnly | Mode::Hybrid) => true,
            _ => false,
        }
    }

    /// The Opus-frame duration the arm for `mode` codes: the packet
    /// duration, except that the CELT-only and Hybrid arms code 20 ms
    /// frames and a 40 / 60 ms packet holds two / three of them.
    fn arm_tenths(&self, mode: Mode) -> u16 {
        match mode {
            Mode::SilkOnly => self.frame_tenths_ms,
            Mode::Hybrid | Mode::CeltOnly => self.frame_tenths_ms.min(200),
        }
    }

    /// Opus frames per packet for `mode` (1, 2 or 3).
    fn sub_frames(&self, mode: Mode) -> usize {
        usize::from(self.frame_tenths_ms / self.arm_tenths(mode))
    }

    /// The elected total packet size (TOC included) for this frame.
    ///
    /// Under VBR an MDCT-layer packet that holds an onset is granted
    /// [`ONSET_BOOST_FRACTION`] of a packet target on top (the drift
    /// control takes it back from the packets that follow): short
    /// blocks split the frame's bits eight ways, and the block holding
    /// the attack needs more than its share to keep the quantisation
    /// noise that spreads ahead of it down.
    fn elect_packet_bytes(&self, onset: bool, mode: Mode) -> usize {
        if self.vbr {
            let bias = if onset && mode == Mode::CeltOnly {
                ONSET_BOOST_FRACTION * self.rc.target_bits_per_packet()
            } else {
                0.0
            };
            self.rc.elect_packet_bytes(bias)
        } else {
            self.cbr_packet_bytes()
                .min(Self::max_packet_bytes(self.frame_tenths_ms))
        }
    }

    /// Largest legal packet of `tenths` (§3.2.1 R2: 1275 bytes per
    /// frame): a code-0 packet up to 20 ms, a §3.2.5 VBR code-3 packet
    /// of 20 ms frames (TOC + count byte + two length bytes per
    /// non-final frame) above.
    fn max_packet_bytes(tenths: u16) -> usize {
        let m = usize::from(tenths.div_ceil(200));
        if m <= 1 {
            1 + MAX_FRAME_BYTES
        } else {
            2 + 2 * (m - 1) + m * MAX_FRAME_BYTES
        }
    }

    /// The packet-level rate controller for a duration: every §2.1.1
    /// bitrate pairs with every §2.1.4 duration (the per-packet target
    /// is clamped into the codable range rather than refused).
    fn rate_control(bitrate_bps: u32, tenths: u16, constrained: bool) -> VbrRateControl {
        VbrRateControl::for_packet(
            bitrate_bps,
            tenths,
            constrained,
            Self::max_packet_bytes(tenths),
        )
    }

    /// Hard-CBR per-packet byte budget: exactly the §2.1.1 bitrate's
    /// share of the packet duration (at least the 3-byte minimum
    /// packet). A budget above what the frames can hold (§3.2.1 R2) is
    /// reached with §3.2.5 padding.
    fn cbr_packet_bytes(&self) -> usize {
        let bytes = (self.bitrate_bps as usize * usize::from(self.frame_tenths_ms)) / (8 * 10_000);
        bytes.max(MIN_PACKET_BYTES)
    }

    /// The **final range coder state** of the most recently encoded
    /// packet (RFC 6716 §6): the range coder's `rng` after the last
    /// symbol of the packet's last Opus frame, XORed with the same
    /// value of that frame's §4.5.1 redundant CELT frame when it
    /// carries one. A decoder that decoded the packet correctly ends on
    /// the identical value ([`crate::decoder::OpusDecoder::final_range`]).
    /// Zero for a §2.1.9 DTX marker, a frame of at most one byte, or
    /// before any packet was encoded.
    pub fn final_range(&self) -> u32 {
        self.final_range
    }

    /// Encode one frame of interleaved 48 kHz S16 PCM
    /// (`channels() * frame_samples()` values) into one Opus packet.
    pub fn encode_frame(&mut self, pcm: &[i16]) -> Result<Vec<u8>, Error> {
        self.encode_frame_samples(pcm)
    }

    /// Encode one frame of interleaved 48 kHz **floating-point** PCM
    /// (`channels() * frame_samples()` values, nominal range ±1.0)
    /// into one Opus packet. The samples go to the analysis chain as
    /// they are — no rounding to 16 bits — so input that carries more
    /// than 16 bits of resolution keeps it. Non-finite values are
    /// treated as silence and amplitudes beyond full scale are
    /// limited.
    pub fn encode_frame_f32(&mut self, pcm: &[f32]) -> Result<Vec<u8>, Error> {
        let scaled: Vec<f32> = pcm
            .iter()
            .map(|&v| crate::pcm_sample::sanitize_unit_float(v))
            .collect();
        self.encode_frame_samples(&scaled)
    }

    /// Like [`Self::encode_frame_f32`] for samples already on the
    /// 16-bit amplitude scale (full scale ±32768.0), finite and in
    /// range — the registry adapter's entry point after its own
    /// format conversion.
    #[doc(hidden)]
    pub fn encode_frame_scaled_f32(&mut self, pcm: &[f32]) -> Result<Vec<u8>, Error> {
        self.encode_frame_samples(pcm)
    }

    fn encode_frame_samples<S: PcmSample>(&mut self, pcm: &[S]) -> Result<Vec<u8>, Error> {
        if pcm.len() != self.channels * self.frame_samples() {
            return Err(Error::MalformedPacket);
        }
        self.forced_suppression = false;
        let verdict = self.signal.as_mut().map(|a| a.analyse(pcm));
        let onset = self.predetect.is_transient(pcm);
        // §2.1.9 "silence or background noise": with the analyser on,
        // the CELT-only arm's DTX gate is its activity floor (a
        // tracked noise floor plus margin); without it, digital
        // silence only — the SILK-bearing arms keep their own §4.2.3
        // activity gate either way.
        self.celt_inactive = self
            .signal
            .as_ref()
            .is_some_and(SignalAnalyser::last_frame_inactive);
        let knob_target = self.decide(None);
        let mut target = self.decide(verdict);
        if self.cur.is_none() {
            self.install_fresh(target)?;
            self.cur = Some(target);
        }
        let mut cur = self.cur.expect("installed above");
        // The packet duration changed since the arm was built.
        if self.arm_packet_tenths != self.frame_tenths_ms {
            if matches!(self.frame_tenths_ms, 25 | 50) && cur.mode != Mode::CeltOnly {
                // 2.5 / 5 ms frames exist only in CELT-only mode: the
                // old configuration cannot code a transition-carrier
                // packet of this duration, so the switch is immediate
                // (§4.5.3 Figure 19: no redundancy; the decoder's
                // concealment covers the seam).
                self.switch_to(cur, target, false)?;
                self.cur = Some(target);
                cur = target;
                self.packets_since_switch = 0;
            } else {
                // Same configuration, new frame size: the decoder
                // needs no special treatment (§4.5) and keeps its
                // state, so the arm is rebuilt around the carried
                // states.
                self.reframe_arm(cur)?;
            }
        }
        // A purely signal-driven change (neither the knob decision nor
        // any knob moved since the previous packet) waits out the
        // dwell in both directions; a knob move always goes through
        // (to the adaptive target). With the analyser off every change
        // is a knob move.
        let knobs: KnobInputs = (
            self.bitrate_bps,
            self.forced_mode,
            self.forced_bandwidth,
            self.forced_channels,
            self.max_bandwidth,
            self.fec,
            self.dtx,
            self.frame_tenths_ms,
        );
        let signal_driven = self.signal.is_some()
            && target != cur
            && self.prev_knob_target == Some((knob_target, knobs));
        if signal_driven {
            // A bandwidth RAISE in the same mode goes through at once
            // (content above the coded band is lost until it does);
            // everything else waits.
            let raise = target.mode == cur.mode
                && Self::bw_rank(target.bandwidth) > Self::bw_rank(cur.bandwidth);
            let dwell = SIGNAL_SWITCH_DWELL_MS * 10 / u32::from(self.frame_tenths_ms);
            if !raise && self.packets_since_switch < dwell {
                target = cur;
            }
        }

        // §4.5.1: plan an end-position redundant frame when this is
        // the last packet before a transition that carries one (a
        // pending beginning-position frame defers any further
        // transition by one packet — §4.5.1.2: "There is no way to
        // specify that an Opus frame contains separate redundant CELT
        // frames at both the beginning and the end").
        let switching = target != cur && !self.begin_r_pending;
        let plan_end = switching && self.redundancy && Self::end_r_applies(cur, target);
        // A knob move deferred by the pending beginning-position frame
        // is still a knob move on the next packet (not a signal-driven
        // change held to the dwell).
        if switching || target == cur {
            self.prev_knob_target = Some((knob_target, knobs));
        }

        let elected = self.elect_packet_bytes(onset, cur.mode);
        // §4.5: "When changing the channel count for SILK-only or
        // Hybrid packets, the encoder can avoid glitches by smoothly
        // varying the stereo width of the input signal before or after
        // the transition, and it SHOULD do so" — done on every mode:
        // the last stereo packet before mono ones narrows to the
        // downmix, the first one after them widens from it.
        let width = if self.channels == 1 {
            None
        } else if !cur.stereo {
            Some((0.0, 0.0))
        } else if std::mem::take(&mut self.width_fade_in) {
            Some((0.0, 1.0))
        } else if switching && !target.stereo {
            Some((1.0, 0.0))
        } else {
            None
        };
        self.last_coded_channels = Some(cur.channels());
        let (packet, end_r_carried, red_extra, marker) = match width {
            None => self.encode_in_current(pcm, cur, elected, plan_end)?,
            Some((from, to)) => {
                let shaped = shape_width(pcm, cur.stereo, from, to);
                self.encode_in_current(&shaped, cur, elected, plan_end)?
            }
        };
        // §4.5.3: the transition side information is "the extra
        // bitrate required for redundancy" — charged on top of the
        // election, not to the drift ledger (repaying ~5 ms of CELT
        // out of a low-rate SILK leg's following packets would starve
        // the primary encoding right where the seam needs it most).
        if marker {
            self.rc.commit_suppressed(packet.len());
        } else {
            self.rc.commit(packet.len().saturating_sub(red_extra));
        }

        // Roll the raw-input history (planar per channel).
        for (c, hist) in self.hist48.iter_mut().enumerate() {
            hist.extend(
                pcm.iter()
                    .skip(c)
                    .step_by(self.channels)
                    .map(|&v| v.to_f64()),
            );
            let len = hist.len();
            if len > HIST48_SAMPLES {
                hist.drain(..len - HIST48_SAMPLES);
            }
        }

        if switching {
            self.switch_to(cur, target, end_r_carried)?;
            self.cur = Some(target);
            self.packets_since_switch = 0;
            if signal_driven {
                self.signal_switches += 1;
            }
        } else {
            self.packets_since_switch = self.packets_since_switch.saturating_add(1);
        }
        self.prev_bitrate_bps = self.bitrate_bps;

        // Hard CBR: §3.2.5 code-3 padding to the exact target (§2.1.9
        // DTX markers stay at their framing minimum — suppressing the
        // payload is DTX's point; a frame suppressed because it could
        // not fit is padded like any other packet).
        if !self.vbr && (!marker || self.forced_suppression) {
            let target = self.cbr_packet_bytes();
            if packet.len() < target {
                if packet.len() >= 2 && self.sub_frames(cur.mode) == 1 {
                    return pad_packet_to(&packet, target);
                }
                return Self::pad_code3_to(&packet, target);
            }
        }
        Ok(packet)
    }

    /// Re-frame `packet` as a §3.2.5 code-3 packet padded to exactly
    /// `target_len` bytes (the frame bytes are unchanged). Every size
    /// from the unpadded code-3 form up is reachable: the padding
    /// length chain is written non-minimally where needed (a `255`
    /// continuation byte stands for 254 padding bytes, so `c` chain
    /// bytes cover `(c-1)·254 ..= (c-1)·254 + 254` bytes of padding).
    fn pad_code3_to(packet: &[u8], target_len: usize) -> Result<Vec<u8>, Error> {
        let parsed = crate::frames::OpusPacket::parse(packet)?;
        let frames: Vec<&[u8]> = parsed.frames().to_vec();
        let vbr = frames.iter().any(|f| f.len() != frames[0].len());
        let toc = packet[0] | 0b11;
        let base = compose_packet_code3(toc, &frames, vbr, 0)?;
        if target_len <= base.len() {
            return Ok(base);
        }
        // `excess` = chain bytes + padding bytes; c chain bytes reach
        // excess in (c-1)·255 + 1 ..= c·255.
        let excess = target_len - base.len();
        let chain = excess.div_ceil(255);
        let padding = excess - chain;
        let mut out = Vec::with_capacity(target_len);
        out.push(base[0]);
        out.push(base[1] | 0x40);
        out.resize(out.len() + chain - 1, 255);
        out.push((padding - (chain - 1) * 254) as u8);
        out.extend_from_slice(&base[2..]);
        out.resize(target_len, 0);
        Ok(out)
    }

    /// Rebuild the current arm for the current packet duration without
    /// changing the configuration: the CELT state and the SILK front
    /// end carry over, exactly as the decoder's do across a frame-size
    /// change; pending §4.5.1 plans are untouched.
    fn reframe_arm(&mut self, cur: StreamConfig) -> Result<(), Error> {
        let mut old_arm = self.arm.take().expect("arm installed");
        let celt_state = match &mut old_arm {
            Arm::Celt(enc) => Some(enc.celt_state_mut().clone()),
            Arm::HybridMono(h) => Some(h.celt_state_mut().clone()),
            Arm::HybridStereo(h) => Some(h.celt_state_mut().clone()),
            Arm::SilkMono(_) | Arm::SilkStereo(_) => self.celt_carry.take(),
        };
        self.arm = Some(self.build_arm(cur, celt_state, Some(old_arm))?);
        Ok(())
    }

    /// Build a cold-start arm for `config` (fresh states everywhere).
    fn install_fresh(&mut self, config: StreamConfig) -> Result<(), Error> {
        self.arm = Some(self.build_arm(config, None, None)?);
        Ok(())
    }

    /// Construct the arm for `config`, adopting `celt_state` (else
    /// fresh) and, for SILK-bearing arms, `silk_from` — the previous
    /// arm when its SILK front end must carry over (WB SILK ↔ Hybrid).
    fn build_arm(
        &mut self,
        config: StreamConfig,
        celt_state: Option<CeltEncoderState>,
        mut silk_from: Option<Arm>,
    ) -> Result<Arm, Error> {
        let stereo = config.stereo;
        self.arm_packet_tenths = self.frame_tenths_ms;
        let hist = self.coded_history(stereo);
        let arm = match config.mode {
            Mode::CeltOnly => {
                let mut enc =
                    CeltEncoder::new(config.bandwidth, self.arm_tenths(config.mode), stereo)?;
                enc.set_complexity(self.complexity);
                if self.tapset_election {
                    enc.set_tapset_election(true);
                }
                if let Some(state) = celt_state {
                    enc.adopt_celt_state(state);
                }
                Arm::Celt(Box::new(enc))
            }
            Mode::Hybrid => {
                if stereo {
                    let mut h =
                        HybridEncoderStereo::new(config.bandwidth, self.arm_tenths(config.mode))?;
                    h.set_silk_share(self.hybrid_silk_share);
                    h.set_dtx(self.dtx);
                    h.set_hard_ceiling(!self.vbr);
                    h.set_fec(self.fec);
                    h.set_packet_loss_perc(self.loss_perc);
                    h.set_complexity(self.complexity);
                    if let Some(state) = celt_state {
                        h.adopt_celt_state(state);
                    }
                    h.prime_decimators(&hist[0], &hist[1]);
                    if let Some(mut prev) = silk_from {
                        let (m, s2, d, p) = h.silk_stereo_parts_mut();
                        if Self::carry_silk_stereo(&mut prev, m, s2, d, p) {
                            h.drop_pending_fec();
                        }
                    }
                    Arm::HybridStereo(Box::new(h))
                } else {
                    let mut h =
                        HybridEncoderMono::new(config.bandwidth, self.arm_tenths(config.mode))?;
                    h.set_silk_share(self.hybrid_silk_share);
                    h.set_dtx(self.dtx);
                    h.set_hard_ceiling(!self.vbr);
                    h.set_fec(self.fec);
                    h.set_packet_loss_perc(self.loss_perc);
                    h.set_complexity(self.complexity);
                    if let Some(state) = celt_state {
                        h.adopt_celt_state(state);
                    }
                    h.prime_decimator(&hist[0]);
                    if let Some(mid) = silk_from.as_mut().and_then(Self::silk_mid_mut) {
                        *h.silk_analyzer_mut() = mid.clone();
                        h.drop_pending_fec();
                    }
                    Arm::HybridMono(Box::new(h))
                }
            }
            Mode::SilkOnly => {
                self.celt_carry = celt_state;
                let ratio = silk_ratio(config.bandwidth);
                if stereo {
                    let mut enc = SilkEncoderStereo::with_packet_duration(
                        config.bandwidth,
                        self.frame_tenths_ms,
                    )?;
                    enc.set_dtx(self.dtx);
                    enc.set_hard_ceiling(!self.vbr);
                    enc.set_fec(self.fec);
                    enc.set_packet_loss_perc(self.loss_perc);
                    enc.set_complexity(self.complexity);
                    if let Some(mut prev) = silk_from {
                        let (m, s2, d, p) = enc.stereo_parts_mut();
                        if Self::carry_silk_stereo(&mut prev, m, s2, d, p) {
                            enc.drop_pending_fec();
                        }
                    }
                    let mut decim_l = Decimator48::aligned(ratio, stereo_decim_taps(ratio), 2);
                    let mut decim_r = Decimator48::aligned(ratio, stereo_decim_taps(ratio), 2);
                    decim_l.prime(&hist[0]);
                    decim_r.prime(&hist[1]);
                    let held = (
                        decim_l.sample_before(&hist[0]),
                        decim_r.sample_before(&hist[1]),
                    );
                    Arm::SilkStereo(Box::new(SilkArmStereo {
                        enc,
                        decim_l,
                        decim_r,
                        held,
                    }))
                } else {
                    let mut enc = SilkEncoderMono::with_packet_duration(
                        config.bandwidth,
                        self.frame_tenths_ms,
                    )?;
                    enc.set_dtx(self.dtx);
                    enc.set_hard_ceiling(!self.vbr);
                    enc.set_fec(self.fec);
                    enc.set_packet_loss_perc(self.loss_perc);
                    enc.set_complexity(self.complexity);
                    if let Some(mid) = silk_from.as_mut().and_then(Self::silk_mid_mut) {
                        *enc.analyzer_mut() = mid.clone();
                        enc.drop_pending_fec();
                    }
                    let mut decim = Decimator48::aligned(ratio, mono_decim_taps(ratio), 1);
                    decim.prime(&hist[0]);
                    Arm::SilkMono(Box::new(SilkArmMono { enc, decim }))
                }
            }
        };
        Ok(arm)
    }

    /// The raw 48 kHz input history as the arm for `stereo` packets
    /// sees it: per channel, or the `(L+R)/2` downmix of stereo input
    /// for mono packets.
    fn coded_history(&self, stereo: bool) -> Vec<Vec<f64>> {
        if stereo || self.channels == 1 {
            return self.hist48.clone();
        }
        vec![
            self.hist48[0]
                .iter()
                .zip(&self.hist48[1])
                .map(|(l, r)| 0.5 * (l + r))
                .collect(),
        ]
    }

    /// The SILK channel a mono packet continues from: the mono
    /// analyzer, or the stereo MID one — the decoder keeps a single
    /// channel's state across a channel-count change, the mid channel
    /// of stereo packets being the mono channel of mono ones.
    fn silk_mid_mut(arm: &mut Arm) -> Option<&mut ChannelAnalyzer> {
        match arm {
            Arm::SilkMono(a) => Some(a.enc.analyzer_mut()),
            Arm::HybridMono(h) => Some(h.silk_analyzer_mut()),
            Arm::SilkStereo(a) => Some(a.enc.stereo_parts_mut().0),
            Arm::HybridStereo(h) => Some(h.silk_stereo_parts_mut().0),
            Arm::Celt(_) => None,
        }
    }

    /// Carry the stereo SILK front end from `prev` into a new stereo
    /// arm's parts. From a stereo arm everything carries; from a mono
    /// one only the mid channel does, the side channel, the §4.2.7.1
    /// previous weights and the downmix history starting fresh as the
    /// decoder's do ("the previous weights are reset to zeros on any
    /// transition from mono to stereo"). Returns whether anything
    /// carried.
    fn carry_silk_stereo(
        prev: &mut Arm,
        mid: &mut ChannelAnalyzer,
        side: &mut ChannelAnalyzer,
        downmix: &mut StereoDownmixState,
        prev_mid: &mut f32,
    ) -> bool {
        let parts = match prev {
            Arm::SilkStereo(a) => Some(a.enc.stereo_parts_mut()),
            Arm::HybridStereo(h) => Some(h.silk_stereo_parts_mut()),
            _ => None,
        };
        if let Some((pm, ps, pd, pp)) = parts {
            *mid = pm.clone();
            *side = ps.clone();
            *downmix = *pd;
            *prev_mid = *pp;
            return true;
        }
        match Self::silk_mid_mut(prev) {
            Some(pm) => {
                *mid = pm.clone();
                true
            }
            None => false,
        }
    }

    /// Encode one packet through the current arm, embedding the
    /// planned §4.5.1 side information. Returns the packet, whether
    /// an END-position redundant frame was actually carried (a
    /// §2.1.9 DTX marker carries none), the redundant bytes appended
    /// (kept out of the rate-control ledger), and whether the packet
    /// is a DTX marker (every frame zero-length).
    ///
    /// A 40 / 60 ms packet on the CELT-only or Hybrid arm is two /
    /// three 20 ms Opus frames in one §3.2 code-3 packet: the
    /// beginning-position redundancy belongs to the first frame, the
    /// end-position one to the last, and the election is split evenly
    /// after the framing bytes.
    fn encode_in_current<S: PcmSample>(
        &mut self,
        pcm: &[S],
        cur: StreamConfig,
        elected: usize,
        plan_end: bool,
    ) -> Result<(Vec<u8>, bool, usize, bool), Error> {
        let m = self.sub_frames(cur.mode);
        if m == 1 {
            let (packet, end_carried, red) = self.encode_one(pcm, cur, elected, plan_end, true)?;
            let marker = packet.len() == 1;
            return Ok((packet, end_carried, red, marker));
        }
        let ch = cur.channels();
        let sub = usize::from(self.arm_tenths(cur.mode)) * 48 / 10 * ch;
        // Framing: TOC + count byte + up to two length bytes per
        // non-final frame; each frame's own election keeps a TOC byte
        // of headroom that the composer strips.
        let framing = 2 + (m - 1) * 2;
        let per_frame = elected
            .saturating_sub(framing)
            .div_ceil(m)
            .max(MIN_PACKET_BYTES);
        let mut frames: Vec<Vec<u8>> = Vec::with_capacity(m);
        let mut end_carried = false;
        let mut red_total = 0usize;
        for k in 0..m {
            let last = k + 1 == m;
            let (pkt, end_c, red) = self.encode_one(
                &pcm[k * sub..(k + 1) * sub],
                cur,
                per_frame,
                plan_end && last,
                k == 0,
            )?;
            end_carried |= end_c;
            red_total += red;
            frames.push(pkt[1..].to_vec());
        }
        let marker = frames.iter().all(Vec::is_empty);
        let toc = OpusTocByte::compose_byte(
            cur.mode,
            cur.bandwidth,
            self.arm_tenths(cur.mode),
            ch == 2,
            FrameCountCode::Arbitrary,
        )?;
        let refs: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
        let packet = compose_packet(toc, &refs)?;
        Ok((packet, end_carried, red_total, marker))
    }

    /// One Opus frame through the current arm (see
    /// [`Self::encode_in_current`]); `first` frames of a packet take
    /// the pending beginning-position redundancy.
    fn encode_one<S: PcmSample>(
        &mut self,
        pcm: &[S],
        cur: StreamConfig,
        elected: usize,
        plan_end: bool,
        first: bool,
    ) -> Result<(Vec<u8>, bool, usize), Error> {
        let begin_r = first && std::mem::take(&mut self.begin_r_pending);
        let red_bytes = if begin_r {
            self.begin_r_bytes
        } else {
            self.redundant_frame_bytes()
        };
        let reset_after_begin = first && std::mem::take(&mut self.reset_celt_after_begin_r);
        let mut arm = self.arm.take().expect("arm installed");
        let result = if matches!(arm, Arm::Celt(_)) {
            self.encode_one_in(
                &mut arm,
                pcm,
                cur,
                elected,
                plan_end,
                begin_r,
                red_bytes,
                reset_after_begin,
            )
        } else {
            // A SILK-bearing frame must come out as a legal Opus frame
            // (§3.2.1 R2: at most 1275 bytes) and, under §2.1.8 hard
            // CBR, within its fixed share — the size of a CBR packet
            // must not depend on the signal. A frame that misses is
            // re-coded without the §4.5.1 transition redundancy (the
            // §4.5.3 Figure 19 fallback), and failing that suppressed:
            // one zero-length §3.2.1 frame the decoder conceals (padded
            // to the fixed size under CBR), with every encoder-side
            // mirror following the decoder's concealment as for a
            // §2.1.9 DTX frame.
            let limit = if self.vbr {
                1 + MAX_FRAME_BYTES
            } else {
                elected.clamp(MIN_PACKET_BYTES, 1 + MAX_FRAME_BYTES)
            };
            let fits = |r: &Result<(Vec<u8>, bool, usize), Error>| matches!(r, Ok((p, _, _)) if p.len() <= limit);
            let arm0 = arm.clone();
            let carry0 = self.celt_carry.clone();
            let first_try = self.encode_one_in(
                &mut arm,
                pcm,
                cur,
                elected,
                plan_end,
                begin_r,
                red_bytes,
                reset_after_begin,
            );
            if fits(&first_try) {
                first_try
            } else {
                let mut retry = None;
                if begin_r || plan_end {
                    arm = arm0.clone();
                    self.celt_carry = carry0.clone();
                    let r = self.encode_one_in(
                        &mut arm,
                        pcm,
                        cur,
                        elected,
                        false,
                        false,
                        red_bytes,
                        reset_after_begin,
                    );
                    if fits(&r) {
                        retry = Some(r);
                    }
                }
                match retry {
                    Some(r) => r,
                    None => {
                        arm = arm0;
                        self.celt_carry = carry0;
                        match &mut arm {
                            Arm::SilkMono(a) => a.enc.suppress_next_packet(),
                            Arm::SilkStereo(a) => a.enc.suppress_next_packet(),
                            Arm::HybridMono(h) => h.suppress_next_packet(),
                            Arm::HybridStereo(h) => h.suppress_next_packet(),
                            Arm::Celt(_) => {}
                        }
                        self.forced_suppression = true;
                        self.encode_one_in(
                            &mut arm,
                            pcm,
                            cur,
                            elected,
                            false,
                            false,
                            red_bytes,
                            reset_after_begin,
                        )
                    }
                }
            }
        };
        // §6 final range of this Opus frame: the main coder's `rng`,
        // XORed with the redundant frame's when one rides along.
        if let Ok((packet, _, red_extra)) = &result {
            let main = match &mut arm {
                Arm::Celt(enc) => enc.celt_state_mut().frame_rng(),
                Arm::HybridMono(h) => h.celt_state_mut().frame_rng(),
                Arm::HybridStereo(h) => h.celt_state_mut().frame_rng(),
                Arm::SilkMono(a) => a.enc.last_final_rng(),
                Arm::SilkStereo(a) => a.enc.last_final_rng(),
            };
            let redundant = if *red_extra == 0 {
                0
            } else {
                match &mut arm {
                    Arm::Celt(_) => 0,
                    Arm::HybridMono(h) => h.celt_state_mut().redundant_rng(),
                    Arm::HybridStereo(h) => h.celt_state_mut().redundant_rng(),
                    Arm::SilkMono(_) | Arm::SilkStereo(_) => self
                        .celt_carry
                        .as_ref()
                        .map_or(0, CeltEncoderState::redundant_rng),
                }
            };
            self.final_range = if packet.len() <= 2 {
                0
            } else {
                main ^ redundant
            };
        }
        self.arm = Some(arm);
        result
    }

    /// One attempt at an Opus frame on `arm` (see [`Self::encode_one`]).
    #[allow(clippy::too_many_arguments)]
    fn encode_one_in<S: PcmSample>(
        &mut self,
        arm: &mut Arm,
        pcm: &[S],
        cur: StreamConfig,
        elected: usize,
        plan_end: bool,
        begin_r: bool,
        red_bytes: usize,
        reset_after_begin: bool,
    ) -> Result<(Vec<u8>, bool, usize), Error> {
        let ch = cur.channels();
        if reset_after_begin && !begin_r {
            // The beginning-position frame was dropped: the §4.5.2
            // main-layer reset it deferred lands now.
            match arm {
                Arm::HybridMono(h) => h.celt_state_mut().reset(),
                Arm::HybridStereo(h) => h.celt_state_mut().reset(),
                _ => {}
            }
        }
        match arm {
            Arm::Celt(enc) => {
                debug_assert!(
                    !plan_end && !begin_r,
                    "CELT frames carry no §4.5.1 side info"
                );
                let digital_silence = pcm.iter().all(|&v| v.is_zero());
                let inactive = digital_silence || self.celt_inactive;
                if self
                    .celt_dtx
                    .step(inactive, false, u32::from(self.arm_tenths(cur.mode)))
                {
                    return Ok((enc.dtx_marker()?, false, 0));
                }
                if self.celt_dtx.take_resume() {
                    enc.force_intra_next();
                }
                let payload = if digital_silence && self.vbr {
                    MIN_PACKET_BYTES - 1
                } else {
                    elected.saturating_sub(1).clamp(2, MAX_FRAME_BYTES)
                };
                let (packet, _info) = enc.encode_packet(pcm, payload)?;
                Ok((packet, false, 0))
            }
            Arm::HybridMono(h) => {
                let plan = if begin_r {
                    let head = &pcm[..ch * REDUNDANT_FRAME_SAMPLES];
                    let frame = encode_redundant_celt_frame(
                        h.celt_state_mut(),
                        head,
                        cur.bandwidth,
                        red_bytes,
                    )?;
                    if reset_after_begin {
                        h.celt_state_mut().reset();
                    }
                    RedundancyPlan::Beginning(frame)
                } else if plan_end {
                    RedundancyPlan::End { bytes: red_bytes }
                } else {
                    RedundancyPlan::None
                };
                let red_extra = plan.bytes();
                // Hard CBR: the redundancy comes out of the
                // packet's fixed size; otherwise it is extra.
                let on_top = if self.vbr { red_extra } else { 0 };
                let payload = (elected.saturating_sub(1) + on_top).clamp(2, MAX_FRAME_BYTES);
                let packet = h.encode_packet_elected_with(pcm, payload, plan)?;
                let carried = packet.len() > 1;
                Ok((
                    packet,
                    plan_end && carried,
                    if carried { red_extra } else { 0 },
                ))
            }
            Arm::HybridStereo(h) => {
                let plan = if begin_r {
                    let head = &pcm[..ch * REDUNDANT_FRAME_SAMPLES];
                    let frame = encode_redundant_celt_frame(
                        h.celt_state_mut(),
                        head,
                        cur.bandwidth,
                        red_bytes,
                    )?;
                    if reset_after_begin {
                        h.celt_state_mut().reset();
                    }
                    RedundancyPlan::Beginning(frame)
                } else if plan_end {
                    RedundancyPlan::End { bytes: red_bytes }
                } else {
                    RedundancyPlan::None
                };
                let red_extra = plan.bytes();
                // Hard CBR: the redundancy comes out of the
                // packet's fixed size; otherwise it is extra.
                let on_top = if self.vbr { red_extra } else { 0 };
                let payload = (elected.saturating_sub(1) + on_top).clamp(2, MAX_FRAME_BYTES);
                let packet = h.encode_packet_elected_with(pcm, payload, plan)?;
                let carried = packet.len() > 1;
                Ok((
                    packet,
                    plan_end && carried,
                    if carried { red_extra } else { 0 },
                ))
            }
            Arm::SilkMono(a) => {
                let pcm48: Vec<f64> = pcm.iter().map(|&v| v.to_f64()).collect();
                let internal = a.decim.process(&pcm48);
                // Pre-encode a beginning-position redundant frame
                // on the carried CELT chain (§4.5.2: no reset).
                let begin_frame = if begin_r {
                    Some(self.silk_redundant_frame(
                        &pcm[..ch * REDUNDANT_FRAME_SAMPLES],
                        cur.bandwidth,
                        red_bytes,
                        false,
                    )?)
                } else {
                    None
                };
                if begin_r || plan_end {
                    a.enc.set_redundancy_position(Some(if begin_r {
                        RedundancyPosition::Beginning
                    } else {
                        RedundancyPosition::End
                    }));
                }
                // The §4.5.1 redundancy is EXTRA bitrate at the
                // transition ("the extra bitrate required for
                // redundancy", §4.5.3): the primary SILK frames
                // keep the full election and the committed
                // overage is repaid by the VBR drift control.
                // Under hard CBR the packet size is fixed, so the
                // redundancy comes out of the election instead.
                let reserved = if !self.vbr && (begin_r || plan_end) {
                    red_bytes
                } else {
                    0
                };
                // §3.2.1 R2: the SILK frame and its redundant CELT
                // frame share the 1275-byte frame limit.
                let cap = 1 + MAX_FRAME_BYTES - if begin_r || plan_end { red_bytes } else { 0 };
                let inner = elected
                    .saturating_sub(reserved)
                    .min(cap)
                    .max(MIN_PACKET_BYTES);
                let pkt = a.enc.encode_packet_elected(&internal, inner)?;
                if pkt.is_dtx() {
                    return Ok((pkt.packet, false, 0));
                }
                let mut packet = pkt.packet;
                if let Some(frame) = begin_frame {
                    let extra = frame.len();
                    packet.extend_from_slice(&frame);
                    Ok((packet, false, extra))
                } else if plan_end {
                    // §4.5.2 / Figure 18 `!R`: reset, then encode.
                    let tail = &pcm[pcm.len() - ch * REDUNDANT_FRAME_SAMPLES..];
                    let frame = self.silk_redundant_frame(tail, cur.bandwidth, red_bytes, true)?;
                    let extra = frame.len();
                    packet.extend_from_slice(&frame);
                    Ok((packet, true, extra))
                } else {
                    Ok((packet, false, 0))
                }
            }
            Arm::SilkStereo(a) => {
                let l48: Vec<f64> = pcm.iter().step_by(2).map(|&v| v.to_f64()).collect();
                let r48: Vec<f64> = pcm.iter().skip(1).step_by(2).map(|&v| v.to_f64()).collect();
                let l16 = a.decim_l.process(&l48);
                let r16 = a.decim_r.process(&r48);
                let n = l16.len();
                // §4.2.8 one-sample lookahead hold.
                let mut left = Vec::with_capacity(n);
                left.push(a.held.0);
                left.extend_from_slice(&l16[..n - 1]);
                let mut right = Vec::with_capacity(n);
                right.push(a.held.1);
                right.extend_from_slice(&r16[..n - 1]);
                let next_lr = Some((l16[n - 1], r16[n - 1]));
                a.held = (l16[n - 1], r16[n - 1]);

                let begin_frame = if begin_r {
                    Some(self.silk_redundant_frame(
                        &pcm[..ch * REDUNDANT_FRAME_SAMPLES],
                        cur.bandwidth,
                        red_bytes,
                        false,
                    )?)
                } else {
                    None
                };
                if begin_r || plan_end {
                    a.enc.set_redundancy_position(Some(if begin_r {
                        RedundancyPosition::Beginning
                    } else {
                        RedundancyPosition::End
                    }));
                }
                // See the mono arm: redundancy is extra bitrate.
                let reserved = if !self.vbr && (begin_r || plan_end) {
                    red_bytes
                } else {
                    0
                };
                // §3.2.1 R2: the SILK frame and its redundant CELT
                // frame share the 1275-byte frame limit.
                let cap = 1 + MAX_FRAME_BYTES - if begin_r || plan_end { red_bytes } else { 0 };
                let inner = elected
                    .saturating_sub(reserved)
                    .min(cap)
                    .max(MIN_PACKET_BYTES);
                let pkt = a.enc.encode_packet_elected(&left, &right, next_lr, inner)?;
                if pkt.is_dtx() {
                    return Ok((pkt.packet, false, 0));
                }
                let mut packet = pkt.packet;
                if let Some(frame) = begin_frame {
                    let extra = frame.len();
                    packet.extend_from_slice(&frame);
                    Ok((packet, false, extra))
                } else if plan_end {
                    let tail = &pcm[pcm.len() - ch * REDUNDANT_FRAME_SAMPLES..];
                    let frame = self.silk_redundant_frame(tail, cur.bandwidth, red_bytes, true)?;
                    let extra = frame.len();
                    packet.extend_from_slice(&frame);
                    Ok((packet, true, extra))
                } else {
                    Ok((packet, false, 0))
                }
            }
        }
    }

    /// Encode a §4.5.1 redundant CELT frame from a SILK-only packet's
    /// head/tail 5 ms, on the stream's carried CELT state
    /// (`reset_before` per the §4.5.2 end-position rule).
    fn silk_redundant_frame<S: PcmSample>(
        &mut self,
        pcm: &[S],
        carrier_bandwidth: Bandwidth,
        bytes: usize,
        reset_before: bool,
    ) -> Result<Vec<u8>, Error> {
        // The packet's own channel count (§4.5.1.4); a carried state
        // coded at the other count converts as the decoder's does.
        let channels = pcm.len() / REDUNDANT_FRAME_SAMPLES;
        let state = self
            .celt_carry
            .get_or_insert_with(|| CeltEncoderState::new(channels, REDUNDANT_FRAME_SAMPLES));
        let n = state.frame_len();
        state.set_geometry(channels, n);
        if reset_before {
            state.reset();
        }
        encode_redundant_celt_frame(state, pcm, carrier_bandwidth, bytes)
    }

    /// Move to the new configuration after the transition-carrier
    /// packet: thread the CELT state, mirror the §4.5.2 resets, carry
    /// the SILK front end where the decoder carries its SILK state,
    /// and arm the beginning-position redundant frame when Figure 18
    /// places one.
    fn switch_to(
        &mut self,
        old: StreamConfig,
        new: StreamConfig,
        end_r_carried: bool,
    ) -> Result<(), Error> {
        let old_arm = self.arm.take().expect("arm installed");
        // The stream's one CELT state leaves the old arm.
        let celt_state = match &old_arm {
            Arm::Celt(_) | Arm::HybridMono(_) | Arm::HybridStereo(_) => None, // taken below
            Arm::SilkMono(_) | Arm::SilkStereo(_) => self.celt_carry.take(),
        };
        let mut old_arm = old_arm;
        let celt_state = match (&mut old_arm, celt_state) {
            (Arm::Celt(enc), _) => Some(enc.celt_state_mut().clone()),
            (Arm::HybridMono(h), _) => Some(h.celt_state_mut().clone()),
            (Arm::HybridStereo(h), _) => Some(h.celt_state_mut().clone()),
            (_, s) => s,
        };

        // §4.5.2 mirror. The decoder keys rule 3 off the END-position
        // redundancy it decoded in the transition-carrier frame.
        let red = if end_r_carried {
            RedundancyDecision::Present {
                position: RedundancyPosition::End,
                size_bytes: self.redundant_frame_bytes(),
            }
        } else {
            RedundancyDecision::NotPresent
        };
        let reset = decide_state_resets(old.operating_mode(), new.operating_mode(), red);

        let begin_r = self.redundancy && Self::begin_r_applies(old, new);
        let mut celt_state = celt_state;
        match reset.celt {
            CeltResetPlacement::BeforeFrame => {
                if begin_r && new.mode == Mode::Hybrid {
                    // Figure 18 `R & |H`: reset lands between the
                    // beginning-position redundant frame and the main
                    // CELT layer of the first Hybrid frame.
                    self.reset_celt_after_begin_r = true;
                } else if let Some(state) = celt_state.as_mut() {
                    state.reset();
                } else {
                    celt_state = None; // fresh state == reset state
                }
            }
            // Rule 3: the reset already happened before the
            // end-position redundant frame; carry the warmed state.
            CeltResetPlacement::BeforeRedundantOnly | CeltResetPlacement::None => {}
        }

        // SILK front-end carry: only when the decoder carries its
        // SILK state — same internal bandwidth, no §4.5.2 rule-1
        // reset (rule 1 only fires from CELT-only, where there is no
        // SILK front end to carry anyway).
        let silk_from = if !reset.silk
            && old.silk_bandwidth().is_some()
            && old.silk_bandwidth() == new.silk_bandwidth()
        {
            Some(old_arm)
        } else {
            None
        };

        self.arm = Some(self.build_arm(new, celt_state, silk_from)?);
        self.width_fade_in = new.stereo && !old.stereo;
        self.begin_r_pending = begin_r;
        self.begin_r_bytes = self.redundant_frame_bytes();
        Ok(())
    }
}

/// Stereo input as the packet codes it: `stereo` packets get
/// `M ± g·S` (mid `M = (L+R)/2`, side `S = (L−R)/2`) with the width
/// `g` ramping linearly from `from` to `to`; mono packets get the
/// downmix `M`. Samples stay on the input's 16-bit amplitude scale
/// (every output is a convex mix of `L` and `R`).
///
/// A ramp down to mono completes [`CELT_OVERLAP_48K`] samples before the
/// end of the frame (when the frame is long enough): the MDCT overlap
/// the following mono frame shares then holds identical channels, so
/// its time-domain aliasing cancels in each output channel alike —
/// whether the decoder carries the two channels' overlap or their
/// average across the channel-count change.
fn shape_width<S: PcmSample>(pcm: &[S], stereo: bool, from: f64, to: f64) -> Vec<f32> {
    let n = pcm.len() / 2;
    if !stereo {
        return pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| (0.5 * (p[0].to_f64() + p[1].to_f64())) as f32)
            .collect();
    }
    let span = if to < from && n >= 2 * CELT_OVERLAP_48K {
        n - CELT_OVERLAP_48K
    } else {
        n
    };
    let mut out = Vec::with_capacity(pcm.len());
    for (i, p) in pcm.as_chunks::<2>().0.iter().enumerate() {
        let t = ((i + 1) as f64 / span as f64).min(1.0);
        let g = from + (to - from) * t;
        let (l, r) = (p[0].to_f64(), p[1].to_f64());
        let (m, s) = (0.5 * (l + r), 0.5 * (l - r));
        out.push((m + g * s) as f32);
        out.push((m - g * s) as f32);
    }
    out
}
