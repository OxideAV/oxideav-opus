//! Analysed SILK encoding: PCM → SILK-only Opus packets — RFC 6716
//! §5.2 front half driving the §4.2.7 write-side wire mirrors.
//!
//! This module is the round-388 integration of the encoder
//! signal-analysis stack: unlike
//! [`crate::silk_packet_encode::encode_silk_only_packet_mono`], which
//! consumes caller-supplied symbol scripts, these encoders derive
//! every Table-5 symbol from the input audio itself. The per-channel
//! analysis chain ([`ChannelAnalyzer`]):
//!
//!  1. **Short-term prediction** (§5.2.3.4): Burg LPC on the frame
//!     ([`crate::silk_lpc_analysis`]), bandwidth-expanded, converted
//!     to NLSF ([`crate::silk_lpc_to_nlsf`]) and quantized to the
//!     §4.2.7.5 `(I1, I2[])` wire indices
//!     ([`crate::silk_nlsf_quantize`]). The frame always signals
//!     `w_Q2 = 4` (no interpolation split).
//!  2. **Pitch + voicing** (§5.2.3.2): whitened-domain open-loop lag
//!     search ([`crate::silk_pitch`]); voiced frames quantize the
//!     primary lag (absolutely on a packet's first SILK frame, relative
//!     to the previous frame's decoded lag when §4.2.7.6.1 allows it)
//!     and pitch contour, and run the §5.2.3.6 LTP codebook
//!     quantisation ([`crate::silk_ltp_analysis`]) against the DECODED
//!     lags. A frame whose input RMS sits below the activity floor is
//!     coded INACTIVE (§4.2.3 VAD clear) and skips the search.
//!  3. **Gains** (§5.2.3.3's role): per-subframe residual energy →
//!     the §4.2.7.4 log-gain index whose dequantised value scales the
//!     excitation pulses to a target RMS; the first subframe's index
//!     is floored at `previous_log_gain - 16` so the decoder-side
//!     §4.2.7.4 clamp (which carries ACROSS packets) can never bind
//!     and the fresh-decoder packet writer stays stream-exact.
//!  4. **Excitation** (§5.2.3.8's role): closed-loop pulse rounding
//!     against the carried decoder state
//!     ([`crate::silk_excitation_quantize`]).
//!
//! [`SilkEncoderMono`] wraps one analyzer into code-0 mono packets.
//! [`SilkEncoderStereo`] adds the §5.2.2 stereo mixing front end: the
//! least-squares §4.2.7.1 weight estimate
//! ([`crate::silk_stereo::estimate_stereo_weights`]) quantized through
//! [`StereoWeightSymbols::quantize`], the exact §4.2.8 algebraic
//! downmix ([`crate::silk_stereo::stereo_lr_to_ms`]) run with the
//! QUANTIZED weights, per-channel analysis of the mid and side
//! signals, and the §4.2.7.2 mid-only escape when the residual side
//! energy is negligible (mirroring the decoder's side-state reset on
//! an uncoded side frame).
//!
//! The produced packets are ordinary code-0 SILK-only packets that a
//! fresh or streaming [`crate::decoder::OpusDecoder`] decodes to
//! audio tracking the input.
//!
//! Input is PCM at the SILK **internal** rate (8 kHz NB / 12 kHz MB /
//! 16 kHz WB), nominal range `[-1.0, 1.0]`. Packets carry 20, 40, or
//! 60 ms (one to three analysed 20 ms SILK frames per §4.2.2, with the
//! intra-packet §4.2.7.4 / §4.2.7.6.1 carried state threaded across
//! them exactly the way the decoder's regular-frame walk threads it).
//!
//! All truth is taken from RFC 6716 §4.2.7 / §4.2.8 / §5.2. No
//! external library source is consulted.

use crate::Error;
use crate::celt_redundancy::RedundancyPosition;
use crate::silk_decode::SilkFrameSymbols;
use crate::silk_excitation::{ExcitationSymbols, SilkFrameSize};
use crate::silk_excitation_quantize::{
    ExcitationQuantized, LtpFrameParams, PulseRateControl, quantize_excitation_frame,
};
use crate::silk_frame::{
    QuantizationOffsetType, SignalType, SilkHeaderSymbols, StereoPredictionWeights,
    StereoWeightSymbols,
};
use crate::silk_gains::{GainSymbol, SubframeGains, SubframeGainsConfig};
use crate::silk_log2lin::silk_gains_dequant;
use crate::silk_lpc_analysis::{bandwidth_expand, burg_lpc, lpc_residual};
use crate::silk_lpc_synth::{LpcSynthState, subframe_samples};
use crate::silk_lpc_to_nlsf::lpc_to_nlsf_q15;
use crate::silk_lsf_stage2::{D_LPC_NB_MB, D_LPC_WB};
use crate::silk_lsf_to_lpc::LpcQ17;
use crate::silk_ltp::{LTP_MAX_SUBFRAMES, LtpSymbols, contour_offsets, lag_range};
use crate::silk_ltp_synth::LtpSynthState;
use crate::silk_nlsf_quantize::{quantize_nlsf, quantize_nlsf_rd};
use crate::silk_nsq_del_dec::{MAX_DEL_DEC_STATES, quantize_excitation_frame_del_dec};
use crate::silk_packet_encode::{StereoIntervalLbrr, StereoIntervalScripts};
use crate::silk_pitch::{pitch_analysis, quantize_lag};
use crate::silk_stereo::{StereoDownmixState, StereoWeightsQ13, stereo_lr_to_ms};
use crate::toc::{Bandwidth, FrameCountCode, Mode, OpusTocByte};
use std::sync::{Arc, Mutex};

/// Default target RMS of the excitation pulses (`e_raw`) the gain
/// selection aims for — the bitrate/precision knob of this encoder
/// (adjustable per packet via [`ChannelAnalyzer::set_pulse_target`];
/// the SILK-layer rate control's quantization-rate knob).
const TARGET_PULSE_RMS: f64 = 2.0;

/// §2.1.7 loss-optimised LBRR: expected loss percentages at or below
/// this bound keep redundancy on "perceptually important" intervals
/// only (onsets — §2.1.7 names "onsets or transients" as the FEC
/// candidates); higher loss protects every active interval.
pub(crate) const LBRR_ONSET_ONLY_MAX_LOSS_PERC: u8 = 10;

/// §2.1.7 loss-optimised LBRR: onset detection — an interval is an
/// onset when its RMS at least doubles the previous interval's, or
/// when the previous interval was inactive.
const LBRR_ONSET_RMS_RATIO: f64 = 2.0;

/// §2.1.7 loss-optimised LBRR: the redundancy rate ratio the loss
/// knob ramps toward at high expected loss (the RFC fixes no number
/// — "usually encoded with a lower bitrate" — so the ramp endpoints
/// are this crate's documented, measured choice).
const LBRR_MAX_RATE_RATIO: f64 = 0.9;

/// Map an expected §2.1.7 packet-loss percentage to the LBRR rate
/// ratio: the [`LBRR_RATE_RATIO`] default through moderate loss, then
/// a linear ramp to [`LBRR_MAX_RATE_RATIO`] at 50%+ expected loss
/// (heavier loss shifts the elected budget from the primary encoding
/// toward the redundancy that will actually be heard).
pub(crate) fn lbrr_ratio_for_loss(loss_perc: u8) -> f64 {
    let t =
        ((f64::from(loss_perc) - f64::from(LBRR_ONSET_ONLY_MAX_LOSS_PERC)) / 40.0).clamp(0.0, 1.0);
    LBRR_RATE_RATIO + t * (LBRR_MAX_RATE_RATIO - LBRR_RATE_RATIO)
}

/// Complexity-ladder rung → §5.2.3.8 delayed-decision state count
/// (RFC 6716 leaves encoder complexity free; the rungs are documented
/// crate choices). Two states take most of the trellis win (about
/// +1 dB of balanced score on one-channel speech at 8–16 kb/s) for
/// about a third more SILK encode time; four take the rest at about
/// twice the single-state time. The default rung (4) runs two.
pub(crate) fn silk_states_for_complexity(complexity: u8) -> usize {
    match complexity.min(10) {
        0..=3 => 1,
        4..=7 => 2,
        _ => 4,
    }
}

/// The §5.2.3.8 state count of the default complexity rung (4).
const DEFAULT_NSQ_STATES: usize = 2;

/// §2.1.7 onset test for the loss-optimised LBRR importance gate.
pub(crate) fn lbrr_interval_is_onset(rms: f64, prev_rms: f64) -> bool {
    prev_rms < ACTIVITY_RMS || rms >= LBRR_ONSET_RMS_RATIO * prev_rms
}

/// RMS of one internal-rate interval.
pub(crate) fn interval_rms(pcm: &[f32]) -> f64 {
    if pcm.is_empty() {
        return 0.0;
    }
    let e: f64 = pcm.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    (e / pcm.len() as f64).sqrt()
}

/// §4.2.5 LBRR (in-band FEC) re-encodes run at half the regular pulse
/// target: the redundant copy spends roughly half the pulse budget of
/// the regular frames (§2.1.7 codes the previous frame "at a lower
/// bitrate").
const LBRR_RATE_RATIO: f64 = 0.5;

/// Lowest selectable pulse target: the excitation carries almost no
/// pulses and the packet approaches its header-bits floor.
const PULSE_TARGET_MIN: f64 = 1.0 / 16.0;

/// Highest selectable pulse target (finer quantization saturates the
/// perceptual return well before this).
const PULSE_TARGET_MAX: f64 = 64.0;

/// Attempt budget of the [`SilkEncoderMono::encode_packet_elected`]
/// quality search (each attempt is one full-packet trial encode on a
/// cloned state).
const ELECT_MAX_ATTEMPTS: usize = 8;

/// The election accepts a packet no larger than the target whose size
/// reaches this fraction of it.
const ELECT_ACCEPT_FRACTION: f64 = 0.97;

/// Rate-controlled gain floor: the per-subframe residual estimate is
/// floored at this fraction of the subframe's signal RMS (see the
/// gain-selection comments).
const RATE_RESIDUAL_FLOOR: f64 = 0.05;

/// Fixed-quality gain floor: the residual estimate of an encoder that
/// never set the rate knob is floored at this fraction of the
/// subframe's signal RMS (−34 dB: only near-perfect open-loop
/// predictions reach it).
const QUALITY_RESIDUAL_FLOOR: f64 = 0.02;

/// Largest level, relative to the subframe's signal, that the
/// decoder's zero-pulse offset noise may reach after the synthesis
/// filters (see the gain selection).
const ZERO_PULSE_NOISE_MAX: f64 = 0.7;

/// Level guard: a rate-controlled active frame whose reconstruction
/// RMS leaves this band around the input RMS is requantised.
const LEVEL_GUARD_HIGH: f64 = 1.19;
const LEVEL_GUARD_LOW: f64 = 0.6;
/// Pulse penalty of the floor encoding: large enough that every
/// sample quantises to no pulse.
const FLOOR_ENCODING_LAMBDA: f32 = 1.0e9;

/// Level guard: requantisation attempts per frame (two dead-zone
/// reductions, then gain steps of two indices, about 3 dB each).
const LEVEL_GUARD_ATTEMPTS: usize = 6;

/// Growth slope of the rate-control λ (per unit of pulse-target
/// ratio beyond the default; see the §5.2.3.9 iterative-loop role).
const RATE_LAMBDA_SLOPE: f64 = 0.2;

/// Per-channel SILK bitrate (b/s) at and below which the rate-
/// controlled noise shaping keeps the §5.2.3.3 chirp pair exactly
/// (`g_ana = 0.95 − 0.01·C`, `g_syn = 0.95 + 0.01·C`). The pair
/// de-emphasises the coding noise in the spectral valleys at the cost
/// of a non-flat signal path `G·Wana/Wsyn` — a perceptual trade that
/// pays at low rates, where the valleys would otherwise fill with
/// audible noise, and that caps the waveform SNR once the rate can
/// afford to code the spectrum faithfully (§5's encoder description
/// is informative: any chirp pair is conformant).
const SHAPING_SPREAD_FULL_BPS: f64 = 32_000.0;

/// Per-channel SILK bitrate (b/s) at and above which the analysis and
/// synthesis chirps coincide (`g_ana = g_syn = 0.95`: flat signal
/// path, white-weighted coding noise). Between this and
/// [`SHAPING_SPREAD_FULL_BPS`] the spread follows a smoothstep in the
/// rate (see [`shaping_spread`]).
const SHAPING_SPREAD_NONE_BPS: f64 = 56_000.0;

/// Time constant (s) of the one-pole average of the elected
/// per-channel SILK bitrate that drives [`shaping_spread`], so
/// per-packet VBR swings and mid-stream bitrate changes move the
/// chirps gradually.
const SHAPING_RATE_TAU_S: f64 = 0.5;

/// Fraction of the §5.2.3.3 chirp spread kept at a smoothed
/// per-channel SILK bitrate of `rate_bps`: `1` up to
/// [`SHAPING_SPREAD_FULL_BPS`] (which covers the "unknown" rate `0`),
/// `0` from [`SHAPING_SPREAD_NONE_BPS`] on, a smoothstep in between
/// (continuous with a continuous slope, so a slowly varying rate moves
/// the chirps without a step).
pub(crate) fn shaping_spread(rate_bps: f64) -> f64 {
    if rate_bps <= SHAPING_SPREAD_FULL_BPS {
        return 1.0;
    }
    if rate_bps >= SHAPING_SPREAD_NONE_BPS {
        return 0.0;
    }
    let t =
        (rate_bps - SHAPING_SPREAD_FULL_BPS) / (SHAPING_SPREAD_NONE_BPS - SHAPING_SPREAD_FULL_BPS);
    1.0 - t * t * (3.0 - 2.0 * t)
}

/// Initial bandwidth-expansion chirp applied to the Burg predictor
/// before LSF conversion.
const ANALYSIS_CHIRP: f64 = 0.996;

/// Side-channel RMS below which a stereo interval is coded mid-only
/// (§4.2.7.2).
pub(crate) const MID_ONLY_SIDE_RMS: f64 = 1.0e-4;

/// §4.2.7.2 mid-only decision: the side frame is coded when the
/// prediction residual is audible next to the mid signal. The relative
/// bar is 34 dB below the mid at fine quantisation (pulse targets of
/// four times the default and up) and rises as the rate control
/// coarsens the pulses — 22 dB below the mid at the default — up to
/// 12 dB below it. A side frame costs its header whatever it carries,
/// and with the side quantised in proportion to its level (see
/// [`side_pulse_target`]) a weak side frame at a coarse target buys
/// little more than that header; a starved mid is the worse loss.
pub(crate) fn side_worth_coding(side_rms: f64, mid_rms: f64, pulse_target: f64) -> bool {
    let relative = (0.08 * TARGET_PULSE_RMS / pulse_target.max(1e-9)).clamp(0.02, 0.25);
    side_rms > MID_ONLY_SIDE_RMS.max(relative * mid_rms)
}

/// Exponent of the side/mid level ratio in [`side_pulse_target`].
const SIDE_TARGET_EXPONENT: f64 = 0.75;

/// The side channel's excitation-pulse target for an interval whose
/// mid channel is coded at `mid_target`, from the interval's side
/// (prediction residual) and mid RMS.
///
/// The §4.2.7.4 gain selection quantises each channel relative to its
/// own level, so one pulse target for both channels gives the side the
/// same signal-to-noise ratio — and about the same bits — as the mid,
/// however weak it is. The decoder's §4.2.8 unmix adds the two
/// channels' coding noise into left and right, so the side's noise
/// only needs to stay near the mid's in absolute terms: the side
/// target scales with the level ratio. The exponent below one leans
/// toward equal SNR (measured over the README matrix: 0.75 beats both
/// 0.5 and 1.0 on stereo music and speech; the stereo image error
/// moves by under 0.1 dB).
pub(crate) fn side_pulse_target(mid_target: f64, side_rms: f64, mid_rms: f64) -> f64 {
    let r = (side_rms / mid_rms.max(1e-9)).clamp(1e-3, 4.0);
    mid_target * r.powf(SIDE_TARGET_EXPONENT)
}

/// Feed a stereo pair's analyzers the SILK bitrate (b/s) each one
/// shapes its coding noise for (see [`shaping_spread`]): the elected
/// `total_bps` split by the side channel's measured share of the
/// recent packets' bits. The chirp spread follows the bits a channel
/// actually spends: a near-mono pair puts almost all of them in the
/// mid, which then shapes like a mono stream at the full rate. Before
/// the first measured packet (`side_share` `None`) nothing is fed, so
/// a fresh analyzer keeps the §5.2.3.3 pair for that one packet and
/// then starts its average from the first measured split.
pub(crate) fn note_stereo_shaping_rates(
    mid: &mut ChannelAnalyzer,
    side: &mut ChannelAnalyzer,
    total_bps: f64,
    seconds: f64,
    side_share: Option<f64>,
) {
    if let Some(share) = side_share {
        let share = share.clamp(0.0, 1.0);
        mid.note_shaping_rate(total_bps * (1.0 - share), seconds);
        side.note_shaping_rate(total_bps * share, seconds);
    }
}

/// Fold one packet's measured side-channel bit share into the running
/// estimate [`note_stereo_shaping_rates`] reads.
pub(crate) fn update_side_share(share: &mut Option<f64>, side_bits: u32, total_bits: u32) {
    if total_bits == 0 {
        return;
    }
    let now = (f64::from(side_bits) / f64::from(total_bits)).clamp(0.0, 1.0);
    // Halfway toward the newest packet; the analyzers' own rate
    // average (SHAPING_RATE_TAU_S) smooths the rest.
    *share = Some(share.map_or(now, |prev| prev + 0.5 * (now - prev)));
}

/// Deepest floor-encoding knob (see
/// [`ChannelAnalyzer::set_pulse_target`]): a knob of
/// `-FLOOR_DEPTH_MAX` or below codes the cheapest §4.2.7.5 index set.
pub(crate) const FLOOR_DEPTH_MAX: f64 = 8.0;

/// §4.2.7.5 NLSF rate weight (weighted-error units per bit) of floor
/// knob `-1`; every further unit of depth quadruples it.
const FLOOR_NLSF_LAMBDA_BASE: f64 = 5.0e8;

/// RFC 6716 Table 6 stage-1 PDF of the §4.2.7.1 stereo weights
/// (`/256`), for the floor encoding's rate-aware weight choice.
const STEREO_STAGE1_PDF: [u8; 25] = [
    7, 2, 1, 1, 1, 10, 24, 8, 1, 1, 3, 23, 92, 23, 3, 1, 1, 8, 24, 10, 1, 1, 1, 2, 7,
];

/// The §4.2.7.3 frame types a deeper floor encoding chooses among,
/// with their symbol cost in bits (Table 9: VAD set → unvoiced low
/// 24/256, high 74/256; VAD clear → inactive low 26/256, high
/// 230/256).
const FLOOR_FRAME_TYPES: [(SignalType, QuantizationOffsetType, f64); 4] = [
    (SignalType::Unvoiced, QuantizationOffsetType::Low, 3.415),
    (SignalType::Unvoiced, QuantizationOffsetType::High, 1.790),
    (SignalType::Inactive, QuantizationOffsetType::Low, 3.300),
    (SignalType::Inactive, QuantizationOffsetType::High, 0.154),
];

/// Log-gain steps (§4.2.7.4, ~1.37 dB each) that offset the high
/// quantization offset's 2.4× louder pulse-less excitation (Table 53:
/// 60 vs 25 for unvoiced / inactive frames).
const FLOOR_HIGH_OFFSET_STEPS: u8 = 6;

/// RFC 6716 Table 11 gain-MSB PDFs (`/256`) for inactive and unvoiced
/// frames.
const GAIN_MSB_PDF_INACTIVE: [u8; 8] = [32, 112, 68, 29, 12, 1, 1, 1];
const GAIN_MSB_PDF_UNVOICED: [u8; 8] = [2, 17, 45, 60, 62, 47, 19, 4];

/// Rate weight (squared Q13 weight error per bit) of the floor
/// encoding's §4.2.7.1 stage-1 choice.
const FLOOR_STEREO_WEIGHT_LAMBDA: f64 = 1.0e6;

/// Bisection steps of the floor-depth search (see [`elect_by_size`]).
const FLOOR_BISECTION_STEPS: usize = 5;

/// The NLSF rate weight of a floor knob `q <= 0` (`0` → none, the
/// distortion-only quantiser).
fn floor_nlsf_lambda(q: f64) -> f64 {
    if q >= 0.0 {
        0.0
    } else if q <= -FLOOR_DEPTH_MAX {
        f64::INFINITY
    } else {
        FLOOR_NLSF_LAMBDA_BASE * 4f64.powf(-q - 1.0)
    }
}

/// Rate weight of the §5.2.3.5 NLSF search for ordinary frames at a
/// per-channel SILK rate of 16 kb/s, in the units of
/// [`crate::silk_nlsf_quantize::NlsfQuantized::weighted_err`] per bit.
/// It scales inversely with the rate: a bit of envelope precision is
/// worth more pulses the fewer pulses a frame has.
const NLSF_RD_LAMBDA_16K: f64 = 1.0e8;

/// The ordinary frames' NLSF rate weight at a per-channel SILK rate of
/// `rate_bps` (`0` = unknown: the distortion-only search). MB keeps the
/// distortion-only search: there the rate weight raised the speech
/// noise-to-mask ratio more than it bought in SNR.
fn nlsf_rate_lambda(bandwidth: Bandwidth, rate_bps: f64) -> f64 {
    if bandwidth == Bandwidth::Mb || rate_bps <= 0.0 {
        0.0
    } else {
        NLSF_RD_LAMBDA_16K * 16_000.0 / rate_bps
    }
}

/// Time constant of each of the two cascaded one-pole low-passes that
/// estimate the input's DC offset ([`ChannelAnalyzer::dc_block`]).
const DC_ESTIMATE_TAU_S: f64 = 0.2;

/// DC offset (in full-scale units) above which the estimate starts
/// being removed; at twice this it is removed in full.
const DC_REMOVE_THRESHOLD: f64 = 1.0e-3;

/// The SILK internal sample rate of a bandwidth (§4.2.9 Table 54).
fn internal_rate_hz(bandwidth: Bandwidth) -> f64 {
    match bandwidth {
        Bandwidth::Nb => 8_000.0,
        Bandwidth::Mb => 12_000.0,
        _ => 16_000.0,
    }
}

/// Frame RMS below which a frame is coded INACTIVE (§4.2.7.3 frame
/// type 0, VAD flag clear) — the signal-derived §4.2.3 VAD decision.
pub(crate) const ACTIVITY_RMS: f64 = 1.0e-3;

/// §2.1.9: "When DTX is enabled, only one frame is encoded every
/// 400 milliseconds." — the refresh cadence of a DTX run in tenths
/// of a millisecond: once this much suppressed time has accumulated,
/// one packet is coded so the decoder's comfort-noise floor stays
/// current. (Tenths so the 2.5 ms CELT frame divides evenly.)
pub(crate) const DTX_REFRESH_TENTHS_MS: u32 = 4_000;

/// Consecutive fully-inactive packets the encoder still TRANSMITS
/// before the first §2.1.9 suppression (a documented crate choice —
/// RFC 6716 constrains only the wire format and the refresh cadence).
/// The hangover carries the §4.2.5 LBRR of the last active packet in
/// a coded packet and hands the decoder-side §4.4 hold a coded
/// noise-floor landing before the stream goes quiet.
const DTX_HANGOVER_PACKETS: u32 = 2;

