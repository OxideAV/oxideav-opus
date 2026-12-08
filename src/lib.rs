//! # oxideav-opus
//!
//! Pure-Rust Opus decoder and encoder (SILK, CELT and Hybrid modes) for
//! the [oxideav](https://github.com/OxideAV) framework, written from
//! RFC 6716, RFC 8251, RFC 7587, RFC 7845 and RFC 8486.
//!
//! ## Entry points
//!
//! * [`OpusDecoder`] — one Opus stream, packet → interleaved PCM at 48 kHz
//!   or any RFC 6716 §4.2.9 output rate, with in-band FEC
//!   ([`OpusDecoder::decode_packet_fec`]), loss concealment
//!   ([`OpusDecoder::conceal_loss`]) and DTX.
//! * [`MultistreamDecoder`] — RFC 7845 multichannel streams, configured from
//!   an [`OpusHead`].
//! * [`OpusEncoder`] — 48 kHz PCM → packets in every mode, with bitrate,
//!   bandwidth, frame size, VBR / constrained VBR / CBR, FEC, DTX and
//!   complexity controls.
//! * `register`, `make_decoder`, `make_encoder` and the `registry`
//!   module — the `oxideav-core` codec registry integration (feature
//!   `registry`).
//! * Packet-level tools: [`OpusTocByte`], [`OpusPacket`],
//!   [`parse_self_delimited`], [`compose_packet`] and friends.
//!
//! ```
//! use oxideav_opus::{Application, OpusDecoder, OpusEncoder};
//!
//! let mut enc = OpusEncoder::new(1, Application::Audio, 64_000)?;
//! let mut dec = OpusDecoder::new();
//! let frame = [0i16; 960]; // 20 ms of mono audio at 48 kHz
//! let packet = enc.encode_frame(&frame)?;
//! let audio = dec.decode_packet(&packet)?;
//! assert_eq!(audio.pcm.len(), 960);
//! # Ok::<(), oxideav_opus::Error>(())
//! ```
//!
//! ## Stability
//!
//! The public API is everything documented here. Modules marked
//! `#[doc(hidden)]` (the individual `celt_*` / `silk_*` stages and their
//! root re-exports) are visible only for this crate's tests, fuzzers and
//! benchmarks and may change in any release.
//!
//! Allowed to grow without a breaking change:
//!
//! * the error enums [`Error`] and [`OpusHeadError`], [`Application`],
//!   [`FrameDecodeStatus`] and [`FecDecodeStatus`] (`#[non_exhaustive]`);
//! * the result and record structs [`DecodedAudio`], [`FecRecovered`],
//!   [`FrameOutcome`], [`MultistreamAudio`], [`MultistreamAudioF32`],
//!   [`OpusFrameRouting`], [`OpusTocByte`], [`OpusHead`],
//!   [`ChannelMappingTable`], [`StreamPacket`], [`SelfDelimitedParse`],
//!   [`DecodedAudioF32`], [`OpusTags`], [`DemixingMatrix`], `OpusEncoderOptions` and `OpusDecoderOptions`
//!   (`#[non_exhaustive]`: build them through their constructors);
//! * [`OpusTagsError`] and [`SpeakerPosition`] (`#[non_exhaustive]`);
//! * methods on every type.
//!
//! Fixed on purpose: [`Mode`], [`Bandwidth`], [`ChannelMapping`],
//! [`FrameCountCode`], [`OperatingMode`] and [`SilkBandwidth`] are
//! exhaustive, because their variants are fixed by the RFC 6716
//! bitstream fields. Every public type is `Send + Sync`;
//! `tests/api.rs` pins this and the promised derives.
//!
//! ## Features
//!
//! * `registry` (default) — the `oxideav-core` framework integration:
//!   `register`, `make_decoder` / `make_encoder`, the `registry` module
//!   and the `oxideav_core` re-export. Turn it off
//!   (`default-features = false`) to use the codec on its own: the
//!   decoder, encoder and packet API above do not depend on
//!   `oxideav-core`, and without this feature the crate has no
//!   dependencies at all.
//!
//! With `registry` on, `oxideav-core` is a public dependency
//! (re-exported as `oxideav_opus::oxideav_core`): its types appear in
//! `register`, `make_decoder`, `make_encoder` and the registry types, so
//! an incompatible `oxideav-core` upgrade is a breaking release of this
//! crate.