/// §2.1.9 DTX driver shared by the encoder arms: decides, per packet,
/// whether to suppress it (replace it with the 1-byte TOC-only marker
/// — a single §3.2.1 zero-length frame) instead of transmitting the
/// coded packet.
///
/// A packet is suppressed when DTX is enabled, every §4.2.2 interval
/// of it sits below the [`ACTIVITY_RMS`] activity floor, no §4.2.5
/// LBRR redundancy of an active packet is pending, at least
/// [`DTX_HANGOVER_PACKETS`] consecutive inactive packets have been
/// transmitted first, and less than [`DTX_REFRESH_MS`] of suppressed
/// time has accumulated since the last coded packet.
#[derive(Debug, Clone, Default)]
pub(crate) struct DtxState {
    pub(crate) enabled: bool,
    /// Consecutive fully-inactive packets seen (coded or suppressed).
    inactive_run: u32,
    /// Suppressed time since the last coded packet, in tenths of ms.
    suppressed_tenths: u32,
    /// At least one packet was suppressed since the last coded one:
    /// the next coded packet is a DTX *resume* (see
    /// [`Self::take_resume`]).
    resumed: bool,
    /// One-shot: suppress the next packet whatever its activity (see
    /// [`Self::force_suppress_next`]).
    force_suppress: bool,
}

impl DtxState {
    /// Advance the driver by one packet and return whether that
    /// packet is suppressed. Must be called exactly once per
    /// `encode_packet`, before any state-carrying analysis.
    pub(crate) fn step(
        &mut self,
        all_inactive: bool,
        lbrr_pending_active: bool,
        packet_tenths_ms: u32,
    ) -> bool {
        if std::mem::take(&mut self.force_suppress) {
            self.resumed = true;
            return true;
        }
        if !self.enabled {
            return false;
        }
        if !all_inactive {
            self.inactive_run = 0;
            self.suppressed_tenths = 0;
            return false;
        }
        self.inactive_run = self.inactive_run.saturating_add(1);
        if lbrr_pending_active || self.inactive_run <= DTX_HANGOVER_PACKETS {
            self.suppressed_tenths = 0;
            return false;
        }
        if self.suppressed_tenths >= DTX_REFRESH_TENTHS_MS {
            // §2.1.9 refresh: code this packet.
            self.suppressed_tenths = 0;
            return false;
        }
        self.suppressed_tenths += packet_tenths_ms;
        self.resumed = true;
        true
    }

    /// Whether the packet being coded is the FIRST coded packet after
    /// one or more suppressed ones (clears the flag). A decoder's
    /// §4.2.7.9 output history at that point is its own §4.4
    /// concealment — non-normative, so different decoders legitimately
    /// hold different signals there. The resume packet's first frame
    /// is therefore coded WITHOUT LTP (unvoiced type): its
    /// reconstruction depends only on coded bits (the residual LPC
    /// memory is concealment-level, vanishing against active
    /// content), and every later frame's 18 ms LTP window lies inside
    /// coded output again — the §4.2.7.6.3 error-containment intent,
    /// applied at the encoder.
    pub(crate) fn take_resume(&mut self) -> bool {
        std::mem::take(&mut self.resumed)
    }

    /// Drop the run counters (encoder reset / DTX toggled).
    pub(crate) fn reset(&mut self) {
        self.inactive_run = 0;
        self.suppressed_tenths = 0;
        self.resumed = false;
        self.force_suppress = false;
    }

    /// Suppress the next packet (one zero-length §3.2.1 frame, the
    /// decoder conceals it) even with DTX off: the last resort of a
    /// hard-CBR packet whose coarsest coding cannot fit its fixed size
    /// (§2.1.8 — the size of a CBR packet must not depend on the
    /// signal). The next coded packet gets the usual resume treatment.
    pub(crate) fn force_suppress_next(&mut self) {
        self.force_suppress = true;
    }
}

/// What [`ChannelAnalyzer::front_analysis`] is memoised on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrontKey {
    /// Running hash of every sample that entered the input history.
    history: u64,
    /// Hash of the frame's samples.
    frame: u64,
    ten_ms: bool,
    prev_lag: Option<i32>,
    force_unvoiced: bool,
    ltp_capped: bool,
    /// Bit pattern of the floor NLSF rate weight.
    floor_lambda: u64,
    /// Bit pattern of the ordinary frames' NLSF rate weight.
    nlsf_lambda: u64,
}

/// The rate-independent half of one frame's analysis.
#[derive(Debug)]
struct FrontAnalysis {
    active: bool,
    input_energy: f64,
    nq: crate::silk_nlsf_quantize::NlsfQuantized,
    a_q12: Vec<i32>,
    a_hat: Vec<f64>,
    voiced: bool,
    ltp_symbols: Option<LtpSymbols>,
    ltp_params: Option<LtpFrameParams>,
    decoded_primary: Option<i32>,
    /// White-noise gain of the quantised synthesis filter.
    synth_noise_gain: f64,
    /// RMS of the long-term prediction residual per subframe.
    residual_rms: [f64; LTP_MAX_SUBFRAMES],
    /// RMS of the input per subframe.
    signal_rms: [f64; LTP_MAX_SUBFRAMES],
}

/// Entries the front-analysis memo keeps (three frames a packet, the
/// regular and the redundancy pass, capped and uncapped).
const FRONT_CACHE_ENTRIES: usize = 16;

type FrontCache = Arc<Mutex<Vec<(FrontKey, Arc<FrontAnalysis>)>>>;

/// 64-bit FNV-1a over the bit patterns of a block of samples.
fn hash_samples(pcm: &[f32]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &v in pcm {
        h = (h ^ u64::from(v.to_bits())).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Chain a frame's hash into the running history hash.
fn chain_hash(history: u64, frame: u64) -> u64 {
    (history.rotate_left(17) ^ frame).wrapping_mul(0x0000_0100_0000_01b3)
}

/// One channel's fully analysed SILK frame: every Table-5 symbol
/// (owned) plus the encoder's decode-mirror monitoring.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalyzedFrame {
    /// Steps 1-3 header symbols (stereo parts filled by the caller).
    pub header: SilkHeaderSymbols,
    /// §4.2.7.4 per-subframe gain symbols.
    pub gains: Vec<GainSymbol>,
    /// §4.2.7.5.1 stage-1 index.
    pub lsf_stage1: u8,
    /// §4.2.7.5.2 stage-2 indices.
    pub i2: Vec<i8>,
    /// §4.2.7.6 symbols (voiced frames only).
    pub ltp: Option<LtpSymbols>,
    /// §4.2.7.7 LCG seed.
    pub lcg_seed: u8,
    /// §4.2.7.8.1 rate level.
    pub rate_level: u8,
    /// §4.2.7.8.2 per-block extra-LSB counts.
    pub lsb_counts: Vec<u8>,
    /// §4.2.7.8 signed excitation values.
    pub e_raw: Vec<i32>,
    /// The internal-rate signal the decoder will reconstruct.
    pub reconstructed: Vec<f32>,
    /// Whether the frame was coded voiced.
    pub voiced: bool,
    /// §4.2.7.5.5 factor: `Some(4)` on a 20 ms frame (no interpolation
    /// split), `None` on a 10 ms frame (the factor is not stored).
    pub lsf_interp_w_q2: Option<u8>,
}

impl AnalyzedFrame {
    /// Borrow the owned symbols as the [`SilkFrameSymbols`] view the
    /// §4.2 packet writers consume.
    pub fn symbols(&self) -> SilkFrameSymbols<'_> {
        SilkFrameSymbols {
            header: self.header,
            gains: &self.gains,
            lsf_stage1: self.lsf_stage1,
            lsf_stage2_i2: &self.i2,
            lsf_interp_w_q2: self.lsf_interp_w_q2,
            ltp: self.ltp,
            lcg_seed: self.lcg_seed,
            excitation: ExcitationSymbols {
                rate_level: self.rate_level,
                lsb_counts: &self.lsb_counts,
                e_raw: &self.e_raw,
            },
        }
    }
}

/// The per-channel §5.2.3 analysis chain with its carried state
/// (input history, §4.2.7.9 synthesis histories, cross-packet gain
/// clamp base). One instance per coded channel.
#[derive(Debug, Clone)]
pub struct ChannelAnalyzer {
    bandwidth: Bandwidth,
    d_lpc: usize,
    /// Input history (internal rate) for whitening + pitch lookback.
    hist: Vec<f64>,
    /// RFC 6716 Figure 20 "optional high-pass filter" state: the
    /// two-stage DC estimate of [`Self::dc_block`] and its smoothing
    /// coefficient.
    dc_lp1: f64,
    dc_lp2: f64,
    dc_coef: f64,
    /// Running hash of the samples that entered `hist`.
    hist_chain: u64,
    /// Memo of the rate-independent analysis, shared by clones.
    front_cache: FrontCache,
    /// Carried §4.2.7.9 synthesis histories (decoder-authoritative).
    ltp_state: LtpSynthState,
    lpc_state: LpcSynthState,
    /// The decoder's own synthesis, run on every frame this analyzer
    /// writes: its output is the frame's reconstruction, and the
    /// float histories above are re-read from it after each frame so
    /// the quantiser's model of the decoder cannot drift.
    core: crate::silk_decode_core::SilkCoreState,
    /// Cross-packet §4.2.7.4 clamp base.
    prev_log_gain: Option<u8>,
    /// Intra-packet §4.2.7.6.1 relative-lag base: the previous frame's
    /// decoded primary lag when that frame was voiced. Cleared at every
    /// packet boundary (the first frame of an Opus frame always codes
    /// its lag absolutely).
    prev_lag: Option<i32>,
    /// Target excitation-pulse RMS of the gain selection — the
    /// quantization-rate knob ([`TARGET_PULSE_RMS`] by default,
    /// adjustable via [`ChannelAnalyzer::set_pulse_target`], halved
    /// by [`LBRR_RATE_RATIO`] on a re-armed LBRR re-encoder).
    pulse_rms: f64,
    /// Set by [`Self::set_pulse_target`] (the rate-control election
    /// path): engages the §5.2.3.8 noise-shaped quantizer for pulse
    /// targets below the default. Default-quality encoders (and their
    /// LBRR re-encoders) never set it, so their behaviour is exactly
    /// the pure closed-loop tracker.
    rate_control: bool,
    /// The floor encoding is selected (see
    /// [`Self::set_pulse_target`]).
    floor_encoding: bool,
    /// The floor encoding's §4.2.7.5 NLSF rate weight (`0` = the
    /// distortion-only quantiser; see [`floor_nlsf_lambda`]).
    floor_nlsf_lambda: f64,
    /// The stream has a hard packet-size ceiling (hard CBR): the
    /// floor encoding may be used.
    hard_ceiling: bool,
    /// When set (LBRR re-encoders), active frames are coded UNVOICED —
    /// the LBRR sequence synthesizes from a fresh §4.2.7.9 state on
    /// both sides, so an LTP filter would predict from an all-zero
    /// history: no prediction gain, and the closed-loop pulses would
    /// have to carry the entire un-predicted signal at enormous rate.
    force_unvoiced: bool,
    /// §5.2.3.8 delayed-decision state count (1 = the single-state
    /// closed-loop quantiser; 2–4 the multi-state trellis, 2 by
    /// default — see [`ChannelAnalyzer::set_nsq_delayed_decision`]).
    nsq_states: usize,
    /// §4.2.5 / §2.1.7 LBRR rate ratio applied by
    /// [`Self::rearm_for_lbrr`] ([`LBRR_RATE_RATIO`] by default; the
    /// loss-optimised mode raises it toward
    /// [`LBRR_MAX_RATE_RATIO`]).
    lbrr_ratio: f64,
    /// Smoothed per-channel SILK bitrate (b/s) the rate control is
    /// electing packets for (`0` = unknown: the §5.2.3.3 chirps
    /// exactly). Drives [`shaping_spread`].
    shaping_rate_bps: f64,
    /// The same smoothed rate as seen by the §5.2.3.5 NLSF search's
    /// rate weight (see [`nlsf_rate_lambda`]); tracked apart from
    /// [`Self::shaping_rate_bps`] only so tests can hold either fixed.
    envelope_rate_bps: f64,
    /// Whether ordinary frames weigh the NLSF search by rate (off
    /// while in-band FEC is armed: see [`Self::set_envelope_rd`]).
    envelope_rd: bool,
}

impl ChannelAnalyzer {
    /// Create an analyzer for one SILK internal bandwidth (NB / MB /
    /// WB; SWB / FB are rejected — SILK never codes them).
    pub fn new(bandwidth: Bandwidth) -> Result<Self, Error> {
        let d_lpc = match bandwidth {
            Bandwidth::Nb | Bandwidth::Mb => D_LPC_NB_MB,
            Bandwidth::Wb => D_LPC_WB,
            _ => return Err(Error::MalformedPacket),
        };
        let (_, lag_max, _) = lag_range(bandwidth)?;
        let hist_len = lag_max as usize + 2 + d_lpc;
        Ok(Self {
            bandwidth,
            d_lpc,
            hist: vec![0.0; hist_len],
            dc_lp1: 0.0,
            dc_lp2: 0.0,
            dc_coef: 1.0 - (-1.0 / (DC_ESTIMATE_TAU_S * internal_rate_hz(bandwidth))).exp(),
            hist_chain: 0,
            front_cache: Arc::new(Mutex::new(Vec::new())),
            ltp_state: LtpSynthState::new(bandwidth)?,
            lpc_state: LpcSynthState::new(bandwidth)?,
            core: crate::silk_decode_core::SilkCoreState::new(bandwidth)?,
            prev_log_gain: None,
            prev_lag: None,
            pulse_rms: TARGET_PULSE_RMS,
            rate_control: false,
            floor_encoding: false,
            floor_nlsf_lambda: 0.0,
            hard_ceiling: false,
            force_unvoiced: false,
            nsq_states: DEFAULT_NSQ_STATES,
            lbrr_ratio: LBRR_RATE_RATIO,
            shaping_rate_bps: 0.0,
            envelope_rate_bps: 0.0,
            envelope_rd: true,
        })
    }

    /// Reset all carried state (matches a §4.5.2 decoder reset, or
    /// the decoder's side-channel state clear after an uncoded side
    /// frame).
    pub fn reset(&mut self) {
        for v in self.hist.iter_mut() {
            *v = 0.0;
        }
        self.hist_chain = 0;
        self.ltp_state.reset();
        self.lpc_state.reset();
        self.core.reset();
        self.prev_log_gain = None;
        self.prev_lag = None;
    }

    /// The ordinary frames' NLSF rate weight in force.
    fn nlsf_lambda(&self) -> f64 {
        if self.envelope_rd {
            nlsf_rate_lambda(self.bandwidth, self.envelope_rate_bps)
        } else {
            0.0
        }
    }

    /// Re-read the quantiser's float histories from the decoder
    /// mirror's state.
    fn resync_from_core(&mut self) {
        let out_hist: Vec<f32> = self
            .core
            .out_history()
            .iter()
            .map(|&v| f32::from(v) / 32768.0)
            .collect();
        let lpc_tail: Vec<f32> = self
            .core
            .lpc_memory()
            .iter()
            .map(|&v| (v / 32768.0) as f32)
            .collect();
        self.ltp_state.resync(&out_hist, &lpc_tail);
        self.lpc_state.set_history(&lpc_tail);
    }

    /// Roll the input history past one frame the encoder decided NOT
    /// to transmit (§2.1.9 DTX suppression): the analysis lookback
    /// stays contiguous with the true signal while every
    /// decoder-authoritative mirror — the §4.2.7.9 synthesis
    /// histories and the cross-packet §4.2.7.4 clamp base — stays
    /// FROZEN, because the decoder decodes nothing for a §3.2.1
    /// zero-length frame and its state does not advance either. The
    /// first coded frame after a DTX run therefore reconstructs
    /// bit-exactly on both sides.
    pub fn skip_frame_untransmitted(&mut self, pcm: &[f32]) {
        let filtered = self.dc_block(pcm);
        let pcm = &filtered[..];
        let keep = self.hist.len();
        self.hist.extend(pcm.iter().map(|&v| f64::from(v)));
        let cut = self.hist.len() - keep;
        self.hist.drain(..cut);
        self.hist_chain = chain_hash(self.hist_chain, hash_samples(pcm));
        // The decoder conceals a frame it receives nothing for; run
        // the same concealment on the mirror so both sides hold the
        // same histories when coding resumes.
        if let Ok(n) = subframe_samples(self.bandwidth) {
            let frame_size = if pcm.len() == 2 * n {
                SilkFrameSize::TenMs
            } else {
                SilkFrameSize::TwentyMs
            };
            let _ = crate::silk_decode_core::conceal_core(&mut self.core, frame_size);
            self.resync_from_core();
        }
    }

    /// RFC 6716 Figure 20's optional input high-pass, reduced to DC
    /// removal. The LP layer cannot code a DC offset economically:
    /// every sample of the LPC residual carries it, so a constant (or
    /// DC-dominated) input turns into a dense pulse train several times
    /// the rate target, which can outgrow the §3.2.1 frame limit —
    /// while nothing audible lives there.
    ///
    /// The offset is estimated by two cascaded one-pole low-passes
    /// (time constant [`DC_ESTIMATE_TAU_S`] each) and subtracted once
    /// it exceeds [`DC_REMOVE_THRESHOLD`] (faded in up to twice that).
    /// Zero-mean content leaves the estimate far below the threshold,
    /// so it passes bit-exactly unchanged; a frame below the activity
    /// floor always passes unchanged (subtracting a decaying estimate
    /// from digital silence would create a signal to code).
    fn dc_block(&mut self, pcm: &[f32]) -> Vec<f32> {
        let bypass = interval_rms(pcm) < ACTIVITY_RMS;
        pcm.iter()
            .map(|&v| {
                let x = f64::from(v);
                self.dc_lp1 += self.dc_coef * (x - self.dc_lp1);
                self.dc_lp2 += self.dc_coef * (self.dc_lp1 - self.dc_lp2);
                let d = self.dc_lp2;
                let g = (d.abs() / DC_REMOVE_THRESHOLD - 1.0).clamp(0.0, 1.0);
                if bypass || g == 0.0 {
                    v
                } else {
                    (x - g * d) as f32
                }
            })
            .collect()
    }

    /// Force the next analysed frame(s) to code UNVOICED (no LTP) —
    /// the §2.1.9 DTX resume treatment (see the LBRR re-encoder's
    /// standing `force_unvoiced` for the other user of the flag).
    pub(crate) fn set_force_unvoiced(&mut self, on: bool) {
        self.force_unvoiced = on;
    }

    /// Re-arm a CLONE of a channel analyzer as the §4.2.5 LBRR
    /// re-encoder for the packet the clone was snapshotted BEFORE: the
    /// FEC decoder synthesizes LBRR frames from a fresh §4.2.7.9 state
    /// and the LBRR sequence codes its first gain independently with no
    /// clamp base, so the closed-loop mirror starts fresh too. The
    /// input history is kept — it only conditions the analysis — and
    /// the pulse target drops to the reduced LBRR rate.
    pub fn rearm_for_lbrr(&mut self) {
        self.ltp_state.reset();
        self.lpc_state.reset();
        self.core.reset();
        self.prev_log_gain = None;
        self.prev_lag = None;
        self.pulse_rms *= self.lbrr_ratio;
        self.force_unvoiced = true;
        // The redundant copy is a low-rate encode: keep the §5.2.3.3
        // chirps as specified.
        self.shaping_rate_bps = 0.0;
    }

    /// Feed the per-channel SILK bitrate (b/s) one packet of
    /// `seconds` is being elected for. The analyzer keeps a one-pole
    /// average of it (time constant [`SHAPING_RATE_TAU_S`]) that sets
    /// the noise-shaping chirp spread (see [`shaping_spread`]).
    pub(crate) fn note_shaping_rate(&mut self, bps: f64, seconds: f64) {
        if !(bps.is_finite() && bps > 0.0 && seconds > 0.0) {
            return;
        }
        if self.shaping_rate_bps <= 0.0 {
            self.shaping_rate_bps = bps;
        } else {
            let a = seconds / (seconds + SHAPING_RATE_TAU_S);
            self.shaping_rate_bps += a * (bps - self.shaping_rate_bps);
        }
        if self.envelope_rate_bps <= 0.0 {
            self.envelope_rate_bps = bps;
        } else {
            let a = seconds / (seconds + SHAPING_RATE_TAU_S);
            self.envelope_rate_bps += a * (bps - self.envelope_rate_bps);
        }
    }

    /// Arm or disarm the rate-weighted §5.2.3.5 NLSF search of
    /// ordinary frames. An encoder with in-band FEC armed disarms it:
    /// the LBRR copy stands in for a coarsened envelope it does not
    /// share, and on loss the measured recovery then tracked the
    /// clean decode worse than the precise envelope's.
    pub(crate) fn set_envelope_rd(&mut self, on: bool) {
        self.envelope_rd = on;
    }

    /// Set the §4.2.5 LBRR rate ratio applied when a clone of this
    /// analyzer is [re-armed](Self::rearm_for_lbrr) as an LBRR
    /// re-encoder (clamped to `0.25..=1.0`; default
    /// [`LBRR_RATE_RATIO`]). The §2.1.7 loss-optimised mode drives it
    /// from the expected loss percentage.
    pub fn set_lbrr_rate_ratio(&mut self, ratio: f64) {
        self.lbrr_ratio = ratio.clamp(0.25, 1.0);
    }

    /// Declare that packets have a hard size ceiling (hard CBR). The
    /// rate election then falls back to the floor encoding when every
    /// ordinary attempt overshoots, trading the level guard for the
    /// size; without it an overshooting packet stands and the rate
    /// control repays it.
    pub fn set_hard_ceiling(&mut self, hard: bool) {
        self.hard_ceiling = hard;
    }

    /// Whether packets have a hard size ceiling.
    pub(crate) fn hard_ceiling(&self) -> bool {
        self.hard_ceiling
    }

    /// Whether the floor encoding is selected.
    pub(crate) fn floor_encoding(&self) -> bool {
        self.floor_encoding
    }

    /// §4.2.7.1 stereo weights for a frame coded with this (mid)
    /// analyzer's settings: nearest weights ordinarily; under a deeper
    /// floor encoding the stage-1 index also pays for its bits (Table 6
    /// spends 1.5 bits on the near-zero row and up to 8 elsewhere —
    /// the floor codes the side channel not at all, so the weights only
    /// steer the decoder's mid-to-side prediction).
    pub(crate) fn quantize_stereo_weights(
        &self,
        target: StereoPredictionWeights,
    ) -> StereoWeightSymbols {
        if self.floor_nlsf_lambda <= 0.0 {
            return StereoWeightSymbols::quantize(target);
        }
        let lambda = if self.floor_nlsf_lambda.is_finite() {
            FLOOR_STEREO_WEIGHT_LAMBDA
        } else {
            f64::INFINITY
        };
        let mut best: Option<(f64, f64, StereoWeightSymbols)> = None;
        for n in 0..=24u8 {
            let bits = (256.0 / f64::from(STEREO_STAGE1_PDF[usize::from(n)])).log2();
            for i0 in 0..=2u8 {
                for i1 in 0..=4u8 {
                    for i2 in 0..=2u8 {
                        for i3 in 0..=4u8 {
                            let cand = StereoWeightSymbols { n, i0, i1, i2, i3 };
                            let w = cand.weights();
                            let e0 = f64::from(w.w0_q13 - target.w0_q13);
                            let e1 = f64::from(w.w1_q13 - target.w1_q13);
                            let err = e0 * e0 + e1 * e1;
                            let (key, tie) = if lambda.is_infinite() {
                                (bits, err)
                            } else {
                                (err + lambda * bits, bits)
                            };
                            if best
                                .as_ref()
                                .is_none_or(|(k, t, _)| key < *k || (key == *k && tie < *t))
                            {
                                best = Some((key, tie, cand));
                            }
                        }
                    }
                }
            }
        }
        best.map_or_else(|| StereoWeightSymbols::quantize(target), |(_, _, c)| c)
    }

    /// The current excitation-pulse RMS target — the SILK-layer
    /// quantization-rate knob (higher → finer excitation → more bits).
    #[must_use]
    pub fn pulse_target(&self) -> f64 {
        self.pulse_rms
    }

    /// Set the excitation-pulse RMS target (clamped to the encoder's
    /// selectable range). The §4.2.7.4 gain selection scales each
    /// subframe's coded gain so the pulses land on this RMS, which is
    /// how the rate control trades quantization precision for bits.
    ///
    /// A target of zero (or below) selects the **floor encoding**: no
    /// excitation pulses at all, with the gains lowered until the
    /// decoder's pulse-less output is no louder than the input. It is
    /// the smallest packet the frame's side information allows at full
    /// side-information precision — what the rate election falls back
    /// to when every ordinary attempt overshoots its byte target.
    /// Negative targets select deeper floors that also economise on
    /// the side information: a rate-weighted §4.2.7.5 NLSF choice
    /// (weight growing 4× per unit of depth, the cheapest index set
    /// from `-8` down), one gain for the whole frame, the cheapest
    /// §4.2.7.3 frame type and, on a stereo mid channel, cheap
    /// §4.2.7.1 weights.
    pub fn set_pulse_target(&mut self, rms: f64) {
        self.pulse_rms = rms.clamp(PULSE_TARGET_MIN, PULSE_TARGET_MAX);
        self.rate_control = true;
        self.floor_encoding = rms <= 0.0 && self.hard_ceiling;
        self.floor_nlsf_lambda = if self.floor_encoding {
            floor_nlsf_lambda(rms)
        } else {
            0.0
        };
    }

    /// Stereo side analyzer: take the pulse target for an interval
    /// from the `mid` analyzer's (see [`side_pulse_target`]) when the
    /// mid runs under rate control with ordinary (non-floor) targets.
    pub(crate) fn follow_mid_target(&mut self, mid: &ChannelAnalyzer, side_rms: f64, mid_rms: f64) {
        if mid.rate_control && !mid.floor_encoding {
            self.set_pulse_target(side_pulse_target(mid.pulse_rms, side_rms, mid_rms));
        }
    }

    /// Arm the §5.2.3.8 delayed-decision noise shaping quantiser with
    /// `n_states` trellis states (clamped to `1..=4`; the §4.2.7.7
    /// seed alphabet bounds useful diversity at 4). With `n_states >
    /// 1` every frame runs the multi-state trellis, which also elects
    /// the frame's coded seed; `1` selects the single-state
    /// quantiser. The default is 2 (complexity rung 4).
    pub fn set_nsq_delayed_decision(&mut self, n_states: usize) {
        self.nsq_states = n_states.clamp(1, MAX_DEL_DEC_STATES);
    }

    /// Mark a §4.2.4 LBRR-flag gap (an interval with no LBRR frame):
    /// the next coded LBRR frame codes its gain independently and its
    /// lag absolutely again, mirroring the packet writer's and the
    /// decoder's gap handling.
    pub fn mark_lbrr_gap(&mut self) {
        self.prev_log_gain = None;
        self.prev_lag = None;
    }

    /// Steps 0–3 of the frame analysis — activity, short-term
    /// prediction (§5.2.3.4) with its §4.2.7.5 quantisation, pitch
    /// (§5.2.3.2) and long-term prediction (§5.2.3.6) — which depend on
    /// the input, the input history and the relative-lag base only.
    /// The result is memoised by content, so every trial encode of one
    /// packet's rate election (each on a clone of this analyzer) pays
    /// for it once.
    fn front_analysis(
        &self,
        pcm: &[f32],
        frame_size: SilkFrameSize,
        ltp_capped: bool,
    ) -> Result<Arc<FrontAnalysis>, Error> {
        let key = FrontKey {
            history: self.hist_chain,
            frame: hash_samples(pcm),
            ten_ms: frame_size == SilkFrameSize::TenMs,
            prev_lag: self.prev_lag,
            force_unvoiced: self.force_unvoiced,
            ltp_capped,
            floor_lambda: self.floor_nlsf_lambda.to_bits(),
            nlsf_lambda: self.nlsf_lambda().to_bits(),
        };
        if let Ok(cache) = self.front_cache.lock()
            && let Some((_, hit)) = cache.iter().find(|(k, _)| *k == key)
        {
            return Ok(Arc::clone(hit));
        }
        let fresh = Arc::new(self.front_analysis_uncached(pcm, frame_size, ltp_capped)?);
        if let Ok(mut cache) = self.front_cache.lock() {
            if cache.len() >= FRONT_CACHE_ENTRIES {
                cache.remove(0);
            }
            cache.push((key, Arc::clone(&fresh)));
        }
        Ok(fresh)
    }

    fn front_analysis_uncached(
        &self,
        pcm: &[f32],
        frame_size: SilkFrameSize,
        ltp_capped: bool,
    ) -> Result<FrontAnalysis, Error> {
        let n = subframe_samples(self.bandwidth)?;
        let num_subframes = match frame_size {
            SilkFrameSize::TenMs => 2usize,
            SilkFrameSize::TwentyMs => 4usize,
        };
        let frame_len = n * num_subframes;
        let (lag_min, lag_max, _) = lag_range(self.bandwidth)?;
        let hist_len = self.hist.len();

        // ---- 0. Signal-activity (VAD) decision (§4.2.3). ----
        let input_energy: f64 = pcm.iter().map(|&v| (v as f64) * (v as f64)).sum();
        let active = (input_energy / frame_len as f64).sqrt() >= ACTIVITY_RMS;

        // Contiguous analysis buffer: [history | frame], f64.
        let mut buf = Vec::with_capacity(hist_len + frame_len);
        buf.extend_from_slice(&self.hist);
        buf.extend(pcm.iter().map(|&v| v as f64));

        // ---- 1. Short-term prediction analysis (§5.2.3.4). ----
        // Burg over the frame plus one subframe of history for
        // conditioning; chirp; convert to NLSF with re-conditioning
        // retries; fall back to the uniform spectrum (A(z) = 1).
        let window = &buf[buf.len() - (frame_len + n)..];
        let mut a = burg_lpc(window, self.d_lpc)?;
        bandwidth_expand(&mut a, ANALYSIS_CHIRP);
        let nlsf_target = {
            let mut attempt = a.clone();
            let mut result = lpc_to_nlsf_q15(&attempt);
            let mut tries = 0;
            while result.is_err() && tries < 4 {
                bandwidth_expand(&mut attempt, 0.92);
                result = lpc_to_nlsf_q15(&attempt);
                tries += 1;
            }
            result.unwrap_or_else(|_| {
                (0..self.d_lpc)
                    .map(|k| (32768 * (k + 1) / (self.d_lpc + 1)) as i16)
                    .collect()
            })
        };

        // ---- 2. NLSF quantisation (§4.2.7.5) + decoder LPC. ----
        let nlsf_lambda = self.nlsf_lambda();
        let mut nq = if self.floor_nlsf_lambda > 0.0 {
            // The deeper floor encodings (unvoiced by construction)
            // spend fewer bits on the envelope.
            quantize_nlsf_rd(
                self.bandwidth,
                &nlsf_target,
                SignalType::Unvoiced,
                self.floor_nlsf_lambda,
            )?
        } else if nlsf_lambda > 0.0 {
            quantize_nlsf_rd(
                self.bandwidth,
                &nlsf_target,
                SignalType::Unvoiced,
                nlsf_lambda,
            )?
        } else {
            quantize_nlsf(self.bandwidth, &nlsf_target)?
        };
        let lpc_of =
            |nq: &crate::silk_nlsf_quantize::NlsfQuantized| -> Result<(Vec<i32>, Vec<f64>), Error> {
                let lpc_hat = LpcQ17::from_nlsf(self.bandwidth, nq.nlsf_q15())?
                    .range_limited()
                    .prediction_gain_limited();
                let a_q12 = lpc_hat.a_q12().to_vec();
                let a_hat: Vec<f64> = a_q12.iter().map(|&c| c as f64 / 4096.0).collect();
                Ok((a_q12, a_hat))
            };
        let (mut a_q12, mut a_hat) = lpc_of(&nq)?;

        // Whitened residual over the whole buffer with the QUANTIZED
        // filter (what the decoder's synthesis will invert).
        let r = lpc_residual(&buf, &[], &a_hat);

        // ---- 3. Pitch analysis + LTP (§5.2.3.2 / §5.2.3.6). ----
        // Skipped for an inactive frame (no LTP search on silence) and
        // for LBRR re-encoders (`force_unvoiced` — LTP has no history
        // to predict from in the fresh-state LBRR sequence).
        let pa = if active && !self.force_unvoiced {
            Some(pitch_analysis(self.bandwidth, &r, hist_len, num_subframes)?)
        } else {
            None
        };
        let voiced = pa.as_ref().is_some_and(|p| p.voiced);
        if voiced && self.floor_nlsf_lambda <= 0.0 && nlsf_lambda > 0.0 {
            // The §4.2.7.5.1 stage-1 PDF depends on the signal type:
            // re-run the rate-weighted search with the voiced costs.
            nq = quantize_nlsf_rd(
                self.bandwidth,
                &nlsf_target,
                SignalType::Voiced,
                nlsf_lambda,
            )?;
            (a_q12, a_hat) = lpc_of(&nq)?;
        }
        let (ltp_symbols, ltp_params, decoded_lags, decoded_primary) = if voiced {
            let pa = pa.as_ref().expect("voiced implies analysis ran");
            // Quantize the primary lag first — relative to the previous
            // frame's decoded lag when §4.2.7.6.1 allows it (a voiced
            // predecessor in the same packet), absolutely otherwise —
            // then re-derive the DECODED subframe lags from the decoded
            // primary so the LTP analysis and the excitation loop see
            // exactly what the decoder will.
            let (lag_sym, decoded_primary) =
                quantize_lag(self.bandwidth, pa.primary_lag, self.prev_lag)?;
            let offs = contour_offsets(self.bandwidth, num_subframes, pa.contour_index)?;
            let mut lags = [0i32; LTP_MAX_SUBFRAMES];
            for (s, slot) in lags.iter_mut().enumerate().take(num_subframes) {
                *slot = (decoded_primary + offs[s] as i32).clamp(lag_min, lag_max);
            }
            // A rate-starved frame leaves the long-term loop to the
            // decoder's zero-pulse noise: keep its gain off unity.
            let max_loop_gain = if ltp_capped {
                crate::silk_ltp_analysis::MAX_LOOP_GAIN
            } else {
                f64::INFINITY
            };
            let lq = crate::silk_ltp_analysis::ltp_analysis_capped(
                self.bandwidth,
                &r,
                hist_len,
                num_subframes,
                &lags[..num_subframes],
                max_loop_gain,
            )?;
            let symbols = LtpSymbols {
                lag: lag_sym,
                contour_index: pa.contour_index,
                periodicity_index: lq.periodicity_index,
                filter_indices: lq.filter_indices,
                // Filled per use (§4.2.7.6.3: packet-first frames only).
                ltp_scaling_index: None,
            };
            let params = LtpFrameParams {
                pitch_lags: lags,
                taps_q7: lq.taps_q7,
                ltp_scaling_q14: 15565,
            };
            (Some(symbols), Some(params), lags, Some(decoded_primary))
        } else {
            (None, None, [0i32; LTP_MAX_SUBFRAMES], None)
        };
        // White-noise gain of the quantised synthesis filter 1/A(z).
        let synth_noise_gain = {
            let a32: Vec<f32> = a_hat.iter().map(|&v| v as f32).collect();
            let g = prediction_gain(&a32);
            if g.is_finite() { g.max(1.0) } else { 1.0e3 }
        };
        let mut residual_rms = [0.0f64; LTP_MAX_SUBFRAMES];
        let mut signal_rms = [0.0f64; LTP_MAX_SUBFRAMES];
        for s in 0..num_subframes {
            let base = hist_len + s * n;
            let mut energy = 0.0f64;
            for i in 0..n {
                let mut v = r[base + i];
                if let Some(p) = &ltp_params {
                    let lag = decoded_lags[s] as usize;
                    for (k, &t) in p.taps_q7[s].iter().enumerate() {
                        v -= t as f64 / 128.0 * r[base + i + 2 - lag - k];
                    }
                }
                energy += v * v;
            }
            residual_rms[s] = (energy / n as f64).sqrt();
            let sig_energy: f64 = pcm[s * n..(s + 1) * n]
                .iter()
                .map(|&v| (v as f64) * (v as f64))
                .sum();
            signal_rms[s] = (sig_energy / n as f64).sqrt();
        }
        Ok(FrontAnalysis {
            active,
            input_energy,
            nq,
            a_q12,
            a_hat,
            voiced,
            ltp_symbols,
            ltp_params,
            decoded_primary,
            synth_noise_gain,
            residual_rms,
            signal_rms,
        })
    }

    /// Analyse one 20 ms internal-rate frame into a complete Table-5
    /// symbol script (stereo header parts left `None`; the stereo
    /// wrapper fills them). Advances every carried state. Equivalent to
    /// [`Self::analyze_frame_at`] with `first_in_packet = true` (the
    /// one-frame-per-packet case).
    pub fn analyze_frame(&mut self, pcm: &[f32]) -> Result<AnalyzedFrame, Error> {
        self.analyze_frame_at(pcm, true)
    }

    /// Analyse one 20 ms internal-rate frame as SILK frame
    /// `first_in_packet ? 0 : k>0` of a (possibly multi-frame) Opus
    /// frame, threading the intra-packet carried state exactly the way
    /// the §4.2.6 regular-frame decode walk threads it:
    ///
    /// * **Gains** (§4.2.7.4): the packet's first frame codes its first
    ///   subframe gain independently (floored against the cross-packet
    ///   clamp base); later frames delta-code it against the previous
    ///   frame's last subframe gain.
    /// * **Pitch lag** (§4.2.7.6.1): the packet's first frame codes its
    ///   primary lag absolutely; a later frame following a VOICED frame
    ///   codes relative to that frame's decoded lag.
    /// * **LTP scaling** (§4.2.7.6.3): present only on the packet's
    ///   first frame.
    /// * **VAD** (§4.2.3 / §4.2.7.3): derived from the signal — a frame
    ///   whose RMS is below the activity floor is coded INACTIVE (frame
    ///   type 0, VAD flag clear), skipping the pitch/LTP search.
    pub fn analyze_frame_at(
        &mut self,
        pcm: &[f32],
        first_in_packet: bool,
    ) -> Result<AnalyzedFrame, Error> {
        self.analyze_frame_sized(pcm, first_in_packet, SilkFrameSize::TwentyMs)
    }