#![warn(missing_debug_implementations)]

#[cfg(feature = "registry")]
use oxideav_core::RuntimeContext;

/// The `oxideav-core` version this crate's public signatures use
/// (`CodecParameters`, `RuntimeContext`, the `Decoder` / `Encoder`
/// traits), re-exported so callers can name the exact same types.
/// Only with the default-on `registry` feature.
#[cfg(feature = "registry")]
pub use oxideav_core;

/// Crate-local error type.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The caller passed a zero-length packet. RFC 6716 §3.1 requires
    /// every well-formed Opus packet to contain at least one byte (R1).
    EmptyPacket,
    /// The packet violates one of the §3.2 frame-packing
    /// requirements (R2..R7). Examples: a code-1 packet with an odd
    /// payload length; a code-2 packet whose declared first-frame
    /// length runs off the end of the buffer; a code-3 packet with
    /// `M = 0` or whose CBR per-frame size is not an integer divisor
    /// of the remaining payload.
    MalformedPacket,
    /// A feature outside the implemented surface was requested
    /// (retained for the few remaining unimplemented entry points).
    NotImplemented,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::EmptyPacket => write!(
                f,
                "oxideav-opus: packet is empty; RFC 6716 §3.1 R1 requires at least one byte"
            ),
            Error::MalformedPacket => write!(
                f,
                "oxideav-opus: packet violates an RFC 6716 §3.2 frame-packing requirement"
            ),
            Error::NotImplemented => write!(f, "oxideav-opus: this operation is not implemented"),
        }
    }
}

impl std::error::Error for Error {}

// Stable public surface: `Error`, the registry entry point (`register`),
// and the packet/container-level modules: [`decoder`] (`OpusDecoder` +
// frame/FEC/PLC outcome types), [`toc`], [`frames`], [`framing`],
// [`framing_self_delim`], [`packet_compose`], [`multistream`], and
// [`opus_head`]. Every other module is SILK/CELT stage plumbing (range
// coder, band shapes, PVQ, resampler internals, transition machinery)
// that is `pub` only so the integration-test and fuzz targets can reach
// it; those modules are `#[doc(hidden)]` and NOT part of the stable API
// surface for semver purposes.
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_alloc_encode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_alloc_search;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_alloc_trim;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_analysis;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_band_boost;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_band_decode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_band_encode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_band_layout;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_band_shape;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_band_thresh;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_cache_caps50;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_coarse_energy;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_deemphasis;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_denormalise;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_e_prob_model;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_energy_encode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_fine_energy;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_frame_decode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_frame_encode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_frame_prefix;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_header;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_imdct;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_laplace;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_log2_frac_table;
mod celt_loss;
mod celt_mdct_fast;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_mdct_synthesis;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_mdct_window;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_overlap_add;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_packet_encode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_post_filter;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_prefilter;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_pulse_cache;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_pvq_decode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_pvq_encode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_pvq_v;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_rate_alloc;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_redundancy;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_reservations;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_spreading;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_static_alloc;
mod celt_synth_f32;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_synthesis;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_tf_adjust;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_tf_analysis;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_tf_decode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_tf_hadamard;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_transitions;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod celt_trim_offsets;
pub mod decoder;
pub mod frames;
pub mod framing;
pub mod framing_self_delim;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod hybrid_packet_encode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod input_upsampler;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod mode_transition_reset;
pub mod multistream;
pub mod opus_encoder;
pub mod opus_head;
pub mod packet_compose;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod pcm_sample;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod plc;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod range_decoder;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod range_encoder;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod redundancy_decode_params;
#[cfg(feature = "registry")]
pub mod registry;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod signal_analysis;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_decode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_decode_core;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_encoder;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_excitation;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_excitation_quantize;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_frame;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_gains;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_header;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_lcg_seed;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_log2lin;
mod silk_loss;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_lpc_analysis;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_lpc_synth;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_lpc_to_nlsf;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_lsf_interp;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_lsf_recon;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_lsf_stabilize;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_lsf_stage2;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_lsf_to_lpc;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_ltp;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_ltp_analysis;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_ltp_synth;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_nlsf_quantize;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_nsq_del_dec;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_packet_encode;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_pitch;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_resampler;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_stereo;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod silk_synthesis;
mod soft_clip;
pub mod toc;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub mod vbr;