    /// [`Self::analyze_frame_at`] for an explicit SILK frame size: a
    /// 20 ms frame (4 subframes) or the §4.2.2 single 10 ms frame
    /// (2 subframes, whose §4.2.7.5.5 factor is not stored).
    pub fn analyze_frame_sized(
        &mut self,
        pcm: &[f32],
        first_in_packet: bool,
        frame_size: SilkFrameSize,
    ) -> Result<AnalyzedFrame, Error> {
        let filtered = self.dc_block(pcm);
        let pcm = &filtered[..];
        let n = subframe_samples(self.bandwidth)?;
        let num_subframes = match frame_size {
            SilkFrameSize::TenMs => 2usize,
            SilkFrameSize::TwentyMs => 4usize,
        };
        let frame_len = n * num_subframes;
        if pcm.len() != frame_len {
            return Err(Error::MalformedPacket);
        }
        let hist_len = self.hist.len();

        // §4.2.7.6.1: the packet's first frame always codes its lag
        // absolutely — the relative base never crosses a packet.
        if first_in_packet {
            self.prev_lag = None;
        }

        // Steps 0–3 (activity, short-term prediction, pitch, LTP) do
        // not depend on the quantisation-rate knob beyond one switch,
        // so the trial encodes of a packet's rate election share them.
        // The fixed-quality path (no rate knob) caps the long-term
        // loop gain too: on a steady tone an uncapped row recirculates
        // the closed loop's own quantisation noise, and the frame cost
        // swings 2x from frame to frame with the input's sub-sample
        // alignment.
        let ltp_capped = !self.rate_control || self.pulse_rms < TARGET_PULSE_RMS;
        // The floor encoding (a hard ceiling every ordinary attempt
        // overshot) codes the frame unvoiced: no §4.2.7.6 pitch lag,
        // contour or LTP filter bits, the costliest side information
        // a pulse-less frame would otherwise carry.
        let saved_force_unvoiced = self.force_unvoiced;
        self.force_unvoiced |= self.floor_encoding;
        let front = self.front_analysis(pcm, frame_size, ltp_capped);
        self.force_unvoiced = saved_force_unvoiced;
        let front = front?;
        let FrontAnalysis {
            active,
            input_energy,
            ref nq,
            ref a_q12,
            ref a_hat,
            voiced,
            ltp_symbols,
            ltp_params,
            decoded_primary,
            synth_noise_gain,
            residual_rms,
            signal_rms,
        } = *front;
        let ltp_symbols = ltp_symbols.map(|mut sym| {
            // §4.2.7.6.3: the scaling field rides only the packet's
            // first frame; index 0 → the default 15565 (which is
            // also what an absent field reconstructs to).
            sym.ltp_scaling_index = first_in_packet.then_some(0);
            sym
        });
        // §4.2.7.6.1: only a VOICED frame arms relative lag coding for
        // the next frame in the same packet.
        self.prev_lag = decoded_primary;

        // Contiguous analysis buffer: [history | frame], f64.
        let mut buf = Vec::with_capacity(hist_len + frame_len);
        buf.extend_from_slice(&self.hist);
        buf.extend(pcm.iter().map(|&v| v as f64));

        // ---- 4. Gain selection (§4.2.7.4 quantize). ----
        // Per-subframe LTP-filtered residual energy → the log gain
        // whose dequantised value puts the pulses at TARGET_PULSE_RMS.
        let signal_type = if voiced {
            SignalType::Voiced
        } else if active {
            SignalType::Unvoiced
        } else {
            SignalType::Inactive
        };
        let mut desired = [0u8; LTP_MAX_SUBFRAMES];
        for s in 0..num_subframes {
            let mut rms = residual_rms[s];
            // Rate-controlled encodes floor the residual estimate at
            // a fraction of the subframe's SIGNAL level: on strongly
            // predictable content the open-loop residual can be
            // arbitrarily small, which would pin the gain at its
            // minimum and leave the whole (physically signal-scaled)
            // coding-noise floor to be coded in enormous pulse units.
            // Flooring keeps the quantization step proportional to
            // the signal, so the λ deadzone actually zeroes the
            // noise-level corrections.
            if self.rate_control {
                let sig_rms = signal_rms[s];
                rms = rms.max(sig_rms * RATE_RESIDUAL_FLOOR);
            } else {
                // The fixed-quality path has the same hazard at the
                // extreme: an exactly periodic input whose period
                // lands on a whole lag predicts open-loop to almost
                // nothing, while the closed loop still has to code
                // the previous frames' quantisation noise (a 220 Hz
                // tone set coded one frame in five at 1.6x the
                // size). A floor far below any ordinary residual.
                rms = rms.max(signal_rms[s] * QUALITY_RESIDUAL_FLOOR);
            }
            // e_raw ≈ res * 2^31 / gain_Q16 (see the module docs of
            // silk_excitation_quantize): gain that lands the pulses on
            // the target RMS.
            let mut want_gain = rms * (1u64 << 31) as f64 / self.pulse_rms;
            // A coarse gain cannot buy silence: a sample coded with no
            // pulse still decodes to the §4.2.7.8.6 offset (Table 53)
            // with a pseudorandom sign, i.e. to white noise of
            // `offset · gain`, which the synthesis filters then
            // amplify by their noise gain. On strongly predictable
            // input (a steady tone) that gain is tens of dB, and a
            // rate-starved gain choice turns the offset into a tone-
            // shaped roar many times louder than the signal. So the
            // gain is capped where that floor reaches a fixed fraction
            // of the subframe's signal level: a starved tonal frame
            // then decodes as tone-shaped noise at about the signal's
            // own level instead of many times above it.
            if self.rate_control {
                let sig_rms = signal_rms[s];
                let offset = f64::from(crate::silk_excitation::quantization_offset_q23(
                    signal_type,
                    QuantizationOffsetType::Low,
                )) / 256.0;
                let loop_gain = ltp_params.as_ref().map_or(0.0, |p| {
                    crate::silk_ltp_analysis::peak_loop_gain(&p.taps_q7[s])
                });
                let ltp_gain = 1.0 / (1.0 - loop_gain.min(0.97).powi(2)).sqrt();
                let noise_gain = synth_noise_gain * ltp_gain;
                let cap = (ZERO_PULSE_NOISE_MAX * sig_rms * (1u64 << 31) as f64
                    / (offset * noise_gain))
                    .max(1.0);
                want_gain = want_gain.min(cap);
            }
            desired[s] = quantize_log_gain(want_gain);
        }
        // ---- 5. Closed-loop excitation (§5.2.3.8 role). ----
        // Rate-control knobs (see [`PulseRateControl`]): a
        // rate-controlled encode runs the §5.2.3.8 noise shaping
        // quantizer at EVERY pulse target — the §5.2.3.7 Wana
        // prefilter on the target, the a_syn feedback in the pulse
        // decisions, and a linear λ penalty that grows as the target
        // shrinks below the default (zero at and above it, where only
        // the shaping remains). The knob's size response is thereby
        // one continuous curve: switching quantizers at the default
        // target used to open a ~4× size cliff there (the unshaped
        // tracker codes the noise floor at full precision), leaving
        // no operating point between ~10 and ~70 kb/s for the
        // election to land on. Encoders that never set the knob keep
        // the pure closed-loop tracker unchanged.
        let ratio = if self.rate_control {
            TARGET_PULSE_RMS / self.pulse_rms
        } else {
            1.0
        };
        let (mut rate, quant_target) = if !self.rate_control {
            (PulseRateControl::default(), pcm.to_vec())
        } else {
            // §5.2.3.3: coding quality C in [0, 1]; the chirps
            // g_ana = 0.95 − 0.01·C and g_syn = 0.95 + 0.01·C, their
            // spread narrowed toward g_ana = g_syn as the per-channel
            // SILK rate rises past SHAPING_SPREAD_FULL_BPS (see
            // `shaping_spread`; exactly the §5.2.3.3 pair below it).
            let c = (self.pulse_rms / TARGET_PULSE_RMS).clamp(0.0, 1.0);
            let spread = 0.01 * c * shaping_spread(self.shaping_rate_bps);
            let g_ana = 0.95 - spread;
            let g_syn = 0.95 + spread;
            let chirped = |g: f64| -> Vec<f32> {
                let mut f = g;
                a_hat
                    .iter()
                    .map(|&a| {
                        let v = (a * f) as f32;
                        f *= g;
                        v
                    })
                    .collect()
            };
            let a_ana = chirped(g_ana);
            let a_syn = chirped(g_syn);
            // §5.2.3.3 compensation gain G: "the ratio of the
            // prediction gain of the short-term analysis and synthesis
            // filter coefficients" — the signal path through the
            // analysis prefilter and the synthesis-shaping feedback is
            // Wana/Wsyn, whose level differs from unity by exactly
            // this ratio; without it the reconstruction carries a
            // level error that caps the SNR regardless of rate.
            let comp_gain = (prediction_gain(&a_ana) / prediction_gain(&a_syn)).clamp(0.25, 4.0);
            // §5.2.3.7 prefilter: Wana applied to the input (FIR over
            // the frame with the real input history in `buf`), then
            // the §5.2.3.8 compensation gain.
            // Four outputs per pass, each accumulated in tap order.
            const PRE_LANES: usize = 4;
            let a_ana64: Vec<f64> = a_ana.iter().map(|&af| af as f64).collect();
            let mut xpre = Vec::with_capacity(frame_len);
            let mut i = 0usize;
            while i + PRE_LANES <= frame_len {
                let mut v: [f64; PRE_LANES] = core::array::from_fn(|l| buf[hist_len + i + l]);
                for (k, &af) in a_ana64.iter().enumerate() {
                    let past = &buf[hist_len + i - k - 1..hist_len + i - k - 1 + PRE_LANES];
                    for (vl, &p) in v.iter_mut().zip(past) {
                        *vl -= af * p;
                    }
                }
                xpre.extend(v.iter().map(|&vl| (vl * comp_gain) as f32));
                i += PRE_LANES;
            }
            for i in i..frame_len {
                let mut v = buf[hist_len + i];
                for (k, &af) in a_ana64.iter().enumerate() {
                    v -= af * buf[hist_len + i - k - 1];
                }
                xpre.push((v * comp_gain) as f32);
            }
            (
                PulseRateControl {
                    lambda_pulses: (RATE_LAMBDA_SLOPE * (ratio - 1.0).max(0.0)) as f32,
                    a_syn: Some(a_syn),
                },
                xpre,
            )
        };
        // §4.2.7.4 threading. Packet-first frame: independent coding
        // with the cross-packet clamp kept inert by flooring the index
        // (the decoder computes log_gain = max(gain_index, prev - 16)
        // with prev carried ACROSS packets). Later frames in the same
        // packet: delta-coded against the previous frame's last
        // subframe gain, exactly as the decoder's regular walk does.
        // Level guard. The pulse decisions are greedy and per sample:
        // whatever falls inside the λ dead zone is left uncoded on
        // every sample, and on a steady tone those omissions are one
        // coherent sinusoid at the shaping filter's resonance, where
        // the quantiser does not see it grow. A rate-starved tonal
        // frame can therefore decode several times louder than its
        // input. The frame's reconstruction is checked against the
        // input level and, when it is off, requantised with a smaller
        // dead zone (λ quartered, then zero) and then with finer
        // gains, until the level holds.
        let input_rms = (input_energy / frame_len as f64).sqrt();
        let desired_first = desired;
        let mut attempt = 0usize;
        let (
            gain_symbols,
            gains,
            gains_q16_arr,
            quantized,
            lcg_seed,
            ltp_after,
            lpc_after,
            signal_type,
            qoff,
        ) = loop {
            let mut desired = desired_first;
            let mut frame_signal = signal_type;
            let mut qoff = QuantizationOffsetType::Low;
            if self.floor_encoding {
                // No pulses: the output is the decoder's own pulse-less
                // noise through the synthesis filters, and only the
                // gains set its level.
                rate.lambda_pulses = FLOOR_ENCODING_LAMBDA;
                let lower = 3 * attempt as u8;
                for d in desired.iter_mut().take(num_subframes) {
                    *d = d.saturating_sub(lower);
                }
            } else if attempt > 2 {
                let finer = 2 * (attempt as u8 - 2);
                for d in desired.iter_mut().take(num_subframes) {
                    *d = d.saturating_sub(finer);
                }
            }
            let first_subframe_is_independent = first_in_packet || self.prev_log_gain.is_none();
            if first_subframe_is_independent && let Some(prev) = self.prev_log_gain {
                desired[0] = desired[0].max(prev.saturating_sub(16));
            }
            if self.floor_nlsf_lambda > 0.0 {
                // Deeper floors code one gain for the whole frame: every
                // later subframe is then the cheapest §4.2.7.4 delta
                // symbol (no change, 1 bit) instead of a walk that can
                // cost 5–8 bits a step. The independent first gain
                // keeps its §4.2.7.4 clamp (`prev - 16`) honoured.
                let n = num_subframes as u32;
                let sum: u32 = desired[..num_subframes].iter().map(|&d| u32::from(d)).sum();
                let flat = ((sum + n / 2) / n) as u8;
                let flat = flat.max(desired[0].min(if first_subframe_is_independent {
                    self.prev_log_gain.map_or(0, |p| p.saturating_sub(16))
                } else {
                    0
                }));
                for d in desired.iter_mut().take(num_subframes) {
                    *d = flat;
                }
                // ... and codes the §4.2.7.3 frame type whose symbol
                // plus §4.2.7.4 gain MSB is cheapest. A pulse-less
                // unvoiced frame and an inactive one decode alike
                // (same Table 53 offsets, no LTP); the high offset
                // (2.4× the low one) moves the gain down to match.
                if !voiced {
                    let floor = if first_subframe_is_independent {
                        self.prev_log_gain.map_or(0, |p| p.saturating_sub(16))
                    } else {
                        0
                    };
                    let mut best = (f64::INFINITY, frame_signal, qoff, flat);
                    for &(sig, q, type_bits) in &FLOOR_FRAME_TYPES {
                        let g = match q {
                            QuantizationOffsetType::Low => flat,
                            QuantizationOffsetType::High => {
                                flat.saturating_sub(FLOOR_HIGH_OFFSET_STEPS)
                            }
                        }
                        .max(floor.min(flat));
                        let msb = usize::from(g >> 3).min(7);
                        let pdf = if sig == SignalType::Inactive {
                            &GAIN_MSB_PDF_INACTIVE
                        } else {
                            &GAIN_MSB_PDF_UNVOICED
                        };
                        let bits = type_bits
                            + if first_subframe_is_independent {
                                (256.0 / f64::from(pdf[msb])).log2()
                            } else {
                                0.0
                            };
                        if bits < best.0 {
                            best = (bits, sig, q, g);
                        }
                    }
                    (_, frame_signal, qoff, _) = best;
                    for d in desired.iter_mut().take(num_subframes) {
                        *d = best.3;
                    }
                }
            }
            let gains_cfg = SubframeGainsConfig {
                signal_type: frame_signal,
                num_subframes: num_subframes as u8,
                first_subframe_is_independent,
                previous_log_gain: if first_in_packet {
                    None
                } else {
                    self.prev_log_gain
                },
            };
            // LBRR re-encoders keep the exact per-subframe gain plan.
            let (gain_symbols, gains) = if self.force_unvoiced {
                SubframeGains::quantize(gains_cfg, &desired[..num_subframes])?
            } else {
                quantize_gains_rd(gains_cfg, &desired[..num_subframes])?
            };
            let gains_q16_arr = gains.dequant_q16();
            // The fresh-decoder packet writer will reproduce these exact
            // gains; carry the last for the next packet's floor.

            // §5.2.3.8 delayed decision (complexity ladder): the
            // multi-state trellis on cloned §4.2.7.9 mirrors, on the
            // same `(recon − want)² + λ·|q|` measure as the single-state
            // quantiser. Its seed-0 state follows the single-state
            // quantiser's decisions until a better fork displaces it,
            // so the greedy walk is not run beside it. The trellis
            // elects the §4.2.7.7 seed (two uniform bits either way, so
            // the election is rate-free).
            let (quantized, seed, ltp_after, lpc_after) = if self.nsq_states > 1 {
                let mut ltp_dd = self.ltp_state.clone();
                let mut lpc_dd = self.lpc_state.clone();
                let dd = quantize_excitation_frame_del_dec(
                    self.bandwidth,
                    frame_size,
                    frame_signal,
                    qoff,
                    0,
                    self.nsq_states,
                    &gains_q16_arr[..num_subframes],
                    a_q12,
                    ltp_params.as_ref(),
                    &quant_target,
                    &rate,
                    &mut ltp_dd,
                    &mut lpc_dd,
                )?;
                (dd.quantized, dd.lcg_seed, ltp_dd, lpc_dd)
            } else {
                let mut ltp_single = self.ltp_state.clone();
                let mut lpc_single = self.lpc_state.clone();
                let single = quantize_excitation_frame(
                    self.bandwidth,
                    frame_size,
                    frame_signal,
                    qoff,
                    0,
                    &gains_q16_arr[..num_subframes],
                    a_q12,
                    ltp_params.as_ref(),
                    &quant_target,
                    &rate,
                    &mut ltp_single,
                    &mut lpc_single,
                )?;
                (single, 0, ltp_single, lpc_single)
            };

            let recon_rms = interval_rms(&quantized.reconstructed);
            let level_holds = !self.rate_control
                || !active
                || attempt >= LEVEL_GUARD_ATTEMPTS
                || (recon_rms <= LEVEL_GUARD_HIGH * input_rms
                    && (self.floor_encoding || recon_rms >= LEVEL_GUARD_LOW * input_rms));
            if level_holds {
                break (
                    gain_symbols,
                    gains,
                    gains_q16_arr,
                    quantized,
                    seed,
                    ltp_after,
                    lpc_after,
                    frame_signal,
                    qoff,
                );
            }
            attempt += 1;
            match attempt {
                1 => rate.lambda_pulses *= 0.25,
                2 => rate.lambda_pulses = 0.0,
                _ => {}
            }
        };
        self.ltp_state = ltp_after;
        self.lpc_state = lpc_after;
        // The fresh-decoder packet writer will reproduce these exact
        // gains; carry the last for the next packet's floor.
        self.prev_log_gain = Some(gains.last_log_gain());
        let ExcitationQuantized {
            e_raw,
            lsb_counts,
            rate_level,
            reconstructed: _,
            e_q23,
            rd_q23: _,
        } = quantized;

        // The decoder's own synthesis of what was just quantised: its
        // output is the frame's reconstruction, and the quantiser's
        // float histories are re-read from its state so that the next
        // frame's closed loop starts from exactly what a decoder
        // holds.
        let gains_u32: Vec<u32> = gains_q16_arr[..num_subframes].to_vec();
        let (lags_ref, taps_ref): (&[i32], &[[i8; crate::LTP_FILTER_TAPS]]) = match &ltp_params {
            Some(p) => (&p.pitch_lags[..num_subframes], &p.taps_q7[..num_subframes]),
            None => (&[], &[]),
        };
        let xq = crate::silk_decode_core::decode_core_params(
            &mut self.core,
            &crate::silk_decode_core::CoreFrameParams {
                signal_type,
                gains_q16: &gains_u32,
                pitch_lags: lags_ref,
                taps_q7: taps_ref,
                ltp_scaling_q14: ltp_params
                    .as_ref()
                    .map_or(0, |p| i32::from(p.ltp_scaling_q14)),
                a_q12_second: a_q12,
                a_q12_first: None,
                nlsf_interp_flag: false,
                e_q23: &e_q23,
                nlsf_q15: nq.nlsf_q15(),
            },
        )?;
        let reconstructed: Vec<f32> = xq.iter().map(|&v| f32::from(v) / 32768.0).collect();
        self.resync_from_core();

        // Roll the input history.
        self.hist.extend(pcm.iter().map(|&v| v as f64));
        let cut = self.hist.len() - hist_len;
        self.hist.drain(..cut);
        self.hist_chain = chain_hash(self.hist_chain, hash_samples(pcm));

        Ok(AnalyzedFrame {
            header: SilkHeaderSymbols {
                stereo: None,
                mid_only_flag: None,
                // Table 10 (Low offset column): Inactive = 0,
                // Unvoiced = 2, Voiced = 4. Types >= 2 set the §4.2.3
                // VAD flag; the signal-derived activity decision above
                // selects Inactive for silent frames.
                frame_type: match signal_type {
                    SignalType::Voiced => 4,
                    SignalType::Unvoiced => 2,
                    SignalType::Inactive => 0,
                } + u8::from(qoff == QuantizationOffsetType::High),
            },
            gains: gain_symbols,
            lsf_stage1: nq.lsf_stage1,
            i2: nq.i2().to_vec(),
            ltp: ltp_symbols,
            lcg_seed,
            rate_level,
            lsb_counts,
            e_raw,
            reconstructed,
            voiced,
            // §4.2.7.5.5: stored (as the no-split value 4) only on
            // 20 ms frames.
            lsf_interp_w_q2: (frame_size == SilkFrameSize::TwentyMs).then_some(4),
        })
    }
}

/// One encoded packet plus the encoder's decode-mirror monitoring.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodedSilkPacket {
    /// The complete code-0 SILK-only Opus packet (TOC + payload). A
    /// §2.1.9 DTX-suppressed packet is the 1-byte TOC-only marker
    /// (one §3.2.1 zero-length frame) — see [`Self::is_dtx`].
    pub packet: Vec<u8>,
    /// The internal-rate signal the decoder will reconstruct for this
    /// packet (mono: the channel; stereo: the MID channel). All-zero
    /// for a DTX marker (the decoder holds its §4.4 concealment).
    pub reconstructed: Vec<f32>,
    /// Whether the (mid) frame was coded voiced.
    pub voiced: bool,
}

impl EncodedSilkPacket {
    /// Whether this packet is a §2.1.9 DTX marker (a 1-byte TOC-only
    /// packet whose single §3.2.1 frame has length zero). A transport
    /// implementing true discontinuous transmission MAY drop it
    /// entirely; packet-preserving transports forward it as-is.
    #[must_use]
    pub fn is_dtx(&self) -> bool {
        self.packet.len() == 1
    }
}

/// Map an analysed-encoder packet duration to its §4.2.2 layout: a
/// 10 ms packet carries one 10 ms (2-subframe) SILK frame; 20 / 40 /
/// 60 ms packets carry one to three 20 ms SILK frames.
fn packet_layout(packet_tenths_ms: u16) -> Result<(usize, SilkFrameSize), Error> {
    match packet_tenths_ms {
        100 => Ok((1, SilkFrameSize::TenMs)),
        200 => Ok((1, SilkFrameSize::TwentyMs)),
        400 => Ok((2, SilkFrameSize::TwentyMs)),
        600 => Ok((3, SilkFrameSize::TwentyMs)),
        _ => Err(Error::MalformedPacket),
    }
}

/// Samples in one SILK frame of `frame_size` at `bandwidth`'s
/// internal rate.
fn frame_size_samples(bandwidth: Bandwidth, frame_size: SilkFrameSize) -> Result<usize, Error> {
    let n = subframe_samples(bandwidth)?;
    Ok(match frame_size {
        SilkFrameSize::TenMs => n * 2,
        SilkFrameSize::TwentyMs => n * 4,
    })
}

/// The previous packet's material a FEC-enabled encoder keeps so the
/// NEXT packet can carry its §4.2.5 LBRR re-encode: the input PCM and
/// a clone of the channel analyzer as it stood BEFORE that packet was
/// analysed (its history conditions the re-analysis).
#[derive(Debug, Clone)]
struct PendingFecMono {
    pcm: Vec<f32>,
    analyzer: ChannelAnalyzer,
}

/// Streaming mono SILK encoder: 20 / 40 / 60 ms of internal-rate PCM
/// in, one SILK-only Opus packet out (one §4.2.2 SILK frame per 20 ms
/// interval, with the intra-packet §4.2.7.4 / §4.2.7.6.1 carried state
/// threaded across them and per-frame §4.2.3 VAD flags derived from
/// the signal). With [`Self::set_fec`] enabled, each packet also
/// carries the §4.2.5 LBRR (in-band FEC) re-encode of the previous
/// packet's active intervals at the reduced LBRR rate.
#[derive(Debug, Clone)]
pub struct SilkEncoderMono {
    channel: ChannelAnalyzer,
    packet_tenths_ms: u16,
    frames_per_packet: usize,
    silk_frame_size: SilkFrameSize,
    fec: bool,
    pending_fec: Option<PendingFecMono>,
    /// §2.1.7 expected packet-loss percentage (0 = the loss knob is
    /// unset: legacy LBRR behaviour, every active interval at the
    /// default rate ratio).
    loss_perc: u8,
    /// Previous LBRR-processed interval's RMS (the §2.1.7 onset
    /// baseline), carried across packets in pending order.
    lbrr_prev_rms: f64,
    /// §2.1.9 DTX driver.
    dtx: DtxState,
    /// §4.5.1.2 transition side-information arming for the NEXT
    /// packet (see [`Self::set_redundancy_position`]).
    pending_red_pos: Option<RedundancyPosition>,
    /// Range-coder `rng` at the end of the most recent packet (zero
    /// for a DTX marker) — the encoder half of the §6 final-range
    /// check.
    last_final_rng: u32,
}

impl SilkEncoderMono {
    /// Create a 20 ms-packet encoder for one SILK internal bandwidth
    /// (NB / MB / WB; SWB / FB are rejected — SILK never codes them).
    pub fn new(bandwidth: Bandwidth) -> Result<Self, Error> {
        Self::with_packet_duration(bandwidth, 200)
    }

    /// Create an encoder emitting `packet_tenths_ms` (100 / 200 / 400 /
    /// 600 — i.e. 10 / 20 / 40 / 60 ms) SILK-only packets: one analysed
    /// SILK frame per §4.2.2 time interval (a single 2-subframe frame
    /// for a 10 ms packet), packed into a single code-0 Opus packet.
    pub fn with_packet_duration(
        bandwidth: Bandwidth,
        packet_tenths_ms: u16,
    ) -> Result<Self, Error> {
        let (frames_per_packet, silk_frame_size) = packet_layout(packet_tenths_ms)?;
        Ok(Self {
            channel: ChannelAnalyzer::new(bandwidth)?,
            packet_tenths_ms,
            frames_per_packet,
            silk_frame_size,
            fec: false,
            pending_fec: None,
            loss_perc: 0,
            lbrr_prev_rms: 0.0,
            dtx: DtxState::default(),
            pending_red_pos: None,
            last_final_rng: 0,
        })
    }

    /// Arm the §4.5.1 transition side information for the next coded
    /// packet: the §4.5.1.2 Table 65 position symbol is coded after
    /// the SILK frames, and the caller appends the redundant CELT
    /// frame's whole bytes to the returned packet (the §4.5.1.1
    /// SILK-only signal is implicit in those trailing bytes).
    /// Consumed by the next [`Self::encode_packet`]; a §2.1.9
    /// DTX-suppressed packet drops it (a zero-length frame carries
    /// nothing).
    pub(crate) fn set_redundancy_position(&mut self, pos: Option<RedundancyPosition>) {
        self.pending_red_pos = pos;
    }

    /// The carried channel analyzer (the SILK "decoder state" mirror
    /// the §4.5 unified encoder moves across WB SILK ↔ Hybrid
    /// transitions, which reset neither side's SILK state).
    pub(crate) fn analyzer_mut(&mut self) -> &mut ChannelAnalyzer {
        &mut self.channel
    }

    /// Drop any pending §4.2.5 LBRR material (configuration switch).
    /// Range-coder `rng` at the end of the most recent packet
    /// (RFC 6716 §6 "final range"; zero before any packet).
    pub(crate) fn last_final_rng(&self) -> u32 {
        self.last_final_rng
    }

    pub(crate) fn drop_pending_fec(&mut self) {
        self.pending_fec = None;
    }

    /// Enable / disable §2.1.9 discontinuous transmission: when on,
    /// a packet whose every §4.2.2 interval sits below the §4.2.3
    /// activity floor is (after a short transmitted hangover)
    /// replaced by the 1-byte TOC-only DTX marker — one §3.2.1
    /// zero-length frame — with one real packet still coded every
    /// 400 ms ("only one frame is encoded every 400 milliseconds")
    /// as the comfort-noise refresh. While packets are suppressed
    /// the decoder-authoritative mirrors are frozen (the decoder
    /// decodes nothing for a zero-length frame), so the first coded
    /// packet after a DTX run re-converges bit-exactly. Off (the
    /// default) is bit-identical to the pre-DTX encoder.
    /// See [`ChannelAnalyzer::set_hard_ceiling`].
    pub fn set_hard_ceiling(&mut self, hard: bool) {
        self.channel.set_hard_ceiling(hard);
    }

    pub fn set_dtx(&mut self, enabled: bool) {
        self.dtx.enabled = enabled;
        self.dtx.reset();
    }

    /// Enable / disable §4.2.5 LBRR (in-band FEC) emission: when on,
    /// every packet after the first carries a reduced-rate re-encode of
    /// the previous packet's ACTIVE intervals, which a receiver can
    /// recover with [`crate::decoder::OpusDecoder::decode_packet_fec`]
    /// when the previous packet is lost. Disabling also drops any
    /// pending redundancy.
    pub fn set_fec(&mut self, enabled: bool) {
        self.fec = enabled;
        self.channel.set_envelope_rd(!enabled);
        if !enabled {
            self.pending_fec = None;
        }
    }

    /// Arm the §5.2.3.8 delayed-decision noise shaping quantiser (see
    /// [`ChannelAnalyzer::set_nsq_delayed_decision`]): an `n_states`
    /// trellis (2 by default), or the single-state quantiser for
    /// `1`.
    pub fn set_nsq_delayed_decision(&mut self, n_states: usize) {
        self.channel.set_nsq_delayed_decision(n_states);
    }

    /// §2.1.7 loss-optimised LBRR: declare the expected packet-loss
    /// percentage (clamped to `0..=100`). With FEC enabled
    /// ([`Self::set_fec`]) the knob shapes the redundancy:
    ///
    /// * `1..=10` — LBRR rides only on "perceptually important"
    ///   intervals (§2.1.7: onsets — an interval whose RMS at least
    ///   doubles its predecessor's, or that follows an inactive one),
    ///   freeing elected budget for the primary encoding when losses
    ///   are rare;
    /// * `11..=100` — every active interval carries LBRR and the
    ///   redundancy rate ratio ramps linearly from the default
    ///   [`LBRR_RATE_RATIO`] toward [`LBRR_MAX_RATE_RATIO`] at 50%+
    ///   (heavier loss shifts bits toward the copy that will actually
    ///   be heard);
    /// * `0` (default) — the knob is unset: legacy behaviour, bit
    ///   identical to before.
    pub fn set_packet_loss_perc(&mut self, loss_perc: u8) {
        self.loss_perc = loss_perc.min(100);
        self.channel
            .set_lbrr_rate_ratio(lbrr_ratio_for_loss(self.loss_perc));
    }

    /// Complexity ladder (0..=10): maps to the §5.2.3.8
    /// delayed-decision state count — `0..=3` the single-state
    /// quantiser, `4..=7` a 2-state trellis (the untouched default,
    /// complexity 4), `8..=10` the full 4-state trellis. Overrides
    /// an earlier [`Self::set_nsq_delayed_decision`] call.
    pub fn set_complexity(&mut self, complexity: u8) {
        self.set_nsq_delayed_decision(silk_states_for_complexity(complexity));
    }

    /// Per-packet input length: the packet duration at the internal
    /// rate (20 ms = 160 NB / 240 MB / 320 WB samples, times the 1-3
    /// SILK frames per packet; half that for a 10 ms packet).
    pub fn frame_samples(&self) -> usize {
        frame_size_samples(self.channel.bandwidth, self.silk_frame_size).unwrap_or(0)
            * self.frames_per_packet
    }

    /// Reset all carried state (matches a §4.5.2 decoder reset).
    pub fn reset(&mut self) {
        self.channel.reset();
        self.pending_fec = None;
        self.lbrr_prev_rms = 0.0;
        self.dtx.reset();
    }

    /// Encode one packet's worth (20 / 40 / 60 ms) of mono
    /// internal-rate PCM into a SILK-only Opus packet.
    ///
    /// `pcm.len()` must equal [`Self::frame_samples`]; samples are
    /// nominally in `[-1.0, 1.0]`.
    pub fn encode_packet(&mut self, pcm: &[f32]) -> Result<EncodedSilkPacket, Error> {
        let bandwidth = self.channel.bandwidth;
        let red_pos = self.pending_red_pos.take();
        if pcm.len() != self.frame_samples() {
            return Err(Error::MalformedPacket);
        }
        let flen = frame_size_samples(bandwidth, self.silk_frame_size)?;

        // §2.1.9 DTX: decide BEFORE any state-carrying analysis. The
        // activity gate is the same signal-derived §4.2.3 floor the
        // analysis codes as frame type 0; a pending §4.2.5 redundancy
        // of an ACTIVE packet always forces transmission.
        let all_inactive = pcm
            .chunks_exact(flen)
            .all(|c| interval_rms(c) < ACTIVITY_RMS);
        let lbrr_pending_active = self.pending_fec.as_ref().is_some_and(|p| {
            p.pcm
                .chunks_exact(flen)
                .any(|c| interval_rms(c) >= ACTIVITY_RMS)
        });
        if self.dtx.step(
            all_inactive,
            lbrr_pending_active,
            u32::from(self.packet_tenths_ms),
        ) {
            // Suppressed: roll the analysis lookback past the silent
            // input, freeze every decoder-authoritative mirror, drop
            // the (inactive) pending redundancy, and emit the 1-byte
            // TOC-only marker (one §3.2.1 zero-length frame).
            for chunk in pcm.chunks_exact(flen) {
                self.channel.skip_frame_untransmitted(chunk);
                self.lbrr_prev_rms = interval_rms(chunk);
            }
            self.pending_fec = None;
            let toc = OpusTocByte::compose_byte(
                Mode::SilkOnly,
                bandwidth,
                self.packet_tenths_ms,
                false,
                FrameCountCode::One,
            )?;
            return Ok(EncodedSilkPacket {
                packet: vec![toc],
                reconstructed: vec![0.0; pcm.len()],
                voiced: false,
            });
        }

        // §4.2.5 / §2.1.7: the LBRR frames riding in THIS packet are a
        // reduced-rate re-encode of the PREVIOUS packet's intervals,
        // analysed from the pre-packet analyzer snapshot with a fresh
        // closed-loop state (mirroring the FEC decoder's fresh
        // synthesis). Inactive intervals carry no LBRR (§4.2.7.3 codes
        // every LBRR frame with the active PDFs) and re-arm the gap
        // rules.
        let lbrr_frames: Vec<Option<AnalyzedFrame>> = match self.pending_fec.take() {
            Some(pending) => {
                let mut la = pending.analyzer;
                la.rearm_for_lbrr();
                let mut lbrr_first = true;
                let mut out = Vec::with_capacity(self.frames_per_packet);
                for chunk in pending.pcm.chunks_exact(flen) {
                    // §2.1.7 loss-optimised importance gate: at low
                    // expected loss only onset intervals carry LBRR
                    // (the analysis still runs so the re-encoder's
                    // carried history matches the ungated walk).
                    let rms = interval_rms(chunk);
                    let important = !(1..=LBRR_ONSET_ONLY_MAX_LOSS_PERC).contains(&self.loss_perc)
                        || lbrr_interval_is_onset(rms, self.lbrr_prev_rms);
                    self.lbrr_prev_rms = rms;
                    let f = la.analyze_frame_sized(chunk, lbrr_first, self.silk_frame_size)?;
                    if f.header.frame_type >= 2 && important {
                        lbrr_first = false;
                        out.push(Some(f));
                    } else {
                        la.mark_lbrr_gap();
                        lbrr_first = true;
                        out.push(None);
                    }
                }
                out
            }
            None => vec![None; self.frames_per_packet],
        };
        if self.fec {
            self.pending_fec = Some(PendingFecMono {
                pcm: pcm.to_vec(),
                analyzer: self.channel.clone(),
            });
        }

        // First coded packet after a DTX run: its first frame carries
        // no LTP (see [`DtxState::take_resume`]) so both sides
        // re-converge regardless of what the decoder's §4.4 hold put
        // in its output history.
        let dtx_resume = self.dtx.take_resume();
        let mut frames = Vec::with_capacity(self.frames_per_packet);
        for (k, chunk) in pcm.chunks_exact(flen).enumerate() {
            self.channel.force_unvoiced = dtx_resume && k == 0;
            frames.push(
                self.channel
                    .analyze_frame_sized(chunk, k == 0, self.silk_frame_size)?,
            );
        }
        self.channel.force_unvoiced = false;
        let symbols: Vec<_> = frames.iter().map(AnalyzedFrame::symbols).collect();
        let lbrr_symbols: Vec<Option<SilkFrameSymbols<'_>>> = lbrr_frames
            .iter()
            .map(|o| o.as_ref().map(AnalyzedFrame::symbols))
            .collect();
        let (packet, _, _, final_rng) =
            crate::silk_packet_encode::encode_silk_only_packet_mono_red_rng(
                bandwidth,
                self.packet_tenths_ms,
                &symbols,
                &lbrr_symbols,
                red_pos,
            )?;
        self.last_final_rng = final_rng;
        let mut reconstructed = Vec::with_capacity(pcm.len());
        let mut voiced = false;
        for f in &frames {
            reconstructed.extend_from_slice(&f.reconstructed);
            voiced |= f.voiced;
        }
        Ok(EncodedSilkPacket {
            packet,
            reconstructed,
            voiced,
        })
    }

    /// [`Self::encode_packet`] with §3.2.5 CBR transport shaping: the
    /// packet is re-framed as a code-3 packet padded to **exactly**
    /// `target_bytes` (constant packet size on the wire; the decode is
    /// identical). Errors when the compressed packet exceeds the
    /// target — the analysis state has then already advanced, so pick
    /// a target with headroom for the configured rate.
    pub fn encode_packet_cbr(
        &mut self,
        pcm: &[f32],
        target_bytes: usize,
    ) -> Result<EncodedSilkPacket, Error> {
        let mut out = self.encode_packet(pcm)?;
        // A §2.1.9 DTX marker is never padded to the CBR size — the
        // point of the marker is that (almost) nothing is sent; a
        // transport doing true DTX drops it entirely.
        if !out.is_dtx() {
            out.packet = crate::packet_compose::pad_packet_to(&out.packet, target_bytes)?;
        }
        Ok(out)
    }

    /// [`Self::encode_packet`] under SILK-layer rate control: the
    /// excitation-pulse-RMS knob is searched (full-packet trial
    /// encodes on cloned state) so the emitted packet's TOTAL size
    /// (TOC included) is the largest achievable not exceeding
    /// `elected_bytes`; when even the coarsest quantization exceeds
    /// the election (the coded frames' header-bits floor), the
    /// smallest achievable packet is returned instead and the caller's
    /// drift accounting repays the excess. The adopted knob is carried
    /// as the next election's warm start.
    pub fn encode_packet_elected(
        &mut self,
        pcm: &[f32],
        elected_bytes: usize,
    ) -> Result<EncodedSilkPacket, Error> {
        // The rate the noise-shaping chirps follow: the whole elected
        // packet is SILK here.
        let seconds = f64::from(self.packet_tenths_ms) / 10_000.0;
        self.channel
            .note_shaping_rate(elected_bytes as f64 * 8.0 / seconds, seconds);
        let start = self.channel.pulse_target();
        let hard = self.channel.hard_ceiling;
        // Hard ceiling with §4.2.5 LBRR pending: keep the pre-packet
        // state for the LBRR-less retry below.
        let retry = (hard && self.pending_fec.is_some()).then(|| self.clone());
        let encode = |enc: &mut Self, q: f64| {
            enc.channel.set_pulse_target(q);
            enc.encode_packet(pcm)
        };
        let (mut adopted, mut pkt) = elect_packet_encode(self, start, elected_bytes, hard, encode)?;
        if let Some(mut base) = retry
            && pkt.packet.len() > elected_bytes
        {
            // §2.1.7 FEC is best effort: when the packet cannot hold
            // the redundancy under a hard ceiling (§2.1.8 CBR), this
            // packet goes without it (LBRR flag 0) rather than bust.
            base.pending_fec = None;
            let (a2, p2) = elect_packet_encode(&base, start, elected_bytes, hard, encode)?;
            if p2.packet.len() < pkt.packet.len() {
                (adopted, pkt) = (a2, p2);
            }
        }
        *self = adopted;
        Ok(pkt)
    }
}

/// One interval of the previous stereo packet kept for the next
/// packet's §4.2.5 LBRR re-encode: the DOWNMIXED mid/side signals and
/// coded weight quintuple from the regular pass (so the redundant copy
/// codes the identical §4.2.8 mix), plus whether the regular pass
/// coded an ACTIVE side frame (only then does the interval carry a
/// side LBRR frame).
#[derive(Debug, Clone)]
struct PendingFecStereoInterval {
    mid_pcm: Vec<f32>,
    side_pcm: Vec<f32>,
    side_active: bool,
    weights: StereoWeightSymbols,
}

/// The previous stereo packet's material a FEC-enabled encoder keeps
/// (see [`PendingFecMono`]): per-interval mix products plus clones of
/// both channel analyzers as they stood BEFORE that packet.
#[derive(Debug, Clone)]
struct PendingFecStereo {
    intervals: Vec<PendingFecStereoInterval>,
    mid_analyzer: ChannelAnalyzer,
    side_analyzer: ChannelAnalyzer,
}

/// Streaming stereo SILK encoder: 20 / 40 / 60 ms of L/R internal-rate
/// PCM in, one stereo SILK-only Opus packet out (§5.2.2 stereo mixing +
/// §4.2.7.1 weight coding + §4.2.7.2 mid-only escape, run **per 20 ms
/// interval** exactly like the decoder's §4.2.2 interleaved walk). With
/// [`Self::set_fec`] enabled, each packet also carries the §4.2.5 LBRR
/// re-encode of the previous packet's active intervals.
#[derive(Debug, Clone)]
pub struct SilkEncoderStereo {
    bandwidth: Bandwidth,
    mid: ChannelAnalyzer,
    side: ChannelAnalyzer,
    downmix: StereoDownmixState,
    /// Previous interval's trailing raw-mid sample (the §4.2.8 `p0`
    /// boundary term for the weight estimate).
    prev_mid: f32,
    packet_tenths_ms: u16,
    frames_per_packet: usize,
    silk_frame_size: SilkFrameSize,
    fec: bool,
    pending_fec: Option<PendingFecStereo>,
    /// §2.1.7 expected packet-loss percentage (0 = knob unset).
    loss_perc: u8,
    /// Previous LBRR-processed interval's MID RMS (the §2.1.7 onset
    /// baseline; the mid channel carries the onset decision for the
    /// whole interval).
    lbrr_prev_rms: f64,
    /// §2.1.9 DTX driver.
    dtx: DtxState,
    /// §4.5.1.2 transition side-information arming (see
    /// [`SilkEncoderMono::set_redundancy_position`]).
    pending_red_pos: Option<RedundancyPosition>,
    /// Range-coder `rng` at the end of the most recent packet (zero
    /// for a DTX marker).
    last_final_rng: u32,
    /// Running side-channel share of the coded bits (see
    /// [`note_stereo_shaping_rates`]).
    side_share: Option<f64>,
}

impl SilkEncoderStereo {
    /// Create a 20 ms-packet stereo encoder for one SILK internal
    /// bandwidth.
    pub fn new(bandwidth: Bandwidth) -> Result<Self, Error> {
        Self::with_packet_duration(bandwidth, 200)
    }

    /// Create a stereo encoder emitting `packet_tenths_ms` (100 / 200 /
    /// 400 / 600 — i.e. 10 / 20 / 40 / 60 ms) SILK-only packets: per
    /// §4.2.2 interval, the §4.2.7.1 weights are re-estimated, the
    /// §4.2.8 downmix re-run, and the §4.2.7.2 mid-only decision
    /// re-taken, exactly matching the decoder's per-interval unmix.
    pub fn with_packet_duration(
        bandwidth: Bandwidth,
        packet_tenths_ms: u16,
    ) -> Result<Self, Error> {
        let (frames_per_packet, silk_frame_size) = packet_layout(packet_tenths_ms)?;
        Ok(Self {
            bandwidth,
            mid: ChannelAnalyzer::new(bandwidth)?,
            side: ChannelAnalyzer::new(bandwidth)?,
            downmix: StereoDownmixState::new(),
            prev_mid: 0.0,
            packet_tenths_ms,
            frames_per_packet,
            silk_frame_size,
            fec: false,
            pending_fec: None,
            loss_perc: 0,
            lbrr_prev_rms: 0.0,
            dtx: DtxState::default(),
            pending_red_pos: None,
            last_final_rng: 0,
            side_share: None,
        })
    }

    /// Arm the §4.5.1 transition side information for the next coded
    /// packet (see [`SilkEncoderMono::set_redundancy_position`]).
    pub(crate) fn set_redundancy_position(&mut self, pos: Option<RedundancyPosition>) {
        self.pending_red_pos = pos;
    }

    /// The carried stereo SILK front end: mid / side analyzers, the
    /// §4.2.8 downmix state and the boundary mid sample.
    pub(crate) fn stereo_parts_mut(
        &mut self,
    ) -> (
        &mut ChannelAnalyzer,
        &mut ChannelAnalyzer,
        &mut StereoDownmixState,
        &mut f32,
    ) {
        (
            &mut self.mid,
            &mut self.side,
            &mut self.downmix,
            &mut self.prev_mid,
        )
    }

    /// Drop any pending §4.2.5 LBRR material (configuration switch).
    /// Range-coder `rng` at the end of the most recent packet
    /// (RFC 6716 §6 "final range"; zero before any packet).
    pub(crate) fn last_final_rng(&self) -> u32 {
        self.last_final_rng
    }

    pub(crate) fn drop_pending_fec(&mut self) {
        self.pending_fec = None;
    }

    /// See [`ChannelAnalyzer::set_hard_ceiling`].
    pub fn set_hard_ceiling(&mut self, hard: bool) {
        self.mid.set_hard_ceiling(hard);
        self.side.set_hard_ceiling(hard);
    }

    /// Enable / disable §2.1.9 discontinuous transmission (see
    /// [`SilkEncoderMono::set_dtx`]): the activity gate runs on both
    /// the mid and side downmix per §4.2.2 interval, and the marker
    /// carries the stereo TOC flag.
    pub fn set_dtx(&mut self, enabled: bool) {
        self.dtx.enabled = enabled;
        self.dtx.reset();
    }

    /// Enable / disable §4.2.5 LBRR (in-band FEC) emission (see
    /// [`SilkEncoderMono::set_fec`]).
    pub fn set_fec(&mut self, enabled: bool) {
        self.fec = enabled;
        self.mid.set_envelope_rd(!enabled);
        self.side.set_envelope_rd(!enabled);
        if !enabled {
            self.pending_fec = None;
        }
    }

    /// Arm the §5.2.3.8 delayed-decision noise shaping quantiser on
    /// both coded channels (see
    /// [`ChannelAnalyzer::set_nsq_delayed_decision`]).
    pub fn set_nsq_delayed_decision(&mut self, n_states: usize) {
        self.mid.set_nsq_delayed_decision(n_states);
        self.side.set_nsq_delayed_decision(n_states);
    }

    /// §2.1.7 loss-optimised LBRR (see
    /// [`SilkEncoderMono::set_packet_loss_perc`]): the onset gate is
    /// decided on the mid channel per §4.2.2 interval, and the rate
    /// ratio applies to both channels' re-encoders.
    pub fn set_packet_loss_perc(&mut self, loss_perc: u8) {
        self.loss_perc = loss_perc.min(100);
        let ratio = lbrr_ratio_for_loss(self.loss_perc);
        self.mid.set_lbrr_rate_ratio(ratio);
        self.side.set_lbrr_rate_ratio(ratio);
    }

    /// Complexity ladder (0..=10; see
    /// [`SilkEncoderMono::set_complexity`]) on both coded channels.
    pub fn set_complexity(&mut self, complexity: u8) {
        self.set_nsq_delayed_decision(silk_states_for_complexity(complexity));
    }

    /// Per-packet input length per channel (the packet duration at the
    /// internal rate).
    pub fn frame_samples(&self) -> usize {
        frame_size_samples(self.bandwidth, self.silk_frame_size).unwrap_or(0)
            * self.frames_per_packet
    }

    /// Reset all carried state.
    pub fn reset(&mut self) {
        self.mid.reset();
        self.side.reset();
        self.downmix.reset();
        self.prev_mid = 0.0;
        self.pending_fec = None;
        self.lbrr_prev_rms = 0.0;
        self.dtx.reset();
        self.side_share = None;
    }