#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_alloc_search::{
    AllocSearchError, AllocSearchOutcome, Q_FP_MAX, QFpComponents, STATIC_ALLOC_INTERP_RIGHT_SHIFT,
    per_band_eighth_bits_at_q_fp, q_fp_from_components, q_fp_to_components, search_q_fp,
    total_eighth_bits_at_q_fp,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_alloc_trim::{
    ALLOC_TRIM_DEFAULT, ALLOC_TRIM_FTB, ALLOC_TRIM_ICDF, ALLOC_TRIM_MAX, ALLOC_TRIM_MIN,
    ALLOC_TRIM_PDF, ALLOC_TRIM_PDF_DENOMINATOR, ALLOC_TRIM_PDF_LEN,
    ALLOC_TRIM_SIGNAL_COST_EIGHTH_BITS, AllocTrimError, EIGHTH_BITS_PER_BYTE, alloc_trim_icdf,
    alloc_trim_is_signalled, alloc_trim_pdf, decode_alloc_trim, frame_eighth_bits,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_band_boost::{
    BAND_BOOST_QUANTA_CEIL_MULT, BAND_BOOST_QUANTA_FLOOR_EIGHTH_BITS, BandBoost, BandBoostError,
    BandBoostOutcome, DYNALLOC_LOGP_INIT, DYNALLOC_LOGP_MIN, DYNALLOC_LOOP_LOGP_AFTER_FIRST,
    band_boost_quanta, decode_band_boosts,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_band_layout::{
    CELT_MAX_BINS_PER_BAND, CELT_NUM_BANDS, CeltFrameSize, HYBRID_FIRST_CODED_BAND,
    celt_band_at_hz, celt_band_bins_per_channel, celt_band_start_hz, celt_band_stop_hz,
    celt_end_coded_band, celt_first_coded_band, celt_total_bins_per_channel,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_band_thresh::{
    BAND_THRESH_BINS_DIVISOR, BAND_THRESH_BINS_MULTIPLIER, BAND_THRESH_MONO_CHANNELS,
    BAND_THRESH_PER_CHANNEL_EIGHTH_BITS, BAND_THRESH_STEREO_CHANNELS, BandThreshError,
    band_min_thresh, band_min_thresh_vec, compute_band_min_thresh, standard_band_window,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_cache_caps50::{
    CACHE_CAPS50, CACHE_CAPS50_LM_COUNT, CACHE_CAPS50_STEREO_COUNT, CACHE_CAPS50_STEREO_MONO,
    CACHE_CAPS50_STEREO_STEREO, CACHE_CAPS50_TOTAL_BYTES, CacheCaps50Error, CacheCapsStereo,
    INIT_CAPS_BIAS, INIT_CAPS_DIVISOR, INIT_CAPS_MAX_CHANNELS, cache_caps_offset, cache_caps_row,
    cache_caps_value, cap_for_band_bits, init_caps,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_deemphasis::{DEEMPHASIS_ALPHA_P, DeemphasisError, DeemphasisFilter};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_denormalise::{
    DenormaliseError, denormalise_band, denormalise_bands, denormalise_gain,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_e_prob_model::{
    E_PROB_MODEL, E_PROB_MODEL_BYTES_PER_BAND, E_PROB_MODEL_BYTES_PER_ROW, E_PROB_MODEL_LM_COUNT,
    E_PROB_MODEL_MODE_COUNT, E_PROB_MODEL_MODE_INTER, E_PROB_MODEL_MODE_INTRA,
    E_PROB_MODEL_TOTAL_BYTES, EProbModelError, EProbPair, EnergyPredCoef, EnergyPredictionMode,
    INTER_PRED_ALPHA_Q15, INTER_PRED_BETA_Q15, INTRA_PRED_ALPHA_Q15, INTRA_PRED_BETA_Q15, Q15_ONE,
    e_prob_pair, e_prob_row, energy_pred_coef,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_frame_prefix::{CeltFramePrefix, CeltPostFilterParams, decode_celt_frame_prefix};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_header::{CeltHeaderPrefix, CeltPostFilter};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_laplace::{
    LAPLACE_DECAY_UNIT, LAPLACE_LOG_MINP, LAPLACE_MINP, LAPLACE_NMIN, LAPLACE_TOTAL,
    ec_laplace_decode,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_log2_frac_table::{
    LOG2_FRAC_TABLE, LOG2_FRAC_TABLE_LEN, Log2FracError, Q3_BITS_PER_WHOLE_BIT, log2_frac,
    log2_frac_row,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_mdct_window::{
    BASIC_WINDOW_LEN, CELT_OVERLAP_48K, MdctWindowError, basic_window, celt_overlap_window,
    mdct_window, window_tap,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_overlap_add::{OverlapAddError, WeightedOverlapAdd, apply_synthesis_window};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_pulse_cache::{
    CACHE_BITS_LEN, CACHE_BITS50, CACHE_INDEX_LEN, CACHE_INDEX_SENTINEL, CACHE_INDEX50,
    CACHE_LM_COUNT, CACHE_MAX_PULSES, PulseCacheError, bits_to_pulses, cache_flat_index,
    cache_max_pulses, cache_pulse_cost, cache_run_offset,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_pvq_decode::{
    PVQ_DECODE_K_MAX, PVQ_DECODE_N_MAX, PvqDecodeError, PvqShapeError, decode_pvq_shape,
    decode_pvq_shape_into, decode_pvq_vector, decode_pvq_vector_into, pvq_l1_norm,
    pvq_l2_norm_squared, pvq_unit_normalize,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_pvq_v::{PVQ_V_K_MAX, PVQ_V_MAX, PVQ_V_N_MAX, PvqVError, pvq_codebook_size};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_redundancy::{
    HYBRID_REDUNDANCY_MIN_REMAINING_BITS, HYBRID_REDUNDANCY_SIZE_BASELINE_BYTES,
    HYBRID_REDUNDANCY_SIZE_DEC_UINT_FT, REDUNDANCY_FLAG_ICDF, REDUNDANCY_FLAG_ICDF_FTB,
    REDUNDANCY_MIN_SIZE_BYTES, REDUNDANCY_POSITION_ICDF, REDUNDANCY_POSITION_ICDF_FTB,
    RedundancyDecision, RedundancyPosition, SILK_ONLY_REDUNDANCY_MIN_REMAINING_BITS,
    decode_redundancy, remaining_bits, whole_bytes_remaining,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_reservations::{
    ANTI_COLLAPSE_HEADROOM_LM_OFFSET, ANTI_COLLAPSE_HEADROOM_MULT_EIGHTH_BITS,
    ANTI_COLLAPSE_LM_MIN_EXCLUSIVE, CONSERVATIVE_DEDUCTION_EIGHTH_BITS, ONE_BIT_EIGHTH_BITS,
    ReservationError, ReservationOutcome, reserve_block,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_spreading::{
    SPREAD_F_R, SPREAD_FTB, SPREAD_ICDF, SPREAD_MAX, SPREAD_PDF, SPREAD_PDF_DENOMINATOR,
    SPREAD_PRE_ROTATION_MIN_BLOCK_LEN, SPREAD_VALUE_COUNT, SpreadingError, apply_spreading,
    decode_spread, rotate_in_place, rotate_strided, rotation_angle, rotation_gain, spread_f_r,
    spread_theta, spreading_stride,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_static_alloc::{
    STATIC_ALLOC, STATIC_ALLOC_INTERP_STEPS, STATIC_ALLOC_Q_COUNT, STATIC_ALLOC_Q_MAX,
    STATIC_ALLOC_Q_MIN, STATIC_ALLOC_RIGHT_SHIFT, STATIC_ALLOC_TOTAL_CELLS, StaticAllocError,
    static_alloc_cell, static_alloc_eighth_bits, static_alloc_row,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_tf_adjust::{
    TF_ADJ_NONTRANSIENT_SELECT0, TF_ADJ_NONTRANSIENT_SELECT1, TF_ADJ_TRANSIENT_SELECT0,
    TF_ADJ_TRANSIENT_SELECT1, TF_ADJUSTMENT_ABS_MAX, TF_ADJUSTMENT_MAX, TfAdjustment, TfDirection,
    celt_tf_adjustment, celt_tf_select_can_affect,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_tf_decode::{TfDecode, decode_tf};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_transitions::{
    BoundaryOp, NormativeTransition, RecommendedNonNormativeTransition,
    classify_normative_transition, recommended_non_normative,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use celt_trim_offsets::{
    TRIM_OFFSETS_BIAS, TRIM_OFFSETS_DIVISOR, TRIM_OFFSETS_MONO_CHANNELS,
    TRIM_OFFSETS_NUMERATOR_SCALE, TRIM_OFFSETS_STEREO_CHANNELS,
    TRIM_OFFSETS_WIDTH_ONE_BINS_PER_CHANNEL, TRIM_OFFSETS_WIDTH_ONE_PER_CHANNEL_EIGHTH_BITS,
    TrimOffsetError, band_n_shortest, band_trim_offset, band_trim_offset_for_band,
    shortest_frame_size,
};
pub use decoder::{
    DecodedAudio, DecodedAudioF32, FecDecodeStatus, FecRecovered, FrameDecodeStatus, FrameOutcome,
    OUTPUT_SAMPLE_RATE_HZ, OUTPUT_SAMPLES_PER_MS, OpusDecoder, channel_count,
    output_samples_per_channel,
};
pub use frames::{MAX_FRAME_BYTES, MAX_FRAMES_PER_PACKET, OpusPacket};
pub use framing::{OperatingMode, OpusFrameRouting, SilkBandwidth};
pub use framing_self_delim::{SelfDelimitedParse, parse_self_delimited};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use mode_transition_reset::{CeltResetPlacement, StateReset, decide_state_resets};
pub use multistream::{
    MAX_AUDIO_PACKET_BYTES_PER_STREAM, MultistreamAudio, MultistreamAudioF32, MultistreamDecoder,
    StreamPacket, assemble_multistream_packet, ogg_audio_packet_limit, split_multistream_packet,
};
pub use opus_encoder::{Application, OpusEncoder};
pub use opus_head::{
    ChannelMappingTable, DemixingMatrix, OPUS_HEAD_MAGIC, OPUS_HEAD_MAX_LEN, OPUS_HEAD_MAX_VERSION,
    OPUS_HEAD_MIN_LEN, OPUS_TAGS_MAGIC, OPUS_TAGS_MAX_LEN, OpusHead, OpusHeadError, OpusTags,
    OpusTagsError, PRE_ROLL_SAMPLES_48K, PreSkip, SpeakerPosition, ambisonic_layout,
    apply_output_gain, downmix_to_stereo, downmix_to_stereo_f32, pre_roll_start,
    stereo_downmix_matrix,
};
pub use packet_compose::{
    compose_packet, compose_packet_code3, compose_plc_gap_packets, compose_self_delimited,
    encode_length,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use plc::{
    PITCH_MAX_LAG, PITCH_MIN_LAG, PLC_CROSS_LAP_SAMPLES, PLC_HISTORY_SAMPLES, PlcFlavor, PlcState,
    conceal_celt, conceal_silk, cross_lap, find_pitch, loss_gain,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use range_decoder::RangeDecoder;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use range_encoder::RangeEncoder;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use redundancy_decode_params::{
    CrossLapPlacement, REDUNDANT_CROSS_LAP_TENTHS_MS, REDUNDANT_FRAME_TENTHS_MS,
    RedundantFrameParams, apply_mb_to_wb_override, redundant_frame_params,
};
#[cfg(feature = "registry")]
pub use registry::{
    OpusDecoderOptions, OpusEncoderOptions, OpusStreamDecoder, OpusStreamEncoder, make_decoder,
    make_encoder,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use signal_analysis::{SignalAnalyser, SignalClass, SignalFeatures, SignalVerdict};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_decode::{
    SilkFrameConfig, SilkFrameDecoded, SilkFrameSymbols, decode_silk_frame, encode_silk_frame,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_excitation::{
    Excitation, ExcitationConfig, ExcitationSymbols, MAX_EXCITATION_SAMPLES, MAX_SHELL_BLOCKS,
    SHELL_BLOCK_SAMPLES, SilkFrameSize, quantization_offset_q23, shell_block_count,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_frame::{
    FrameKind, QuantizationOffsetType, SignalType, SilkFrameHeader, SilkFrameHeaderConfig,
    SilkHeaderPreGains, SilkHeaderSymbols, StereoPredictionWeights, StereoWeightSymbols,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_gains::{
    GainSymbol, SILK_MAX_SUBFRAMES, SubframeGain, SubframeGains, SubframeGainsConfig,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_header::{
    PerFrameLbrr, SILK_MAX_FRAMES_PER_CHANNEL, SilkChannelHeader, SilkHeaderBits,
    per_frame_lbrr_pdf, silk_frame_count,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_lcg_seed::{decode_lcg_seed, encode_lcg_seed};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_log2lin::{
    SILK_GAIN_Q16_MAX, SILK_GAIN_Q16_MIN, SILK_LOG_GAIN_BIAS, SILK_LOG_GAIN_MULTIPLIER,
    silk_gains_dequant, silk_log2lin,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_lpc_synth::{
    LPC_SYNTH_MAX_ORDER, LPC_SYNTH_MAX_SUBFRAME_SAMPLES, LpcSynthState, lpc_synthesis_frame,
    lpc_synthesis_subframe, subframe_samples,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_lsf_interp::{LsfInterpContext, LsfInterpolated};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_lsf_recon::{NlsfReconstructed, cb1_q8};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_lsf_stabilize::NlsfStabilized;
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_lsf_stage2::{
    D_LPC_MAX, D_LPC_NB_MB, D_LPC_WB, LsfStage2, QSTEP_NB_MB_Q16, QSTEP_WB_Q16,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_lsf_to_lpc::{LpcQ12, LpcQ17, nlsf_to_c_q17, ordering};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_ltp::{
    LTP_FILTER_TAPS, LTP_MAX_SUBFRAMES, LTP_SCALING_DEFAULT_Q14, LagCoding, LagSymbols, LtpConfig,
    LtpParameters, LtpSymbols,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_ltp_synth::{
    LTP_LPC_HISTORY_MAX, LTP_MAX_PITCH_LAG, LTP_OUT_HISTORY_MAX, LTP_SCALE_FRESH_Q14,
    LtpSynthState, LtpSynthSubframe, ltp_synth_commit_subframe, ltp_synthesis_subframe,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_packet_encode::{
    StereoIntervalLbrr, StereoIntervalScripts, StereoLbrrPredictions, StereoPacketPredictions,
    encode_silk_only_packet_mono, encode_silk_only_packet_mono_with_lbrr,
    encode_silk_only_packet_stereo, encode_silk_only_packet_stereo_with_lbrr,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_resampler::{
    REFERENCE_RATE_HZ, SILK_RESAMPLER_DELAY_MS_MB, SILK_RESAMPLER_DELAY_MS_NB,
    SILK_RESAMPLER_DELAY_MS_WB, SUPPORTED_OUTPUT_RATES_HZ, SilkChannelPath, SilkUpsampler,
    is_supported_output_rate, silk_frame_samples_at_output, silk_frame_samples_internal,
    silk_internal_rate_hz, silk_resampler_delay_ms, silk_resampler_delay_samples_at,
};
#[doc(hidden)] // internal — exposed for tests/fuzz; not part of the stable API
pub use silk_stereo::{
    MidSideFrame, StereoDownmixState, StereoFrame, StereoUnmixState, StereoWeightsQ13,
    estimate_stereo_weights, interp_phase_samples, stereo_lr_to_ms, stereo_ms_to_lr,
};
pub use toc::{Bandwidth, ChannelMapping, FrameCountCode, Mode, OpusTocByte};

/// Codec registration: declares the `opus` codec id together with its
/// payload-magic claim.
///
/// Some carriage formats announce the codec not with a container-level
/// tag but by the leading bytes of the payload itself — for Opus that
/// is the fixed 8-octet `OpusHead` signature opening the RFC 7845 §5.1
/// identification header (the first packet of an Ogg logical stream).
/// Declaring [`opus_head::OPUS_HEAD_MAGIC`] via
/// [`oxideav_core::registry::CodecInfo::payload_magic`] lets container
/// layers resolve such a stream to `opus` through
/// `CodecRegistry::resolve_payload_magic_ref` / the
/// [`oxideav_core::CodecResolver`] trait. The prefix is 8 bytes long,
/// so truncations (`"Opus"`, `"OpusHea"`) and the sibling comment
/// header signature (`"OpusTags"`, RFC 7845 §5.2) do not resolve.
///
/// The registration also wires the working decoder/encoder factories
/// ([`registry::make_decoder`] / [`registry::make_encoder`]), so
/// registry resolution (`CodecRegistry::first_decoder` and friends)
/// constructs a real [`registry::OpusStreamDecoder`] /
/// [`registry::OpusStreamEncoder`] honouring the stream's
/// [`oxideav_core::CodecParameters`] (extradata `OpusHead`, channel
/// count, bit rate). The same factory functions remain directly
/// callable without a registry — the crate's dual-API convention.
#[cfg(feature = "registry")]
pub fn register(ctx: &mut RuntimeContext) {
    let mut caps = oxideav_core::CodecCapabilities::audio("opus_sw");
    caps.lossy = true;
    caps.max_sample_rate = Some(48_000);
    // RFC 7845 §5.1.1 channel mapping: up to 255 output channels.
    caps.max_channels = Some(255);
    ctx.codecs.register(
        oxideav_core::CodecInfo::new(oxideav_core::CodecId::new("opus"))
            .capabilities(caps.with_decode())
            .decoder(registry::make_decoder)
            .decoder_options::<registry::OpusDecoderOptions>()
            .payload_magic(opus_head::OPUS_HEAD_MAGIC.as_slice()),
    );
    // The encoder is a separate implementation entry because its input
    // shape is narrower than the decoder's output: RFC 6716 §2 input
    // rates (8 / 12 / 16 / 24 / 48 kHz), mono or stereo, in any of
    // the sample layouts of `registry::ENCODER_INPUT_FORMATS` (the
    // first entry, interleaved S16, is the preferred one). Pipelines
    // resample / downmix other shapes.
    let enc_caps = oxideav_core::CodecCapabilities::audio("opus_sw")
        .with_encode()
        .with_lossy(true)
        .with_max_sample_rate(48_000)
        .with_max_channels(2)
        .with_sample_rates(registry::ENCODER_INPUT_RATES_HZ.to_vec())
        .with_sample_formats(registry::ENCODER_INPUT_FORMATS.to_vec());
    ctx.codecs.register(
        oxideav_core::CodecInfo::new(oxideav_core::CodecId::new("opus"))
            .capabilities(enc_caps)
            .encoder(registry::make_encoder)
            .encoder_options::<registry::OpusEncoderOptions>(),
    );
}

#[cfg(feature = "registry")]
oxideav_core::register!("opus", register);