    /// Encode one packet's worth (20 / 40 / 60 ms) of stereo
    /// internal-rate PCM.
    ///
    /// `left.len()` and `right.len()` must equal
    /// [`Self::frame_samples`]. `next_lr` is the first left/right
    /// sample pair AFTER this packet when known (the §4.2.8 one-sample
    /// lookahead of the exact downmix); pass `None` at stream end.
    pub fn encode_packet(
        &mut self,
        left: &[f32],
        right: &[f32],
        next_lr: Option<(f32, f32)>,
    ) -> Result<EncodedSilkPacket, Error> {
        let red_pos = self.pending_red_pos.take();
        let total_len = self.frame_samples();
        if left.len() != total_len || right.len() != total_len {
            return Err(Error::MalformedPacket);
        }
        let flen = frame_size_samples(self.bandwidth, self.silk_frame_size)?;

        // §2.1.9 DTX: decide BEFORE any state-carrying analysis. The
        // activity gate runs on the raw mid/side downmix per §4.2.2
        // interval — a packet is a suppression candidate only when
        // both sit below the §4.2.3 activity floor everywhere.
        let all_inactive = (0..self.frames_per_packet).all(|k| {
            let l = &left[k * flen..(k + 1) * flen];
            let r = &right[k * flen..(k + 1) * flen];
            let (mut me, mut se) = (0.0f64, 0.0f64);
            for (&a, &b) in l.iter().zip(r) {
                let m = (f64::from(a) + f64::from(b)) / 2.0;
                let s = (f64::from(a) - f64::from(b)) / 2.0;
                me += m * m;
                se += s * s;
            }
            (me / flen as f64).sqrt() < ACTIVITY_RMS && (se / flen as f64).sqrt() < ACTIVITY_RMS
        });
        let lbrr_pending_active = self.pending_fec.as_ref().is_some_and(|p| {
            p.intervals
                .iter()
                .any(|iv| iv.side_active || interval_rms(&iv.mid_pcm) >= ACTIVITY_RMS)
        });
        if self.dtx.step(
            all_inactive,
            lbrr_pending_active,
            u32::from(self.packet_tenths_ms),
        ) {
            // Suppressed: roll both analysis lookbacks past the
            // silent mid/side signals, freeze the decoder-visible
            // mirrors (both channels' §4.2.7.9 state, the §4.2.7.4
            // clamp bases, and the §4.2.7.1 unmix-interp history),
            // and emit the stereo 1-byte TOC-only marker.
            for k in 0..self.frames_per_packet {
                let l = &left[k * flen..(k + 1) * flen];
                let r = &right[k * flen..(k + 1) * flen];
                let mid: Vec<f32> = l.iter().zip(r).map(|(&a, &b)| (a + b) / 2.0).collect();
                let side: Vec<f32> = l.iter().zip(r).map(|(&a, &b)| (a - b) / 2.0).collect();
                self.mid.skip_frame_untransmitted(&mid);
                self.side.skip_frame_untransmitted(&side);
                self.lbrr_prev_rms = interval_rms(&mid);
                self.prev_mid = mid[flen - 1];
            }
            self.pending_fec = None;
            let toc = OpusTocByte::compose_byte(
                Mode::SilkOnly,
                self.bandwidth,
                self.packet_tenths_ms,
                true,
                FrameCountCode::One,
            )?;
            return Ok(EncodedSilkPacket {
                packet: vec![toc],
                reconstructed: vec![0.0; total_len],
                voiced: false,
            });
        }

        // §4.2.5 / §2.1.7: re-encode the PREVIOUS packet's intervals as
        // this packet's LBRR frames, from the pre-packet analyzer
        // snapshots at the reduced rate. The stored downmix products +
        // weight quintuples make the redundant copy code the identical
        // §4.2.8 mix. Per channel, an interval without an LBRR frame
        // re-arms the §4.2.4 gap rules.
        let (lbrr_mid, lbrr_side): (Vec<Option<AnalyzedFrame>>, Vec<Option<AnalyzedFrame>>) =
            match self.pending_fec.take() {
                Some(pending) => {
                    let mut lm = pending.mid_analyzer;
                    let mut ls = pending.side_analyzer;
                    lm.rearm_for_lbrr();
                    ls.rearm_for_lbrr();
                    let mut mid_first = true;
                    let mut side_first = true;
                    let mut mids = Vec::with_capacity(self.frames_per_packet);
                    let mut sides = Vec::with_capacity(self.frames_per_packet);
                    for iv in &pending.intervals {
                        // §2.1.7 loss-optimised importance gate on the
                        // mid channel (see the mono path).
                        let rms = interval_rms(&iv.mid_pcm);
                        let important = !(1..=LBRR_ONSET_ONLY_MAX_LOSS_PERC)
                            .contains(&self.loss_perc)
                            || lbrr_interval_is_onset(rms, self.lbrr_prev_rms);
                        self.lbrr_prev_rms = rms;
                        // Side first: the mid LBRR frame's §4.2.7.2
                        // flag depends on whether a side LBRR frame
                        // actually rides this interval.
                        let side_frame = if iv.side_active && important {
                            ls.follow_mid_target(
                                &lm,
                                interval_rms(&iv.side_pcm),
                                interval_rms(&iv.mid_pcm),
                            );
                            let sf = ls.analyze_frame_sized(
                                &iv.side_pcm,
                                side_first,
                                self.silk_frame_size,
                            )?;
                            if sf.header.frame_type >= 2 {
                                side_first = false;
                                Some(sf)
                            } else {
                                ls.mark_lbrr_gap();
                                side_first = true;
                                None
                            }
                        } else {
                            ls.mark_lbrr_gap();
                            side_first = true;
                            None
                        };
                        let mf =
                            lm.analyze_frame_sized(&iv.mid_pcm, mid_first, self.silk_frame_size)?;
                        if mf.header.frame_type >= 2 && important {
                            let mut mf = mf;
                            mf.header.stereo = Some(iv.weights);
                            // §4.2.7.2 on an LBRR mid frame: the flag
                            // is present (and must be SET) iff no side
                            // LBRR frame follows in this interval.
                            mf.header.mid_only_flag = if side_frame.is_some() {
                                None
                            } else {
                                Some(true)
                            };
                            mid_first = false;
                            mids.push(Some(mf));
                        } else {
                            lm.mark_lbrr_gap();
                            mid_first = true;
                            mids.push(None);
                        }
                        sides.push(side_frame);
                    }
                    (mids, sides)
                }
                None => (
                    vec![None; self.frames_per_packet],
                    vec![None; self.frames_per_packet],
                ),
            };
        let fec_snapshot = self.fec.then(|| (self.mid.clone(), self.side.clone()));
        let mut fec_intervals: Vec<PendingFecStereoInterval> =
            Vec::with_capacity(self.frames_per_packet);

        let mut mid_frames: Vec<AnalyzedFrame> = Vec::with_capacity(self.frames_per_packet);
        let mut side_frames: Vec<Option<AnalyzedFrame>> =
            Vec::with_capacity(self.frames_per_packet);

        // First coded packet after a DTX run: no LTP on the first
        // interval's frames (see [`DtxState::take_resume`]).
        let dtx_resume = self.dtx.take_resume();
        for k in 0..self.frames_per_packet {
            self.mid.force_unvoiced = dtx_resume && k == 0;
            self.side.force_unvoiced = dtx_resume && k == 0;
            let l = &left[k * flen..(k + 1) * flen];
            let r = &right[k * flen..(k + 1) * flen];
            // The §4.2.8 one-sample lookahead: the next interval's
            // first pair inside the packet, the caller's `next_lr` on
            // the last interval.
            let interval_next = if k + 1 < self.frames_per_packet {
                Some((left[(k + 1) * flen], right[(k + 1) * flen]))
            } else {
                next_lr
            };

            // ---- §5.2.3.4 stereo mixing: estimate + quantize weights,
            // then run the exact §4.2.8 inverse with the QUANTIZED pair
            // (what the decoder will apply), per interval — the decoder
            // reads one §4.2.7.1 quintuple per mid frame and restarts
            // its 8 ms interpolation ramp each interval. ----
            let mid_raw: Vec<f32> = l.iter().zip(r).map(|(&a, &b)| (a + b) / 2.0).collect();
            let side_raw: Vec<f32> = l.iter().zip(r).map(|(&a, &b)| (a - b) / 2.0).collect();
            let mid_next = match interval_next {
                Some((a, b)) => (a + b) / 2.0,
                None => mid_raw[flen - 1],
            };
            let target =
                estimate_stereo_weights_ridge(&mid_raw, &side_raw, self.prev_mid, mid_next)?;
            let weight_symbols = self.mid.quantize_stereo_weights(StereoPredictionWeights {
                w0_q13: target.w0_q13,
                w1_q13: target.w1_q13,
            });
            let decoded_w = weight_symbols.weights();
            let ms = stereo_lr_to_ms(
                self.bandwidth,
                l,
                r,
                StereoWeightsQ13 {
                    w0_q13: decoded_w.w0_q13,
                    w1_q13: decoded_w.w1_q13,
                },
                interval_next,
                &mut self.downmix,
            )?;
            self.prev_mid = mid_raw[flen - 1];

            // ---- Mid-only decision (§4.2.7.2), per interval. ----
            let side_energy: f64 = ms.side.iter().map(|&v| (v as f64) * (v as f64)).sum();
            let side_rms = (side_energy / flen as f64).sqrt();
            let code_side = !self.mid.floor_encoding
                && side_worth_coding(side_rms, interval_rms(&ms.mid), self.mid.pulse_rms);

            // ---- Per-channel analysis. ----
            let mut mid_frame =
                self.mid
                    .analyze_frame_sized(&ms.mid, k == 0, self.silk_frame_size)?;
            mid_frame.header.stereo = Some(weight_symbols);

            let side_active;
            if code_side {
                // The side channel's "first frame" is the packet's
                // first interval; a side frame after a mid-only
                // interval keeps `first_in_packet = false` (the
                // decoder's side sequence cleared its bases but not its
                // §4.2.7.6.3 first-frame flag — mirroring
                // `mark_interval_uncoded(false)`).
                self.side
                    .follow_mid_target(&self.mid, side_rms, interval_rms(&ms.mid));
                let side_frame =
                    self.side
                        .analyze_frame_sized(&ms.side, k == 0, self.silk_frame_size)?;
                // §4.2.7.2: the mid-only flag is present iff the side
                // VAD for the interval is CLEAR. A coded ACTIVE side
                // frame (type >= 2) sets the VAD, so the flag is
                // absent; a coded INACTIVE side frame leaves the VAD
                // clear and the flag rides as `Some(false)`.
                side_active = side_frame.header.frame_type >= 2;
                mid_frame.header.mid_only_flag = if side_active { None } else { Some(false) };
                mid_frames.push(mid_frame);
                side_frames.push(Some(side_frame));
            } else {
                // Mid-only: flag present and set; the decoder clears
                // the side channel's synthesis state and carried bases
                // after the uncoded side frame — mirror it.
                side_active = false;
                mid_frame.header.mid_only_flag = Some(true);
                self.side.reset();
                mid_frames.push(mid_frame);
                side_frames.push(None);
            }
            if fec_snapshot.is_some() {
                fec_intervals.push(PendingFecStereoInterval {
                    mid_pcm: ms.mid.clone(),
                    side_pcm: ms.side.clone(),
                    side_active,
                    weights: weight_symbols,
                });
            }
        }
        self.mid.force_unvoiced = false;
        self.side.force_unvoiced = false;
        if let Some((mid_analyzer, side_analyzer)) = fec_snapshot {
            self.pending_fec = Some(PendingFecStereo {
                intervals: fec_intervals,
                mid_analyzer,
                side_analyzer,
            });
        }

        let intervals: Vec<StereoIntervalScripts<'_>> = mid_frames
            .iter()
            .zip(side_frames.iter())
            .map(|(m, s)| StereoIntervalScripts {
                mid: m.symbols(),
                side: s.as_ref().map(AnalyzedFrame::symbols),
            })
            .collect();
        let lbrr: Vec<StereoIntervalLbrr<'_>> = lbrr_mid
            .iter()
            .zip(lbrr_side.iter())
            .map(|(m, s)| StereoIntervalLbrr {
                mid: m.as_ref().map(AnalyzedFrame::symbols),
                side: s.as_ref().map(AnalyzedFrame::symbols),
            })
            .collect();
        let (packet, _, _, final_rng, side_bits) =
            crate::silk_packet_encode::encode_silk_only_packet_stereo_red_rng(
                self.bandwidth,
                self.packet_tenths_ms,
                &intervals,
                &lbrr,
                red_pos,
            )?;
        self.last_final_rng = final_rng;
        update_side_share(&mut self.side_share, side_bits, 8 * packet.len() as u32);

        let mut reconstructed = Vec::with_capacity(total_len);
        let mut voiced = false;
        for m in &mid_frames {
            reconstructed.extend_from_slice(&m.reconstructed);
            voiced |= m.voiced;
        }
        Ok(EncodedSilkPacket {
            packet,
            reconstructed,
            voiced,
        })
    }

    /// [`Self::encode_packet`] with §3.2.5 CBR transport shaping (see
    /// [`SilkEncoderMono::encode_packet_cbr`]).
    pub fn encode_packet_cbr(
        &mut self,
        left: &[f32],
        right: &[f32],
        next_lr: Option<(f32, f32)>,
        target_bytes: usize,
    ) -> Result<EncodedSilkPacket, Error> {
        let mut out = self.encode_packet(left, right, next_lr)?;
        // A §2.1.9 DTX marker is never padded to the CBR size.
        if !out.is_dtx() {
            out.packet = crate::packet_compose::pad_packet_to(&out.packet, target_bytes)?;
        }
        Ok(out)
    }

    /// [`Self::encode_packet`] under SILK-layer rate control (see
    /// [`SilkEncoderMono::encode_packet_elected`]): both channels'
    /// quantization knobs move together in the search, and the
    /// adopted knob warm-starts the next election.
    pub fn encode_packet_elected(
        &mut self,
        left: &[f32],
        right: &[f32],
        next_lr: Option<(f32, f32)>,
        elected_bytes: usize,
    ) -> Result<EncodedSilkPacket, Error> {
        // The rate the noise-shaping chirps follow, per SILK channel:
        // the elected packet split by the side's measured bit share.
        let seconds = f64::from(self.packet_tenths_ms) / 10_000.0;
        note_stereo_shaping_rates(
            &mut self.mid,
            &mut self.side,
            elected_bytes as f64 * 8.0 / seconds,
            seconds,
            self.side_share,
        );
        let start = self.mid.pulse_target();
        let hard = self.mid.hard_ceiling;
        // See the mono encoder: LBRR yields to a hard ceiling.
        let retry = (hard && self.pending_fec.is_some()).then(|| self.clone());
        let encode = |enc: &mut Self, q: f64| {
            enc.mid.set_pulse_target(q);
            enc.side.set_pulse_target(q);
            enc.encode_packet(left, right, next_lr)
        };
        let (mut adopted, mut pkt) = elect_packet_encode(self, start, elected_bytes, hard, encode)?;
        if let Some(mut base) = retry
            && pkt.packet.len() > elected_bytes
        {
            base.pending_fec = None;
            let (a2, p2) = elect_packet_encode(&base, start, elected_bytes, hard, encode)?;
            if p2.packet.len() < pkt.packet.len() {
                (adopted, pkt) = (a2, p2);
            }
        }
        *self = adopted;
        Ok(pkt)
    }
}

/// SILK-layer rate control: search the excitation-pulse-RMS knob so
/// one packet's emitted size lands on `target_bytes` (total bytes,
/// TOC included), electing among up to [`ELECT_MAX_ATTEMPTS`]
/// full-packet trial encodes on cloned encoder state.
///
/// `encode(state, pulse_target)` must set the knob on the clone and
/// run the ordinary packet encode. See [`elect_by_size`] for the
/// adoption rule; a §2.1.9 DTX marker is knob-independent and adopted
/// at once.
fn elect_packet_encode<S, F>(
    state: &S,
    start_pulse_target: f64,
    target_bytes: usize,
    hard_ceiling: bool,
    encode: F,
) -> Result<(S, EncodedSilkPacket), Error>
where
    S: Clone,
    F: Fn(&mut S, f64) -> Result<EncodedSilkPacket, Error>,
{
    elect_by_size(
        state,
        start_pulse_target,
        target_bytes,
        hard_ceiling,
        |s, q| {
            let pkt = encode(s, q)?;
            let size = pkt.packet.len();
            let fixed = pkt.is_dtx();
            Ok((pkt, size, fixed))
        },
    )
}

/// The generic size election behind [`elect_packet_encode`] (and the
/// Hybrid arms' SILK-layer share): `encode(state, pulse_target)`
/// sets the knob on a clone and returns `(product, size_bytes,
/// knob_independent)`. The election adopts the attempt whose size is
/// the largest not exceeding the target (quantization precision is
/// monotone in size, so that is the closest-from-below attempt); when
/// even the coarsest quantization overshoots — the header-bits floor
/// of the coded frames exceeds the target — the smallest achieved
/// product is adopted instead (floor-raise semantics: the caller's
/// drift accounting repays the excess). When no attempt produces a
/// product at all (every one overran the §3.2.1 frame limit), the
/// floor encoding (knob `<= 0`, pulse-less frames) is adopted, so the
/// election only fails where the floor encoding itself does. A
/// `knob_independent` product
/// (a DTX marker) is adopted immediately. Returns the adopted state
/// (its analyzers carry the adopted knob as the next packet's warm
/// start) and the product.
///
/// The size-vs-knob relation is close to affine over a packet
/// (excitation pulses dominate the varying cost), so the search is a
/// warm-started secant iteration in the knob, clamped to
/// [`PULSE_TARGET_MIN`]..[`PULSE_TARGET_MAX`].
pub(crate) fn elect_by_size<S, T, F>(
    state: &S,
    start_pulse_target: f64,
    target_bytes: usize,
    hard_ceiling: bool,
    encode: F,
) -> Result<(S, T), Error>
where
    S: Clone,
    T: Clone,
    F: Fn(&mut S, f64) -> Result<(T, usize, bool), Error>,
{
    let target = target_bytes.max(2) as f64;
    let mut q = start_pulse_target.clamp(PULSE_TARGET_MIN, PULSE_TARGET_MAX);
    // (knob, size) evaluations for the secant update.
    let mut evals: Vec<(f64, f64)> = Vec::with_capacity(ELECT_MAX_ATTEMPTS);
    // Best attempt not exceeding the target (largest size).
    let mut best_under: Option<(S, T, usize)> = None;
    // Smallest attempt overall (the floor-raise fallback).
    let mut smallest: Option<(S, T, usize)> = None;
    let mut last_err = Error::MalformedPacket;
    for _ in 0..ELECT_MAX_ATTEMPTS {
        let mut cand = state.clone();
        // An attempt can overrun the §3.2.1 frame limit inside the
        // packet writer (adversarial content at a generous quality):
        // that is a "too big" outcome, not a failure — drop the knob
        // hard and keep searching. Only a search that never produces
        // a packet at all errors out.
        let (product, size_bytes, fixed) = match encode(&mut cand, q) {
            Ok(v) => v,
            Err(e) => {
                last_err = e;
                evals.clear();
                let next = (q / 4.0).max(PULSE_TARGET_MIN);
                if (next - q).abs() < 1e-9 {
                    break;
                }
                q = next;
                continue;
            }
        };
        if fixed {
            return Ok((cand, product));
        }
        let size = size_bytes as f64;
        if size <= target && best_under.as_ref().is_none_or(|(_, _, b)| size_bytes > *b) {
            best_under = Some((cand.clone(), product.clone(), size_bytes));
        }
        if smallest.as_ref().is_none_or(|(_, _, b)| size_bytes < *b) {
            smallest = Some((cand, product, size_bytes));
        }
        if size <= target && size >= ELECT_ACCEPT_FRACTION * target {
            break;
        }
        evals.push((q, size));
        // Next knob: secant through the two most recent distinct
        // evaluations, multiplicative bootstrap otherwise. A flat
        // size response over a small knob step (the size is
        // quantized to whole bytes) takes a decisive halving /
        // doubling step in the needed direction instead; only a knob
        // already pinned at its bound stops the search (inactive
        // content at its header floor).
        let next = if evals.len() >= 2 {
            let (q1, s1) = evals[evals.len() - 2];
            let (q2, s2) = evals[evals.len() - 1];
            if (s2 - s1).abs() < 0.51 {
                let pinned = (size > target && q <= PULSE_TARGET_MIN)
                    || (size < target && q >= PULSE_TARGET_MAX);
                if pinned {
                    break;
                }
                if size > target { q2 * 0.5 } else { q2 * 2.0 }
            } else {
                q2 + (target - s2) * (q2 - q1) / (s2 - s1)
            }
        } else {
            q * (target / size).clamp(0.25, 4.0)
        };
        let next = next.clamp(q / 4.0, q * 4.0);
        let mut next = next.clamp(PULSE_TARGET_MIN, PULSE_TARGET_MAX);
        // Once the target is bracketed (a knob that fits and a larger
        // one that overshoots), keep the step strictly inside the
        // bracket: the size response is only roughly affine, and a
        // secant step out of the bracket wastes the remaining trials.
        let under = evals
            .iter()
            .filter(|e| e.1 <= target)
            .max_by(|a, b| a.0.total_cmp(&b.0));
        let over = evals
            .iter()
            .filter(|e| e.1 > target)
            .min_by(|a, b| a.0.total_cmp(&b.0));
        if let (Some(&(q_lo, _)), Some(&(q_hi, _))) = (under, over)
            && q_lo < q_hi
            && !(next > q_lo && next < q_hi)
        {
            next = (q_lo * q_hi).sqrt();
        }
        if (next - q).abs() < 1e-6 {
            break;
        }
        q = next;
    }
    if best_under.is_none() && (hard_ceiling || smallest.is_none()) {
        // Every attempt overshot a hard ceiling — or, hard ceiling or
        // not, no attempt produced a packet at all (each one overran
        // the §3.2.1 frame limit, which a pulse-less frame cannot):
        // the floor encoding (knob 0) is the smallest packet the
        // content allows at full envelope precision. Deeper floors
        // (knob < 0) trade §4.2.7.5 envelope precision for bits, down
        // to the cheapest index set at `-FLOOR_DEPTH_MAX`; when that
        // fits, the shallowest depth that still fits is bisected for.
        let try_depth = |q: f64, smallest: &mut Option<(S, T, usize)>| -> Option<bool> {
            let mut cand = state.clone();
            let (product, size_bytes, _) = encode(&mut cand, q).ok()?;
            let fits = size_bytes <= target_bytes;
            if fits || smallest.as_ref().is_none_or(|(_, _, b)| size_bytes < *b) {
                *smallest = Some((cand, product, size_bytes));
            }
            Some(fits)
        };
        if try_depth(0.0, &mut smallest) != Some(true)
            && try_depth(-FLOOR_DEPTH_MAX, &mut smallest) == Some(true)
        {
            let (mut shallow, mut deep) = (0.0f64, -FLOOR_DEPTH_MAX);
            for _ in 0..FLOOR_BISECTION_STEPS {
                let mid = 0.5 * (shallow + deep);
                let mut probe = None;
                match try_depth(mid, &mut probe) {
                    Some(true) => {
                        deep = mid;
                        smallest = probe;
                    }
                    _ => shallow = mid,
                }
            }
        }
    }
    best_under
        .or(smallest)
        .map(|(s, t, _)| (s, t))
        .ok_or(last_err)
}

/// §5.2.3.3 prediction gain of the LPC synthesis filter `1/A(z)` for
/// predictor-form coefficients `a` (`x[i] ≈ Σ a[k]·x[i-k-1]`):
/// `(Π (1 - r_k²))^-0.5` over the reflection coefficients obtained by
/// the step-down recursion (an unstable set saturates at the clamp
/// the caller applies).
fn prediction_gain(a: &[f32]) -> f64 {
    let mut c: Vec<f64> = a.iter().map(|&v| f64::from(v)).collect();
    let mut energy = 1.0f64;
    for m in (1..=c.len()).rev() {
        let k = c[m - 1];
        let denom = 1.0 - k * k;
        if denom <= 1e-6 {
            return f64::INFINITY;
        }
        energy /= denom;
        let prev = c.clone();
        for j in 0..m - 1 {
            c[j] = (prev[j] + k * prev[m - 2 - j]) / denom;
        }
    }
    energy.sqrt()
}

/// Ridge weight of [`estimate_stereo_weights_ridge`], as a fraction of
/// the mid frame energy added to both diagonal terms.
const STEREO_RIDGE: f64 = 0.05;

/// The §5.2.2 side-from-mid prediction weights for one frame: the
/// least-squares fit of [`crate::silk_stereo::estimate_stereo_weights`]
/// with a ridge term. The low-passed mid and the mid itself are nearly
/// collinear on low-frequency content (speech), and the plain normal
/// equations then answer with large opposite weights that cancel on
/// the input — but not on the coded mid, whose quantization noise the
/// decoder's prediction scales into the left/right difference. The
/// ridge (a fraction of the mid energy on the diagonal, what a mid
/// coding noise at that relative level adds to the normal equations)
/// keeps the weights at the size the coded mid can support.
pub(crate) fn estimate_stereo_weights_ridge(
    mid: &[f32],
    side_raw: &[f32],
    prev_mid: f32,
    mid_next: f32,
) -> Result<crate::silk_stereo::StereoWeightsQ13, Error> {
    let n2 = mid.len();
    if n2 == 0 || side_raw.len() != n2 {
        return Err(Error::MalformedPacket);
    }
    let (mut pp, mut pm, mut mm, mut ps, mut ms) = (0f64, 0f64, 0f64, 0f64, 0f64);
    for k in 0..n2 {
        let m_km1 = f64::from(if k >= 1 { mid[k - 1] } else { prev_mid });
        let m_kp1 = f64::from(if k + 1 < n2 { mid[k + 1] } else { mid_next });
        let m = f64::from(mid[k]);
        let p0 = (m_km1 + 2.0 * m + m_kp1) / 4.0;
        let s = f64::from(side_raw[k]);
        pp += p0 * p0;
        pm += p0 * m;
        mm += m * m;
        ps += p0 * s;
        ms += m * s;
    }
    let ridge = STEREO_RIDGE * mm;
    let (pp, mm) = (pp + ridge, mm + ridge);
    let det = pp * mm - pm * pm;
    if det.abs() < 1e-12 {
        return Ok(crate::silk_stereo::StereoWeightsQ13::default());
    }
    let w0 = (ps * mm - ms * pm) / det;
    let w1 = (ms * pp - ps * pm) / det;
    let to_q13 = |w: f64| {
        (w * 8192.0)
            .round()
            .clamp(-(1 << 30) as f64, (1 << 30) as f64) as i32
    };
    Ok(crate::silk_stereo::StereoWeightsQ13 {
        w0_q13: to_q13(w0),
        w1_q13: to_q13(w1),
    })
}

/// Table 13 delta-gain PDF (§4.2.7.4), in 1/256 units.
const GAIN_DELTA_PDF: [u8; 41] = [
    6, 5, 11, 31, 132, 21, 8, 4, 3, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
];

/// Weight of one squared `log_gain` step of deviation from the desired
/// gain, in bits, for [`quantize_gains_rd`]. A step is about 1.4 dB of
/// quantization step size; the closed loop reproduces the signal
/// whatever the gain, so a one-step deviation only moves the coding
/// noise by that much, while a gain walk costs 2–5 bits per step.
const GAIN_RD_STEP_BITS: f64 = 1.0;

/// The §4.2.7.4 delta-path reconstruction
/// `log_gain = clamp(0, max(2*delta - 16, prev + delta - 4), 63)`.
fn delta_log_gain(delta: u8, prev: u8) -> u8 {
    let delta = i32::from(delta);
    (2 * delta - 16)
        .max(i32::from(prev) + delta - 4)
        .clamp(0, 63) as u8
}

/// Rate–distortion choice of the §4.2.7.4 gain symbols for a desired
/// per-subframe `log_gain` plan: a trellis over the decoded gain that
/// minimizes the Table 13 symbol cost plus [`GAIN_RD_STEP_BITS`] per
/// squared step of deviation. Among symbols decoding to the same gain
/// (the clamps at either end of the range alias several) it takes the
/// most probable one. Returns the symbols and the gains the decoder
/// reconstructs from them.
fn quantize_gains_rd(
    cfg: SubframeGainsConfig,
    desired: &[u8],
) -> Result<(Vec<GainSymbol>, SubframeGains), Error> {
    let num = usize::from(cfg.num_subframes);
    if desired.len() != num || desired.iter().any(|&g| g > 63) {
        return Err(Error::MalformedPacket);
    }
    let bits: Vec<f64> = GAIN_DELTA_PDF
        .iter()
        .map(|&p| (256.0 / f64::from(p)).log2())
        .collect();
    // Starting state: the independent first gain is coded as desired
    // (the decoder's clamp may raise it); otherwise the carried gain.
    let (start, first_delta) = if cfg.first_subframe_is_independent {
        let d = match cfg.previous_log_gain {
            Some(p) => desired[0].max(p.saturating_sub(16)),
            None => desired[0],
        };
        (d, 1usize)
    } else {
        (cfg.previous_log_gain.ok_or(Error::MalformedPacket)?, 0usize)
    };
    let mut cost = [f64::INFINITY; 64];
    cost[usize::from(start)] = 0.0;
    // back[k][gain] = (previous gain, delta symbol)
    let mut back = vec![[(0u8, 0u8); 64]; num];
    for k in first_delta..num {
        let want = f64::from(desired[k]);
        let mut next = [f64::INFINITY; 64];
        for p in 0..64u8 {
            let c0 = cost[usize::from(p)];
            if !c0.is_finite() {
                continue;
            }
            for delta in 0..=40u8 {
                let g = delta_log_gain(delta, p);
                let err = f64::from(g) - want;
                let c = c0 + bits[usize::from(delta)] + GAIN_RD_STEP_BITS * err * err;
                if c < next[usize::from(g)] {
                    next[usize::from(g)] = c;
                    back[k][usize::from(g)] = (p, delta);
                }
            }
        }
        cost = next;
    }
    let mut state = (0..64)
        .min_by(|&a, &b| cost[a].total_cmp(&cost[b]))
        .unwrap_or(0) as u8;
    let mut symbols = vec![GainSymbol::Delta(0); num];
    for k in (first_delta..num).rev() {
        let (p, delta) = back[k][usize::from(state)];
        symbols[k] = GainSymbol::Delta(delta);
        state = p;
    }
    if first_delta == 1 {
        symbols[0] = GainSymbol::Independent(desired[0]);
    }
    let mut scratch = crate::range_encoder::RangeEncoder::new();
    let gains = SubframeGains::encode(&mut scratch, cfg, &symbols)?;
    Ok((symbols, gains))
}

/// Map a desired linear Q16 gain to the §4.2.7.4 `log_gain` index
/// whose dequantised value is nearest in the log domain.
fn quantize_log_gain(want_gain_q16: f64) -> u8 {
    let want = want_gain_q16.max(1.0).ln();
    let mut best = (0u8, f64::MAX);
    for lg in 0..=63u8 {
        let g = silk_gains_dequant(lg) as f64;
        let err = (g.ln() - want).abs();
        if err < best.1 {
            best = (lg, err);
        }
    }
    best.0
}

impl SilkEncoderMono {
    /// Suppress the next packet (see [`DtxState::force_suppress_next`]).
    pub(crate) fn suppress_next_packet(&mut self) {
        self.dtx.force_suppress_next();
    }
}

impl SilkEncoderStereo {
    /// Suppress the next packet (see [`DtxState::force_suppress_next`]).
    pub(crate) fn suppress_next_packet(&mut self) {
        self.dtx.force_suppress_next();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::OpusDecoder;

    fn rms(pcm: &[i16]) -> f64 {
        let e: f64 = pcm.iter().map(|&v| (v as f64) * (v as f64)).sum();
        (e / pcm.len().max(1) as f64).sqrt()
    }

    fn snr_db(reference: &[f32], test: &[f32]) -> f64 {
        let mut sig = 0.0f64;
        let mut err = 0.0f64;
        for (&r, &t) in reference.iter().zip(test.iter()) {
            sig += (r as f64) * (r as f64);
            err += ((r - t) as f64) * ((r - t) as f64);
        }
        if err == 0.0 {
            return 120.0;
        }
        10.0 * (sig / err).log10()
    }

    /// Least-squares sinusoid projection at frequency `f_hz`: returns
    /// (amplitude, SNR dB of the fit). Absorbs the decoder
    /// resampler's delay/phase/gain, making it a pure "is this the
    /// input tone" metric.
    fn sine_projection(x: &[f64], f_hz: f64, rate: f64) -> (f64, f64) {
        let (mut ss, mut cc, mut sc, mut xs, mut xc) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (i, &v) in x.iter().enumerate() {
            let w = core::f64::consts::TAU * f_hz * i as f64 / rate;
            let (s, c) = w.sin_cos();
            ss += s * s;
            cc += c * c;
            sc += s * c;
            xs += v * s;
            xc += v * c;
        }
        let det = ss * cc - sc * sc;
        if det.abs() < 1e-9 {
            return (0.0, 0.0);
        }
        let a = (xs * cc - xc * sc) / det;
        let b = (xc * ss - xs * sc) / det;
        let mut sig = 0.0;
        let mut err = 0.0;
        for (i, &v) in x.iter().enumerate() {
            let w = core::f64::consts::TAU * f_hz * i as f64 / rate;
            let fit = a * w.sin() + b * w.cos();
            sig += fit * fit;
            err += (v - fit) * (v - fit);
        }
        let amp = (a * a + b * b).sqrt();
        if err == 0.0 {
            return (amp, 120.0);
        }
        (amp, 10.0 * (sig / err).log10())
    }

    /// End-to-end: encode a 400 Hz sine at WB from PCM alone, decode
    /// the packets with the real streaming OpusDecoder, and require
    /// the 48 kHz output to BE that sine (projection SNR), plus a
    /// healthy internal-rate closed-loop SNR.
    #[test]
    fn wb_sine_roundtrips_through_real_decoder() {
        let bw = Bandwidth::Wb;
        let mut enc = SilkEncoderMono::new(bw).unwrap();
        let flen = enc.frame_samples();
        assert_eq!(flen, 320);
        let fs = 16_000.0f64;
        let f = 400.0f64;

        let mut dec = OpusDecoder::new();
        let mut decoded_48k: Vec<f64> = Vec::new();
        let mut internal_snrs = Vec::new();
        for pkt_idx in 0..12 {
            let pcm: Vec<f32> = (0..flen)
                .map(|i| {
                    let t = (pkt_idx * flen + i) as f64 / fs;
                    (0.3 * (core::f64::consts::TAU * f * t).sin()) as f32
                })
                .collect();
            let out = enc.encode_packet(&pcm).unwrap();
            internal_snrs.push(snr_db(&pcm, &out.reconstructed));

            let audio = dec.decode_packet(&out.packet).unwrap();
            assert_eq!(audio.channels, 1);
            assert_eq!(audio.sample_rate_hz, 48_000);
            decoded_48k.extend(audio.pcm.iter().map(|&v| v as f64 / 32768.0));
        }

        // Steady-state packets (skip 2 warmup frames) must track the
        // input closely at the internal rate.
        let steady = &internal_snrs[2..];
        let avg = steady.iter().sum::<f64>() / steady.len() as f64;
        assert!(avg > 12.0, "internal-rate SNR too low: {avg:.1} dB");

        // The 48 kHz decode must BE the 400 Hz tone.
        let tail = &decoded_48k[decoded_48k.len() / 3..];
        let (_, proj) = sine_projection(tail, f, 48_000.0);
        assert!(proj > 10.0, "48 kHz sine projection SNR: {proj:.1} dB");
    }

    /// NB sine: same end-to-end path at 8 kHz internal rate.
    #[test]
    fn nb_sine_roundtrips_through_real_decoder() {
        let bw = Bandwidth::Nb;
        let mut enc = SilkEncoderMono::new(bw).unwrap();
        let flen = enc.frame_samples();
        assert_eq!(flen, 160);
        let fs = 8_000.0f64;
        let f = 220.0f64;

        let mut dec = OpusDecoder::new();
        let mut decoded_48k: Vec<f64> = Vec::new();
        for pkt_idx in 0..10 {
            let pcm: Vec<f32> = (0..flen)
                .map(|i| {
                    let t = (pkt_idx * flen + i) as f64 / fs;
                    (0.25 * (core::f64::consts::TAU * f * t).sin()) as f32
                })
                .collect();
            let out = enc.encode_packet(&pcm).unwrap();
            let audio = dec.decode_packet(&out.packet).unwrap();
            decoded_48k.extend(audio.pcm.iter().map(|&v| v as f64 / 32768.0));
        }
        let tail = &decoded_48k[decoded_48k.len() / 3..];
        let (_, proj) = sine_projection(tail, f, 48_000.0);
        assert!(proj > 10.0, "48 kHz sine projection SNR: {proj:.1} dB");
    }

    /// Speech-like signal — a glottal-style pulse train through a
    /// one-pole resonator (rich harmonics an order-16 LPC cannot
    /// fully whiten, unlike a few pure sinusoids) — must classify
    /// voiced, track well, and decode cleanly.
    #[test]
    fn pulse_train_encodes_voiced_and_decodes() {
        let bw = Bandwidth::Wb;
        let mut enc = SilkEncoderMono::new(bw).unwrap();
        let flen = enc.frame_samples();
        let period = 100usize; // 160 Hz at 16 kHz

        let mut dec = OpusDecoder::new();
        let mut any_voiced = false;
        let mut snrs = Vec::new();
        let mut lp = 0.0f64; // one-pole resonator state
        let mut sample_idx = 0usize;
        for _pkt in 0..8 {
            let pcm: Vec<f32> = (0..flen)
                .map(|_| {
                    let pulse = if sample_idx.is_multiple_of(period) {
                        1.0
                    } else {
                        0.0
                    };
                    lp = 0.75 * lp + 0.25 * pulse;
                    sample_idx += 1;
                    (0.5 * lp) as f32
                })
                .collect();
            let out = enc.encode_packet(&pcm).unwrap();
            any_voiced |= out.voiced;
            snrs.push(snr_db(&pcm, &out.reconstructed));
            dec.decode_packet(&out.packet).unwrap();
        }
        assert!(any_voiced, "pulse train never classified voiced");
        let steady = &snrs[2..];
        let avg = steady.iter().sum::<f64>() / steady.len() as f64;
        assert!(avg > 10.0, "pulse-train tracking SNR too low: {avg:.1} dB");
    }

    /// 10 ms packets (one 2-subframe SILK frame, §4.2.7.5.5 factor not
    /// stored): NB sine end-to-end through the streaming decoder with
    /// the §3 sample count and the tone preserved.
    #[test]
    fn nb_sine_10ms_packets_roundtrip() {
        let bw = Bandwidth::Nb;
        let mut enc = SilkEncoderMono::with_packet_duration(bw, 100).unwrap();
        let flen = enc.frame_samples();
        assert_eq!(flen, 80); // 10 ms at 8 kHz
        let fs = 8_000.0f64;
        let f = 220.0f64;

        let mut dec = OpusDecoder::new();
        let mut decoded_48k: Vec<f64> = Vec::new();
        for pkt_idx in 0..20 {
            let pcm: Vec<f32> = (0..flen)
                .map(|i| {
                    let t = (pkt_idx * flen + i) as f64 / fs;
                    (0.3 * (core::f64::consts::TAU * f * t).sin()) as f32
                })
                .collect();
            let out = enc.encode_packet(&pcm).unwrap();
            let audio = dec.decode_packet(&out.packet).unwrap();
            assert_eq!(audio.channels, 1);
            // §3.1: a 10 ms packet is 480 samples at 48 kHz.
            assert_eq!(audio.pcm.len(), 480);
            decoded_48k.extend(audio.pcm.iter().map(|&v| v as f64 / 32768.0));
        }
        let tail = &decoded_48k[decoded_48k.len() / 3..];
        let (_, proj) = sine_projection(tail, f, 48_000.0);
        assert!(proj > 8.0, "48 kHz sine projection SNR: {proj:.1} dB");
    }

    /// 10 ms stereo packets (with FEC on, exercising the 10 ms LBRR
    /// path too) decode with the right shape on the real decoder.
    #[test]
    fn stereo_10ms_packets_with_fec_decode() {
        let bw = Bandwidth::Wb;
        let mut enc = SilkEncoderStereo::with_packet_duration(bw, 100).unwrap();
        enc.set_fec(true);
        let flen = enc.frame_samples();
        assert_eq!(flen, 160); // 10 ms at 16 kHz, per channel
        let fs = 16_000.0f64;

        let r#gen = |i: usize| -> (f32, f32) {
            let t = i as f64 / fs;
            let s = (core::f64::consts::TAU * 500.0 * t).sin();
            ((0.35 * s) as f32, (0.15 * s) as f32)
        };
        let mut dec = OpusDecoder::new();
        for pkt_idx in 0..8 {
            let mut left = Vec::with_capacity(flen);
            let mut right = Vec::with_capacity(flen);
            for i in 0..flen {
                let (l, r) = r#gen(pkt_idx * flen + i);
                left.push(l);
                right.push(r);
            }
            let next = r#gen((pkt_idx + 1) * flen);
            let out = enc.encode_packet(&left, &right, Some(next)).unwrap();
            let audio = dec.decode_packet(&out.packet).unwrap();
            assert_eq!(audio.channels, 2);
            assert_eq!(audio.pcm.len(), 2 * 480);
        }
    }

    /// 40 ms multi-frame packets (two §4.2.2 SILK frames per packet)
    /// from PCM: the intra-packet delta-gain / relative-lag threading
    /// must decode end-to-end on the real streaming decoder with the
    /// §3 sample count and the input tone preserved.
    #[test]
    fn wb_sine_40ms_multiframe_roundtrips() {
        let bw = Bandwidth::Wb;
        let mut enc = SilkEncoderMono::with_packet_duration(bw, 400).unwrap();
        let flen = enc.frame_samples();
        assert_eq!(flen, 640); // 40 ms at 16 kHz
        let fs = 16_000.0f64;
        let f = 400.0f64;

        let mut dec = OpusDecoder::new();
        let mut decoded_48k: Vec<f64> = Vec::new();
        for pkt_idx in 0..6 {
            let pcm: Vec<f32> = (0..flen)
                .map(|i| {
                    let t = (pkt_idx * flen + i) as f64 / fs;
                    (0.3 * (core::f64::consts::TAU * f * t).sin()) as f32
                })
                .collect();
            let out = enc.encode_packet(&pcm).unwrap();
            let audio = dec.decode_packet(&out.packet).unwrap();
            assert_eq!(audio.channels, 1);
            // §3.1: a 40 ms packet is 1920 samples at 48 kHz.
            assert_eq!(audio.pcm.len(), 1920);
            decoded_48k.extend(audio.pcm.iter().map(|&v| v as f64 / 32768.0));
        }
        let tail = &decoded_48k[decoded_48k.len() / 3..];
        let (_, proj) = sine_projection(tail, f, 48_000.0);
        assert!(proj > 10.0, "48 kHz sine projection SNR: {proj:.1} dB");
    }

    /// 60 ms multi-frame packets on a voiced pulse train: successive
    /// voiced frames inside one packet exercise the §4.2.7.6.1
    /// relative-lag coding; the packets must decode and track.
    #[test]
    fn mb_60ms_multiframe_voiced_pulse_train() {
        let bw = Bandwidth::Mb;
        let mut enc = SilkEncoderMono::with_packet_duration(bw, 600).unwrap();
        let flen = enc.frame_samples();
        assert_eq!(flen, 720); // 60 ms at 12 kHz
        let period = 80usize; // 150 Hz at 12 kHz

        let mut dec = OpusDecoder::new();
        let mut any_voiced = false;
        let mut snrs = Vec::new();
        let mut lp = 0.0f64;
        let mut sample_idx = 0usize;
        for _pkt in 0..4 {
            let pcm: Vec<f32> = (0..flen)
                .map(|_| {
                    let pulse = if sample_idx.is_multiple_of(period) {
                        1.0
                    } else {
                        0.0
                    };
                    lp = 0.75 * lp + 0.25 * pulse;
                    sample_idx += 1;
                    (0.5 * lp) as f32
                })
                .collect();
            let out = enc.encode_packet(&pcm).unwrap();
            any_voiced |= out.voiced;
            snrs.push(snr_db(&pcm, &out.reconstructed));
            let audio = dec.decode_packet(&out.packet).unwrap();
            // §3.1: a 60 ms packet is 2880 samples at 48 kHz.
            assert_eq!(audio.pcm.len(), 2880);
        }
        assert!(any_voiced, "pulse train never classified voiced");
        let steady = &snrs[1..];
        let avg = steady.iter().sum::<f64>() / steady.len() as f64;
        assert!(avg > 8.0, "multi-frame tracking SNR too low: {avg:.1} dB");
    }

    /// Deterministic mixed test content: tone + harmonic + a small
    /// noise floor (so the rate ladder is continuous, unlike a pure
    /// tone whose low-rate packets ride the LTP oscillator alone).
    fn mixed_sig(i: usize, rate_hz: f64) -> f32 {
        let t = i as f64 / rate_hz;
        let mut x = 0.25 * (core::f64::consts::TAU * 400.0 * t).sin()
            + 0.1 * (core::f64::consts::TAU * 1250.0 * t + 0.7).sin();
        let mut lcg = (i as u32)
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        lcg ^= lcg >> 13;
        x += 0.03 * ((lcg & 0xffff) as f64 / 32768.0 - 1.0);
        x as f32
    }

    /// SILK-layer rate control (mono): elected packet sizes must track
    /// the byte target across a spread of targets, decode end-to-end,
    /// and quality must be monotone in the granted rate.
    #[test]
    fn elected_sizes_track_targets_mono() {
        let bw = Bandwidth::Wb;
        let mut proj_by_target = Vec::new();
        for &target in &[30usize, 50, 90] {
            let mut enc = SilkEncoderMono::new(bw).unwrap();
            let flen = enc.frame_samples();
            let mut dec = OpusDecoder::new();
            let mut decoded_48k: Vec<f64> = Vec::new();
            let mut sizes = Vec::new();
            for pkt_idx in 0..20 {
                let pcm: Vec<f32> = (0..flen)
                    .map(|i| mixed_sig(pkt_idx * flen + i, 16_000.0))
                    .collect();
                let out = enc.encode_packet_elected(&pcm, target).unwrap();
                // The election lands at or just under the target; a
                // flat local size response may leave the best attempt
                // a hair over (the drift accounting repays it).
                // The stream's first packet starts from an all-zero
                // synthesis state and may spend more to reach the
                // input level at once (the level guard).
                let slack = if pkt_idx == 0 { target / 3 } else { 0 };
                assert!(
                    out.packet.len() <= target + target / 12 + 1 + slack,
                    "target {target}: packet {} far over the election",
                    out.packet.len()
                );
                sizes.push(out.packet.len());
                let audio = dec.decode_packet(&out.packet).unwrap();
                decoded_48k.extend(audio.pcm.iter().map(|&v| v as f64 / 32768.0));
            }
            // Steady-state (post-warmup) sizes sit close under target.
            let steady = &sizes[3..];
            let avg = steady.iter().sum::<usize>() as f64 / steady.len() as f64;
            assert!(
                avg >= 0.75 * target as f64 && avg <= 1.02 * target as f64,
                "target {target}: avg size {avg:.1} off target"
            );
            let tail = &decoded_48k[decoded_48k.len() / 3..];
            let (_, proj) = sine_projection(tail, 400.0, 48_000.0);
            proj_by_target.push(proj);
        }
        // More rate must not lose quality (1 dB measurement slack).
        assert!(
            proj_by_target[2] + 1.0 >= proj_by_target[0],
            "quality ladder inverted: {proj_by_target:?}"
        );
        // The two-tone mix sits near the voicing threshold at 30 B, so
        // the lowest rung moves with every pitch / election change
        // (measured 3.0 dB after the coarse-to-fine pitch search).
        assert!(
            proj_by_target[0] > 2.5,
            "lowest-rate election unusable: {proj_by_target:?}"
        );
    }

    /// A target below the coded frames' floor is floor-raised: the
    /// packet exceeds the election but stays minimal and decodes.
    #[test]
    fn elected_tiny_target_floor_raises() {
        let bw = Bandwidth::Nb;
        let mut enc = SilkEncoderMono::new(bw).unwrap();
        let flen = enc.frame_samples();
        let mut dec = OpusDecoder::new();
        let mut floor_sizes = Vec::new();
        for pkt_idx in 0..6 {
            let pcm: Vec<f32> = (0..flen)
                .map(|i| mixed_sig(pkt_idx * flen + i, 8_000.0))
                .collect();
            let out = enc.encode_packet_elected(&pcm, 5).unwrap();
            floor_sizes.push(out.packet.len());
            dec.decode_packet(&out.packet).unwrap();
        }
        // The coarsest quantization's floor for a 20 ms NB frame is
        // well under the natural-quality size but above 5 bytes.
        // (The first packet builds the level up from an all-zero
        // synthesis state and may take a few bytes more.)
        for (k, &s) in floor_sizes.iter().enumerate() {
            let max = if k == 0 { 40 } else { 30 };
            assert!((6..=max).contains(&s), "floor-raised size {s}");
        }
    }

    /// An election whose every ordinary attempt fails (the packet
    /// writer refusing a frame beyond the §3.2.1 limit) falls back to
    /// the floor encoding instead of returning the error, with or
    /// without a hard ceiling.
    #[test]
    fn election_without_any_product_adopts_the_floor() {
        for hard in [false, true] {
            let (state, size) = elect_by_size(&0u32, 2.0, 1277, hard, |s: &mut u32, q: f64| {
                if q > 0.0 {
                    return Err(Error::MalformedPacket);
                }
                *s = 7;
                Ok((40usize, 40usize, false))
            })
            .expect("floor encoding adopted");
            assert_eq!((state, size), (7, 40), "hard = {hard}");
        }
        // The floor failing too is still an error.
        let none = elect_by_size(&0u32, 2.0, 100, false, |_: &mut u32, _: f64| {
            Err::<(usize, usize, bool), _>(Error::MalformedPacket)
        });
        assert!(none.is_err());
    }

    /// SILK-layer rate control (stereo): elected sizes track the
    /// target and the stereo image survives the decode.
    #[test]
    fn elected_sizes_track_target_stereo() {
        let bw = Bandwidth::Wb;
        let target = 80usize;
        let mut enc = SilkEncoderStereo::new(bw).unwrap();
        let flen = enc.frame_samples();
        let r#gen = |i: usize| -> (f32, f32) {
            let s = mixed_sig(i, 16_000.0);
            (s, 0.4 * s)
        };
        let mut dec = OpusDecoder::new();
        let mut sizes = Vec::new();
        let mut l48 = Vec::new();
        let mut r48 = Vec::new();
        for pkt_idx in 0..20 {
            let mut left = Vec::with_capacity(flen);
            let mut right = Vec::with_capacity(flen);
            for i in 0..flen {
                let (l, r) = r#gen(pkt_idx * flen + i);
                left.push(l);
                right.push(r);
            }
            let next = r#gen((pkt_idx + 1) * flen);
            let out = enc
                .encode_packet_elected(&left, &right, Some(next), target)
                .unwrap();
            assert!(
                out.packet.len() <= target + target / 12 + 1,
                "packet {} far over the election",
                out.packet.len()
            );
            sizes.push(out.packet.len());
            let audio = dec.decode_packet(&out.packet).unwrap();
            assert_eq!(audio.channels, 2);
            for pair in audio.pcm.as_chunks::<2>().0 {
                l48.push(pair[0] as f64 / 32768.0);
                r48.push(pair[1] as f64 / 32768.0);
            }
        }
        let steady = &sizes[3..];
        let avg = steady.iter().sum::<usize>() as f64 / steady.len() as f64;
        assert!(
            avg >= 0.70 * target as f64 && avg <= 1.02 * target as f64,
            "stereo avg size {avg:.1} off target {target}"
        );
        // Both channels carry the tone, and the L > R panning holds.
        let lt = &l48[l48.len() / 3..];
        let rt = &r48[r48.len() / 3..];
        let (la, lproj) = sine_projection(lt, 400.0, 48_000.0);
        let (ra, rproj) = sine_projection(rt, 400.0, 48_000.0);
        assert!(
            lproj > 3.0 && rproj > 1.5,
            "projections {lproj:.1}/{rproj:.1}"
        );
        assert!(la > ra, "panning lost: L {la:.4} vs R {ra:.4}");
    }

    /// The per-frame §4.2.3 VAD flags come from the signal: a 60 ms
    /// packet whose middle 20 ms interval is silent must code that
    /// frame INACTIVE (VAD bit clear) while the flanking tone frames
    /// stay active — verified by decoding the packet's §4.2.3 header
    /// bits directly.
    #[test]
    fn silent_interval_codes_inactive_vad_flag() {
        use crate::range_decoder::RangeDecoder;
        use crate::silk_header::SilkHeaderBits;

        let bw = Bandwidth::Nb;
        let mut enc = SilkEncoderMono::with_packet_duration(bw, 600).unwrap();
        let flen20 = 160usize;
        let mut pcm = vec![0.0f32; 3 * flen20];
        for (k, slot) in pcm.iter_mut().enumerate() {
            if k / flen20 != 1 {
                *slot = 0.3 * ((k as f32) * 0.5).sin();
            }
        }
        let out = enc.encode_packet(&pcm).unwrap();

        // Parse the packet: TOC byte + one code-0 frame; the §4.2.3
        // header VAD bits are the first symbols of the SILK payload.
        let body = &out.packet[1..];
        let mut rd = RangeDecoder::new(body);
        let header = SilkHeaderBits::decode(&mut rd, 3, false).unwrap();
        assert!(header.mid_vad(0), "tone interval 0 must be active");
        assert!(!header.mid_vad(1), "silent interval 1 must be inactive");
        assert!(header.mid_vad(2), "tone interval 2 must be active");

        // And the packet still decodes to real PCM.
        let mut dec = OpusDecoder::new();
        let audio = dec.decode_packet(&out.packet).unwrap();
        assert_eq!(audio.pcm.len(), 2880);
    }

    /// Loud → silence → loud transitions: the cross-packet §4.2.7.4
    /// gain-clamp floor must keep every packet decodable with no
    /// encoder/decoder divergence blowup afterwards.
    #[test]
    fn gain_transitions_stay_stream_consistent() {
        let bw = Bandwidth::Mb;
        let mut enc = SilkEncoderMono::new(bw).unwrap();
        let flen = enc.frame_samples();
        let fs = 12_000.0f64;

        let mut dec = OpusDecoder::new();
        let mut last_snr = 0.0f64;
        for pkt_idx in 0..12 {
            let amp = match pkt_idx % 4 {
                0 | 1 => 0.4f64,
                2 => 0.0,
                _ => 0.4,
            };
            let pcm: Vec<f32> = (0..flen)
                .map(|i| {
                    let t = (pkt_idx * flen + i) as f64 / fs;
                    (amp * (core::f64::consts::TAU * 300.0 * t).sin()) as f32
                })
                .collect();
            let out = enc.encode_packet(&pcm).unwrap();
            dec.decode_packet(&out.packet).unwrap();
            if pkt_idx == 11 {
                last_snr = snr_db(&pcm, &out.reconstructed);
            }
        }
        assert!(
            last_snr > 8.0,
            "post-transition tracking degraded: {last_snr:.1} dB"
        );
    }

    /// Stereo end-to-end: an amplitude-panned 350 Hz sine (L = 2R)
    /// through SilkEncoderStereo decodes on the real OpusDecoder to a
    /// stereo 48 kHz signal that is that tone on both channels with
    /// the panning preserved.
    #[test]
    fn stereo_panned_sine_roundtrips_through_real_decoder() {
        let bw = Bandwidth::Wb;
        let mut enc = SilkEncoderStereo::new(bw).unwrap();
        let flen = enc.frame_samples();
        let fs = 16_000.0f64;
        let f = 350.0f64;

        let r#gen = |i: usize| -> (f32, f32) {
            let t = i as f64 / fs;
            let s = (core::f64::consts::TAU * f * t).sin();
            ((0.4 * s) as f32, (0.2 * s) as f32)
        };

        let mut dec = OpusDecoder::new();
        let mut l48: Vec<f64> = Vec::new();
        let mut r48: Vec<f64> = Vec::new();
        for pkt_idx in 0..12 {
            let mut left = Vec::with_capacity(flen);
            let mut right = Vec::with_capacity(flen);
            for i in 0..flen {
                let (l, r) = r#gen(pkt_idx * flen + i);
                left.push(l);
                right.push(r);
            }
            let next = r#gen((pkt_idx + 1) * flen);
            let out = enc.encode_packet(&left, &right, Some(next)).unwrap();
            let audio = dec.decode_packet(&out.packet).unwrap();
            assert_eq!(audio.channels, 2);
            for ch in audio.pcm.as_chunks::<2>().0 {
                l48.push(ch[0] as f64 / 32768.0);
                r48.push(ch[1] as f64 / 32768.0);
            }
        }

        let tail_l = &l48[l48.len() / 3..];
        let tail_r = &r48[r48.len() / 3..];
        let (amp_l, proj_l) = sine_projection(tail_l, f, 48_000.0);
        let (amp_r, proj_r) = sine_projection(tail_r, f, 48_000.0);
        assert!(proj_l > 8.0, "left projection SNR: {proj_l:.1} dB");
        assert!(proj_r > 8.0, "right projection SNR: {proj_r:.1} dB");
        // Panning preserved: L ≈ 2R within 25%.
        let ratio = amp_l / amp_r.max(1e-9);
        assert!(
            (ratio - 2.0).abs() < 0.5,
            "panning ratio {ratio:.2} (amps {amp_l:.3}/{amp_r:.3})"
        );
    }

    /// LBRR from PCM (mono): with FEC on, every packet after the first
    /// carries the previous packet's re-encode; dropping a packet and
    /// recovering it via `decode_packet_fec` on the NEXT packet yields
    /// real (tone-tracking) audio, and the stream continues cleanly.
    #[test]
    fn mono_fec_recovers_lost_packet() {
        use crate::decoder::FecDecodeStatus;
        use crate::range_decoder::RangeDecoder;
        use crate::silk_header::SilkHeaderBits;

        let bw = Bandwidth::Wb;
        let mut enc = SilkEncoderMono::new(bw).unwrap();
        enc.set_fec(true);
        let flen = enc.frame_samples();
        let fs = 16_000.0f64;
        let f = 400.0f64;

        let mut packets = Vec::new();
        for pkt_idx in 0..8 {
            let pcm: Vec<f32> = (0..flen)
                .map(|i| {
                    let t = (pkt_idx * flen + i) as f64 / fs;
                    (0.3 * (core::f64::consts::TAU * f * t).sin()) as f32
                })
                .collect();
            packets.push(enc.encode_packet(&pcm).unwrap().packet);
        }

        // Every packet after the first must carry the §4.2.4 LBRR flag.
        for (idx, pkt) in packets.iter().enumerate() {
            let mut rd = RangeDecoder::new(&pkt[1..]);
            let header = SilkHeaderBits::decode(&mut rd, 1, false).unwrap();
            assert_eq!(
                header.mid_has_lbrr(0),
                idx > 0,
                "packet {idx} LBRR flag wrong"
            );
        }

        // Lose packet 3; recover it from packet 4's LBRR.
        let mut dec = OpusDecoder::new();
        let mut out48: Vec<f64> = Vec::new();
        for idx in 0..8 {
            if idx == 3 {
                continue;
            }
            if idx == 4 {
                let rec = dec.decode_packet_fec(&packets[4]).unwrap();
                assert_eq!(rec.status, FecDecodeStatus::Recovered);
                assert_eq!(rec.pcm.len(), 960);
                // The recovered interval must be real signal, not the
                // silence fallback.
                assert!(rms(&rec.pcm) > 500.0, "recovered rms {}", rms(&rec.pcm));
                out48.extend(rec.pcm.iter().map(|&v| v as f64 / 32768.0));
            }
            let audio = dec.decode_packet(&packets[idx]).unwrap();
            out48.extend(audio.pcm.iter().map(|&v| v as f64 / 32768.0));
        }
        // The whole healed stream is still the 400 Hz tone.
        let tail = &out48[out48.len() / 3..];
        let (_, proj) = sine_projection(tail, f, 48_000.0);
        assert!(proj > 8.0, "healed-stream projection SNR: {proj:.1} dB");
    }

    /// LBRR from PCM (stereo, 40 ms packets): the redundant copy spans
    /// both channels and every interval; recovery succeeds on the real
    /// decoder.
    #[test]
    fn stereo_fec_recovers_lost_packet() {
        use crate::decoder::FecDecodeStatus;

        let bw = Bandwidth::Nb;
        let mut enc = SilkEncoderStereo::with_packet_duration(bw, 400).unwrap();
        enc.set_fec(true);
        let flen = enc.frame_samples();
        let fs = 8_000.0f64;
        let f = 300.0f64;

        let r#gen = |i: usize| -> (f32, f32) {
            let t = i as f64 / fs;
            let s = (core::f64::consts::TAU * f * t).sin();
            ((0.4 * s) as f32, (0.2 * s) as f32)
        };
        let mut packets = Vec::new();
        for pkt_idx in 0..6 {
            let mut left = Vec::with_capacity(flen);
            let mut right = Vec::with_capacity(flen);
            for i in 0..flen {
                let (l, r) = r#gen(pkt_idx * flen + i);
                left.push(l);
                right.push(r);
            }
            let next = r#gen((pkt_idx + 1) * flen);
            packets.push(enc.encode_packet(&left, &right, Some(next)).unwrap().packet);
        }

        let mut dec = OpusDecoder::new();
        for idx in 0..6 {
            if idx == 2 {
                continue; // lost
            }
            if idx == 3 {
                let rec = dec.decode_packet_fec(&packets[3]).unwrap();
                assert_eq!(rec.status, FecDecodeStatus::Recovered);
                assert_eq!(rec.channels, 2);
                assert_eq!(rec.pcm.len(), 2 * 1920);
                assert!(rms(&rec.pcm) > 300.0, "recovered rms {}", rms(&rec.pcm));
            }
            let audio = dec.decode_packet(&packets[idx]).unwrap();
            assert_eq!(audio.channels, 2);
        }
    }

    /// CBR shaping: every packet lands at exactly the target size and
    /// decodes to the same PCM as the unpadded VBR stream.
    #[test]
    fn cbr_packets_have_exact_size_and_identical_decode() {
        let bw = Bandwidth::Nb;
        let mut enc_vbr = SilkEncoderMono::new(bw).unwrap();
        let mut enc_cbr = SilkEncoderMono::new(bw).unwrap();
        let flen = enc_vbr.frame_samples();
        let target = 400usize;

        let mut dec_vbr = OpusDecoder::new();
        let mut dec_cbr = OpusDecoder::new();
        for pkt_idx in 0..5 {
            let pcm: Vec<f32> = (0..flen)
                .map(|i| {
                    let t = (pkt_idx * flen + i) as f64 / 8_000.0;
                    (0.3 * (core::f64::consts::TAU * 250.0 * t).sin()) as f32
                })
                .collect();
            let v = enc_vbr.encode_packet(&pcm).unwrap();
            let c = enc_cbr.encode_packet_cbr(&pcm, target).unwrap();
            assert_eq!(c.packet.len(), target, "packet {pkt_idx}");
            assert!(v.packet.len() < target, "target must leave headroom");
            let out_v = dec_vbr.decode_packet(&v.packet).unwrap();
            let out_c = dec_cbr.decode_packet(&c.packet).unwrap();
            assert_eq!(out_v.pcm, out_c.pcm, "packet {pkt_idx}");
        }

        // A target below the compressed size is rejected.
        let pcm: Vec<f32> = (0..flen).map(|i| 0.4 * (i as f32 * 0.7).sin()).collect();
        assert!(enc_cbr.encode_packet_cbr(&pcm, 4).is_err());
    }

    /// FEC off ⇒ byte-identical to the FEC-on encoder's FIRST packet
    /// (which has no previous packet to protect), and no LBRR flag on
    /// later packets.
    #[test]
    fn fec_off_packets_carry_no_lbrr() {
        use crate::range_decoder::RangeDecoder;
        use crate::silk_header::SilkHeaderBits;

        let bw = Bandwidth::Nb;
        let mut enc_plain = SilkEncoderMono::new(bw).unwrap();
        let mut enc_fec = SilkEncoderMono::new(bw).unwrap();
        enc_fec.set_fec(true);
        let flen = enc_plain.frame_samples();
        let pcm: Vec<f32> = (0..flen).map(|i| 0.2 * (i as f32 * 0.3).sin()).collect();

        let p_plain = enc_plain.encode_packet(&pcm).unwrap().packet;
        let p_fec = enc_fec.encode_packet(&pcm).unwrap().packet;
        assert_eq!(p_plain, p_fec, "first FEC packet has nothing to protect");

        let p2 = enc_plain.encode_packet(&pcm).unwrap().packet;
        let mut rd = RangeDecoder::new(&p2[1..]);
        let header = SilkHeaderBits::decode(&mut rd, 1, false).unwrap();
        assert!(!header.mid_has_lbrr(0));
    }

    /// Stereo 40 ms multi-frame packets: two §4.2.2 intervals per
    /// packet, each with its own §4.2.7.1 weights and §4.2.7.2
    /// decision, decoding on the real streaming decoder with panning
    /// preserved.
    #[test]
    fn stereo_40ms_multiframe_roundtrips() {
        let bw = Bandwidth::Wb;
        let mut enc = SilkEncoderStereo::with_packet_duration(bw, 400).unwrap();
        let flen = enc.frame_samples();
        assert_eq!(flen, 640); // 40 ms at 16 kHz, per channel
        let fs = 16_000.0f64;
        let f = 350.0f64;

        let r#gen = |i: usize| -> (f32, f32) {
            let t = i as f64 / fs;
            let s = (core::f64::consts::TAU * f * t).sin();
            ((0.4 * s) as f32, (0.2 * s) as f32)
        };

        let mut dec = OpusDecoder::new();
        let mut l48: Vec<f64> = Vec::new();
        let mut r48: Vec<f64> = Vec::new();
        for pkt_idx in 0..6 {
            let mut left = Vec::with_capacity(flen);
            let mut right = Vec::with_capacity(flen);
            for i in 0..flen {
                let (l, r) = r#gen(pkt_idx * flen + i);
                left.push(l);
                right.push(r);
            }
            let next = r#gen((pkt_idx + 1) * flen);
            let out = enc.encode_packet(&left, &right, Some(next)).unwrap();
            let audio = dec.decode_packet(&out.packet).unwrap();
            assert_eq!(audio.channels, 2);
            // §3.1: 40 ms stereo = 1920 samples per channel at 48 kHz.
            assert_eq!(audio.pcm.len(), 2 * 1920);
            for ch in audio.pcm.as_chunks::<2>().0 {
                l48.push(ch[0] as f64 / 32768.0);
                r48.push(ch[1] as f64 / 32768.0);
            }
        }

        let tail_l = &l48[l48.len() / 3..];
        let tail_r = &r48[r48.len() / 3..];
        let (amp_l, proj_l) = sine_projection(tail_l, f, 48_000.0);
        let (amp_r, proj_r) = sine_projection(tail_r, f, 48_000.0);
        assert!(proj_l > 8.0, "left projection SNR: {proj_l:.1} dB");
        assert!(proj_r > 8.0, "right projection SNR: {proj_r:.1} dB");
        let ratio = amp_l / amp_r.max(1e-9);
        assert!(
            (ratio - 2.0).abs() < 0.5,
            "panning ratio {ratio:.2} (amps {amp_l:.3}/{amp_r:.3})"
        );
    }

    /// Stereo 60 ms packets whose side channel dies mid-packet: the
    /// per-interval §4.2.7.2 decision must mix coded-side and mid-only
    /// intervals inside ONE packet and still decode.
    #[test]
    fn stereo_60ms_mixed_midonly_intervals_decode() {
        let bw = Bandwidth::Nb;
        let mut enc = SilkEncoderStereo::with_packet_duration(bw, 600).unwrap();
        let flen = enc.frame_samples();
        let flen20 = flen / 3;

        let mut dec = OpusDecoder::new();
        for pkt_idx in 0..3 {
            let mut left = Vec::with_capacity(flen);
            let mut right = Vec::with_capacity(flen);
            for i in 0..flen {
                let s = 0.3 * (((pkt_idx * flen + i) as f32) * 0.4).sin();
                // Interval 1 of each packet: identical channels (zero
                // side); intervals 0 and 2: panned (live side).
                if i / flen20 == 1 {
                    left.push(s);
                    right.push(s);
                } else {
                    left.push(s);
                    right.push(0.5 * s);
                }
            }
            let out = enc.encode_packet(&left, &right, None).unwrap();
            let audio = dec.decode_packet(&out.packet).unwrap();
            assert_eq!(audio.channels, 2);
            assert_eq!(audio.pcm.len(), 2 * 2880);
        }
    }

    /// Identical L and R (zero side signal): the encoder must take the
    /// §4.2.7.2 mid-only path and still decode to both channels.
    #[test]
    fn stereo_identical_channels_use_mid_only() {
        let bw = Bandwidth::Nb;
        let mut enc = SilkEncoderStereo::new(bw).unwrap();
        let flen = enc.frame_samples();

        let mut dec = OpusDecoder::new();
        for pkt_idx in 0..4 {
            let pcm: Vec<f32> = (0..flen)
                .map(|i| 0.3 * (((pkt_idx * flen + i) as f32) * 0.2).sin())
                .collect();
            let out = enc.encode_packet(&pcm, &pcm, None).unwrap();
            let audio = dec.decode_packet(&out.packet).unwrap();
            assert_eq!(audio.channels, 2);
        }
    }

    #[test]
    fn rejects_bad_input() {
        assert!(SilkEncoderMono::new(Bandwidth::Swb).is_err());
        assert!(SilkEncoderStereo::new(Bandwidth::Fb).is_err());
        let mut enc = SilkEncoderMono::new(Bandwidth::Wb).unwrap();
        assert!(enc.encode_packet(&[0.0; 100]).is_err());
        let mut senc = SilkEncoderStereo::new(Bandwidth::Wb).unwrap();
        assert!(senc.encode_packet(&[0.0; 100], &[0.0; 100], None).is_err());
    }

    /// reset() returns the encoder to a decoder-reset-compatible
    /// state: a fresh decoder accepts the first packet after reset.
    #[test]
    fn reset_realigns_with_fresh_decoder() {
        let bw = Bandwidth::Nb;
        let mut enc = SilkEncoderMono::new(bw).unwrap();
        let flen = enc.frame_samples();
        let pcm: Vec<f32> = (0..flen).map(|i| 0.2 * (i as f32 * 0.3).sin()).collect();
        for _ in 0..3 {
            enc.encode_packet(&pcm).unwrap();
        }
        enc.reset();
        let out = enc.encode_packet(&pcm).unwrap();
        let mut dec = OpusDecoder::new();
        assert!(dec.decode_packet(&out.packet).is_ok());
    }

    /// A peaky, slowly moving test spectrum (a 160 Hz harmonic series
    /// under a sweeping resonance, plus a little of [`mixed_sig`]) on
    /// which the noise-shaping chirp spread measurably colours the
    /// coding noise.
    fn shaped_sig(i: usize, rate_hz: f64) -> f32 {
        let t = i as f64 / rate_hz;
        let centre = 600.0 + 1_800.0 * (0.5 - 0.5 * (core::f64::consts::TAU * 0.4 * t).cos());
        let mut x = 0.0;
        for h in 1..=30 {
            let f = 160.0 * h as f64;
            let d = (f - centre) / 350.0;
            x += 0.12 * (-d * d).exp() * (core::f64::consts::TAU * f * t + h as f64).sin();
        }
        (x + 0.05 * f64::from(mixed_sig(i, rate_hz))) as f32
    }

    /// The noise-shaping chirp spread is the §5.2.3.3 one up to the
    /// lower knee (and for an unknown rate), none from the upper knee
    /// on, and moves continuously and monotonically in between.
    #[test]
    fn shaping_spread_curve() {
        assert_eq!(shaping_spread(0.0), 1.0);
        assert_eq!(shaping_spread(SHAPING_SPREAD_FULL_BPS), 1.0);
        assert_eq!(shaping_spread(SHAPING_SPREAD_NONE_BPS), 0.0);
        assert_eq!(shaping_spread(200_000.0), 0.0);
        let mut prev = shaping_spread(0.0);
        let mut bps = 0.0;
        while bps <= 80_000.0 {
            let s = shaping_spread(bps);
            assert!(s <= prev, "spread rises at {bps} b/s");
            assert!(prev - s < 0.01, "spread jumps at {bps} b/s: {prev} -> {s}");
            prev = s;
            bps += 100.0;
        }
    }

    /// Code `frames` WB frames of [`shaped_sig`] with a rate-controlled
    /// analyzer at pulse target `q`, its shaping rate fed `rate_bps`
    /// per frame (`None` = never fed). Returns the frames and the
    /// reconstruction SNR (dB) past the first five frames.
    fn shaped_run(rate_bps: Option<f64>, q: f64, frames: usize) -> (Vec<AnalyzedFrame>, f64) {
        let mut an = ChannelAnalyzer::new(Bandwidth::Wb).unwrap();
        an.set_pulse_target(q);
        let mut out = Vec::new();
        let (mut sig, mut err) = (0.0f64, 0.0f64);
        for f in 0..frames {
            if let Some(r) = rate_bps {
                an.note_shaping_rate(r, 0.02);
            }
            // The NLSF rate weight sees the same rate either way: only
            // the chirps are under test.
            an.envelope_rate_bps = 16_000.0;
            let pcm: Vec<f32> = (0..320)
                .map(|i| shaped_sig(f * 320 + i, 16_000.0))
                .collect();
            let a = an.analyze_frame(&pcm).unwrap();
            if f >= 5 {
                for (&x, &y) in pcm.iter().zip(&a.reconstructed) {
                    sig += f64::from(x) * f64::from(x);
                    err += f64::from(x - y) * f64::from(x - y);
                }
            }
            out.push(a);
        }
        (out, 10.0 * (sig / err.max(1e-30)).log10())
    }

    /// Low rates keep the §5.2.3.3 chirps EXACTLY: an analyzer told it
    /// runs at or below [`SHAPING_SPREAD_FULL_BPS`] per channel codes
    /// bit-identical symbols to one never told any rate (the encoder
    /// before the rate-dependent spread), at every pulse target.
    #[test]
    fn low_rate_shaping_is_exactly_rfc() {
        for q in [0.5, 2.0, 6.0] {
            let (rfc, _) = shaped_run(None, q, 12);
            for rate in [8_000.0, 16_000.0, 24_000.0, SHAPING_SPREAD_FULL_BPS] {
                let (low, _) = shaped_run(Some(rate), q, 12);
                assert!(
                    low == rfc,
                    "q {q}, {rate} b/s: symbols differ from the RFC chirps"
                );
            }
        }
    }

    /// High rates drop the spread: the signal path through the
    /// shaping filters turns flat and the waveform SNR of the
    /// reconstruction rises well above the §5.2.3.3 pair's.
    #[test]
    fn high_rate_shaping_raises_snr() {
        let (_, rfc) = shaped_run(None, 6.0, 30);
        let (_, mid) = shaped_run(Some(44_000.0), 6.0, 30);
        let (_, high) = shaped_run(Some(96_000.0), 6.0, 30);
        eprintln!("SNR rfc {rfc:.2} mid {mid:.2} high {high:.2}");
        assert!(
            high > rfc + 3.0,
            "no SNR gain: rfc {rfc:.2} dB, high {high:.2} dB"
        );
        assert!(
            mid > rfc,
            "half spread lost SNR: rfc {rfc:.2} dB, mid {mid:.2} dB"
        );
    }
}
