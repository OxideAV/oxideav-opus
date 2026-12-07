//! CELT whole-frame **encode** — the §5.3 stage sequencing that
//! mirrors [`crate::celt_frame_decode`] symbol for symbol: silence,
//! post-filter (off), transient, intra + §5.3.2 coarse energy, tf
//! flags, spread, dynalloc boosts, trim, the §4.3.3 allocation with
//! the coded skip/intensity/dual decisions, fine energy, §4.3.4 band
//! shapes, the anti-collapse bit, and the final fine backfill.
//!
//! Encoder *decisions* (transient detection, dynalloc offsets, trim
//! analysis, the stereo intensity/dual heuristics) are the reference
//! listing's; every coded symbol goes through the exact write-side
//! mirrors so the decoder walks the identical recursion.
//!
//! ## Provenance
//!
//! RFC 6716 §5.3 + the normative Appendix A reference listing (staged
//! `docs/audio/opus/rfc6716-opus.txt`, hash-verified per §A.1). No
//! external library source was consulted.

use crate::celt_alloc_encode::compute_allocation_encode;
use crate::celt_analysis::{
    CeltAnalysis, amp_to_log2, compute_band_energies, forward_mdct, normalise_bands,
    transient_analysis,
};
use crate::celt_band_encode::quant_all_bands_encode;
use crate::celt_band_layout::CELT_NUM_BANDS;
use crate::celt_cache_caps50::{CacheCapsStereo, cap_for_band_bits};
use crate::celt_energy_encode::{
    EnergyGrid, quant_coarse_energy, quant_energy_finalise, quant_fine_energy,
};
use crate::celt_rate_alloc::{BITRES, band_edge, band_width};
use crate::celt_spreading::SPREAD_ICDF;
use crate::celt_tf_adjust::{
    TF_ADJ_NONTRANSIENT_SELECT0, TF_ADJ_NONTRANSIENT_SELECT1, TF_ADJ_TRANSIENT_SELECT0,
    TF_ADJ_TRANSIENT_SELECT1,
};
use crate::pcm_sample::PcmSample;
use crate::range_encoder::RangeEncoder;

/// The `-28 dB` energy floor (mirrors the decoder's).
const ENERGY_FLOOR: f64 = -28.0;

/// Trim ICDF (Table 58).
const TRIM_ICDF: [u8; 11] = [126, 124, 119, 109, 87, 41, 19, 9, 4, 2, 0];

/// ICDF for the §4.3.7.1 post-filter tapset `{2, 1, 1}/4`.
const TAPSET_ICDF: [u8; 3] = [2, 1, 0];

/// Cross-frame CELT encoder state.
#[derive(Debug, Clone)]
pub struct CeltEncoderState {
    /// Pre-emphasis + MDCT input buffering.
    pub analysis: CeltAnalysis,
    /// The quantized energy state the decoder reconstructs
    /// (`oldBandE`), kept in lockstep.
    pub old_band_e: EnergyGrid,
    /// §5.3.2 delayed-intra accumulator.
    pub delayed_intra: f64,
    /// Consecutive-transient counter (anti-collapse decision).
    pub consec_transient: u32,
    /// Previous frame's coded-band count (`lastCodedBands`).
    pub last_coded_bands: usize,
    /// Force an intra frame next (stream start / reset).
    pub force_intra: bool,
    /// §5.3.4 spreading-decision recursive tonality average.
    pub tonal_average: i32,
    /// Previous frame's coded spread decision (hysteresis input).
    pub spread_decision: u8,
    /// §5.3.1 pre-filter carried period (previous frame's decision).
    pub prefilter_period: usize,
    /// §5.3.1 pre-filter carried gain.
    pub prefilter_gain: f64,
    /// §5.3.1 pre-filter carried tapset.
    pub prefilter_tapset: u8,
    /// §4.3.7.1 tapset the encoder codes when the pre-filter fires —
    /// the §5.3.1 encoder freedom (0..=2; the tapset-election arm of
    /// [`crate::celt_packet_encode::CeltEncoder`] drives it by
    /// measured rate/quality trials, default 0).
    pub tapset_request: u8,
    /// §5.3.1 pre-filter analysis switch (default on): the complexity
    /// ladder's low rungs skip the per-frame pitch search entirely
    /// and signal the post-filter off — pure encoder freedom, the
    /// wire stays valid.
    pub prefilter_enabled: bool,
    channels: usize,
    n: usize,
    /// Range-coder `rng` at the end of the most recent frame coded on
    /// this state (the encoder half of the §6 final-range check).
    frame_rng: u32,
    /// The same for the most recent §4.5.1 redundant frame.
    redundant_rng: u32,
}

/// Reported outcome of one frame encode (diagnostics for tests).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CeltFrameEncodeInfo {
    /// The coded silence flag.
    pub silence: bool,
    /// The coded transient flag.
    pub transient: bool,
    /// The coded intra flag.
    pub intra: bool,
    /// Coded band count from the allocation.
    pub coded_bands: usize,
    /// Whether the §5.3.1 pitch pre-filter fired (post-filter
    /// parameters coded on).
    pub postfilter_on: bool,
    /// The coded §4.3.7.1 period when the pre-filter fired.
    pub postfilter_period: usize,
    /// The coded (dequantized) §4.3.7.1 gain when it fired.
    pub postfilter_gain: f64,
    /// The coded §4.3.7.1 tapset when it fired (0 otherwise).
    pub postfilter_tapset: u8,
}

impl CeltEncoderState {
    /// New encoder state for `channels` channels and `n` 48 kHz
    /// samples per frame (120/240/480/960).
    #[must_use]
    pub fn new(channels: usize, n: usize) -> Self {
        Self {
            analysis: CeltAnalysis::new(channels, n),
            old_band_e: [[0.0; CELT_NUM_BANDS]; 2],
            delayed_intra: 1.0,
            consec_transient: 0,
            last_coded_bands: 0,
            force_intra: true,
            tonal_average: 256,
            spread_decision: 2,
            prefilter_period: crate::celt_prefilter::COMBFILTER_MINPERIOD,
            prefilter_gain: 0.0,
            prefilter_tapset: 0,
            tapset_request: 0,
            prefilter_enabled: true,
            channels,
            n,
            frame_rng: 0,
            redundant_rng: 0,
        }
    }

    /// Range-coder `rng` after the last symbol of the most recent
    /// main frame coded on this state (RFC 6716 §6 "final range").
    #[must_use]
    pub(crate) fn frame_rng(&self) -> u32 {
        self.frame_rng
    }

    /// Range-coder `rng` after the most recent §4.5.1 redundant frame.
    #[must_use]
    pub(crate) fn redundant_rng(&self) -> u32 {
        self.redundant_rng
    }

    /// Re-file the frame just coded as a redundant frame, restoring
    /// the main frame's value `main_rng` (a redundant frame shares the
    /// stream's one CELT state).
    pub(crate) fn file_redundant_rng(&mut self, main_rng: u32) {
        self.redundant_rng = self.frame_rng;
        self.frame_rng = main_rng;
    }

    /// Frame length per channel.
    #[must_use]
    pub fn frame_len(&self) -> usize {
        self.n
    }

    /// Channel count.
    #[must_use]
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Change the frame geometry while keeping the carried state
    /// (§4.5.2 — see [`CeltAnalysis::set_geometry`]): the §4.5.1
    /// redundant 5 ms frame is coded on the same state as the frames
    /// around it, and the energy / tonality / pre-filter carries are
    /// geometry-independent.
    ///
    /// A channel-count change keeps the state too, as the decoder
    /// does when a stereo stream sends mono packets (RFC 6716 §2.1.2;
    /// no §4.5.2 reset applies): a mono frame after stereo ones
    /// predicts its coarse energies from the louder of the two
    /// channels' (the decoder folds its history the same way), and a
    /// stereo frame after mono ones from the mono history in both
    /// (already mirrored after every mono frame).
    pub fn set_geometry(&mut self, channels: usize, n: usize) {
        if channels != self.channels {
            if channels == 1 {
                for i in 0..CELT_NUM_BANDS {
                    self.old_band_e[0][i] = self.old_band_e[0][i].max(self.old_band_e[1][i]);
                }
            }
            self.old_band_e[1] = self.old_band_e[0];
            self.channels = channels;
        }
        self.analysis.set_geometry(channels, n);
        self.n = n;
    }

    /// Reset to stream-start state (§4.5.2).
    pub fn reset(&mut self) {
        self.analysis.reset();
        self.old_band_e = [[0.0; CELT_NUM_BANDS]; 2];
        self.delayed_intra = 1.0;
        self.consec_transient = 0;
        self.last_coded_bands = 0;
        self.force_intra = true;
        self.tonal_average = 256;
        self.spread_decision = 2;
        self.prefilter_period = crate::celt_prefilter::COMBFILTER_MINPERIOD;
        self.prefilter_gain = 0.0;
        self.prefilter_tapset = 0;
    }
}

/// Encode one CELT frame into `enc` (already carrying any earlier
/// layers, e.g. the Hybrid SILK layer), against a total budget of
/// `frame_bytes` for the whole Opus frame.
///
/// * `pcm` — `channels * n` interleaved i16 samples at 48 kHz.
/// * `start..end` — the coded band range (0 for CELT-only; 17 for
///   Hybrid), `end` per the audio bandwidth (13/17/19/21).
/// * `lm` — the frame-size shift (0–3).
pub fn encode_celt_frame<S: PcmSample>(
    state: &mut CeltEncoderState,
    enc: &mut RangeEncoder,
    pcm: &[S],
    frame_bytes: usize,
    start: usize,
    end: usize,
    lm: i32,
) -> CeltFrameEncodeInfo {
    let channels = state.channels;
    let n = state.n;
    let m = 1usize << lm;
    let plane = m * band_edge(CELT_NUM_BANDS) as usize;
    let total_bits: i64 = frame_bytes as i64 * 8;

    let mut tell = i64::from(enc.tell());
    let nb_filled_bytes = (tell + 4) >> 3;
    let nb_available_bytes = frame_bytes as i64 - nb_filled_bytes;
    let effective_bytes = nb_available_bytes;

    // Pre-emphasis (also detects digital silence); the frame is
    // committed below once the §5.3.1 pre-filter decision is known.
    let pre = state.analysis.pre_emphasize(pcm);

    let silence = pre.silence && tell == 1;
    if tell == 1 {
        enc.enc_bit_logp(silence, 15);
    }
    if silence {
        // Every remaining gate fails on the decoder side; mirror its
        // energy-state roll (finish_energy_state with silence), and
        // commit the analysis frame with the pre-filter ramping to
        // off (the decoder's post-filter state does the same).
        let _ = state.analysis.finish_frame(
            &pre,
            crate::celt_analysis::CombTransition {
                t0: state.prefilter_period,
                t1: state.prefilter_period,
                g0: -state.prefilter_gain,
                g1: 0.0,
                tapset0: state.prefilter_tapset,
                tapset1: state.prefilter_tapset,
            },
        );
        state.prefilter_gain = 0.0;
        state.prefilter_tapset = 0;
        for row in state.old_band_e.iter_mut() {
            row.fill(ENERGY_FLOOR);
        }
        state.consec_transient = 0;
        state.force_intra = false;
        state.frame_rng = enc.range_size();
        return CeltFrameEncodeInfo {
            silence: true,
            transient: false,
            intra: false,
            coded_bands: 0,
            postfilter_on: false,
            postfilter_period: 0,
            postfilter_gain: 0.0,
            postfilter_tapset: 0,
        };
    }
    tell = i64::from(enc.tell());

    // §5.3.1 pitch pre-filter analysis (CELT-only frames with a
    // workable budget; the Hybrid arm's SILK layer owns the low band,
    // so `start != 0` never runs it — matching the decoder's gate).
    let maxp = crate::celt_prefilter::COMBFILTER_MAXPERIOD;
    let mut pitch_index = crate::celt_prefilter::COMBFILTER_MINPERIOD;
    let mut gain1 = 0.0f64;
    let prefilter_tapset = state.tapset_request.min(2); // §5.3.1 encoder choice
    if state.prefilter_enabled && nb_available_bytes > 12 * channels as i64 && start == 0 {
        let chans: Vec<&[f64]> = (0..channels)
            .map(|c| &pre.pre[c * (maxp + n)..(c + 1) * (maxp + n)])
            .collect();
        let a = crate::celt_prefilter::prefilter_analysis(
            &chans,
            n,
            state.prefilter_period,
            state.prefilter_gain,
        );
        pitch_index = a.pitch_index;
        gain1 = a.gain;
    }

    // Gain threshold for enabling the pre-filter (rate/continuity
    // adjusted, hard floor 0.2 — the listing's ladder).
    let mut pf_threshold = 0.2f64;
    if (pitch_index as i64 - state.prefilter_period as i64).abs() * 10 > pitch_index as i64 {
        pf_threshold += 0.2;
    }
    if nb_available_bytes < 25 {
        pf_threshold += 0.1;
    }
    if nb_available_bytes < 35 {
        pf_threshold += 0.1;
    }
    if state.prefilter_gain > 0.4 {
        pf_threshold -= 0.1;
    }
    if state.prefilter_gain > 0.55 {
        pf_threshold -= 0.1;
    }
    pf_threshold = pf_threshold.max(0.2);

    let mut coded_tapset = prefilter_tapset;
    let mut pf_on = false;
    if gain1 < pf_threshold {
        // §4.3.7.1 post-filter: signalled off. The decoder's carried
        // tapset rolls to 0 on an off frame; mirror it (inert for the
        // comb — the gain is 0 — but keeps the state in lockstep).
        if start == 0 && tell + 16 <= total_bits {
            enc.enc_bit_logp(false, 1);
        }
        gain1 = 0.0;
        pitch_index = state.prefilter_period;
        coded_tapset = 0;
    } else {
        // Continuity: reuse the previous gain when close.
        if (gain1 - state.prefilter_gain).abs() < 0.1 {
            gain1 = state.prefilter_gain;
        }
        let qg = ((0.5 + gain1 * 32.0 / 3.0).floor() as i32 - 1).clamp(0, 7) as u32;
        enc.enc_bit_logp(true, 1);
        let pi = (pitch_index + 1) as u32;
        let octave = (31 - pi.leading_zeros()).saturating_sub(4);
        enc.enc_uint(octave, 6);
        enc.enc_bits(pi - (16 << octave), 4 + octave);
        enc.enc_bits(qg, 3);
        if i64::from(enc.tell()) + 2 <= total_bits {
            enc.enc_icdf(usize::from(prefilter_tapset), &TAPSET_ICDF, 2);
        } else {
            coded_tapset = 0;
        }
        gain1 = 0.09375 * f64::from(qg + 1);
        pf_on = true;
    }
    tell = i64::from(enc.tell());

    // Commit the analysis frame through the §5.3.1 comb (negated
    // gains: the decoder's post-filter is the inverse), crossfading
    // from the previous frame's parameters.
    let frame = state.analysis.finish_frame(
        &pre,
        crate::celt_analysis::CombTransition {
            t0: state.prefilter_period,
            t1: pitch_index,
            g0: -state.prefilter_gain,
            g1: -gain1,
            tapset0: state.prefilter_tapset,
            tapset1: coded_tapset,
        },
    );
    state.prefilter_period = pitch_index;
    state.prefilter_gain = gain1;
    state.prefilter_tapset = coded_tapset;

    // Transient analysis + flag.
    let mut transient = false;
    if lm > 0 && tell + 3 <= total_bits {
        transient = transient_analysis(&frame);
        enc.enc_bit_logp(transient, 3);
    }
    let blocks = if transient { m } else { 1 };

    // Forward MDCTs + energy analysis.
    let mut band_e: EnergyGrid = [[0.0; CELT_NUM_BANDS]; 2];
    let mut band_log_e: EnergyGrid = [[0.0; CELT_NUM_BANDS]; 2];
    let mut x = vec![0.0f64; channels * plane];
    for c in 0..channels {
        let ibuf = &frame.ibuf[c * (n + frame.overlap)..(c + 1) * (n + frame.overlap)];
        let freq = forward_mdct(ibuf, n, frame.overlap, blocks);
        let be = compute_band_energies(&freq, end, m);
        let ble = amp_to_log2(&be, end);
        let xs = normalise_bands(&freq, &be, end, m);
        band_e[c] = be;
        band_log_e[c] = ble;
        x[c * plane..(c + 1) * plane].copy_from_slice(&xs);
        let _ = freq;
    }

    // §4.3.4.5 per-band time-frequency analysis (the listing's
    // `tf_analysis`): per-band Haar-level L1 sparsity metric +
    // budget-λ Viterbi smoothing; `tf_select` stays 0 exactly as the
    // listing's analysis emits.
    let mut tf_res = crate::celt_tf_analysis::tf_analysis(
        &x,
        plane,
        channels,
        start,
        end,
        transient,
        effective_bytes,
        lm as usize,
    );

    // §5.3.2 coarse energy (two-pass intra/inter).
    let mut error: EnergyGrid = [[0.0; CELT_NUM_BANDS]; 2];
    let intra = quant_coarse_energy(
        enc,
        start,
        end,
        &band_log_e,
        &mut state.old_band_e,
        total_bits as u32,
        &mut error,
        channels,
        lm as usize,
        nb_available_bytes as i32,
        state.force_intra,
        &mut state.delayed_intra,
        true,
    );

    // §4.3.1 tf encode (the analysed changes; tf_select = 0).
    tf_encode(
        enc,
        start,
        end,
        transient,
        &mut tf_res,
        lm,
        total_bits as u32,
    );

    // §4.3.4.3 spread decision (the listing's tonality analysis; at
    // full complexity the analysed decision is used except on
    // transients, which keep SPREAD_NORMAL).
    let mut spread: u8 = 2; // SPREAD_NORMAL
    state.spread_decision = 2;
    if i64::from(enc.tell()) + 4 <= total_bits {
        if !transient {
            spread = spreading_decision(
                &x,
                &mut state.tonal_average,
                state.spread_decision,
                end,
                channels,
                m,
                plane,
            );
        }
        state.spread_decision = spread;
        enc.enc_icdf(usize::from(spread), &SPREAD_ICDF, 5);
    }

    // Caps + dynalloc offsets (the listing's band-peak rule).
    let stereo_axis = if channels == 2 {
        CacheCapsStereo::Stereo
    } else {
        CacheCapsStereo::Mono
    };
    let mut cap = [0i32; CELT_NUM_BANDS];
    for (i, slot) in cap.iter_mut().enumerate() {
        *slot = cap_for_band_bits(
            lm as u32,
            stereo_axis,
            i as u32,
            channels as u32,
            (band_width(i) << lm) as u32,
        )
        .unwrap_or(0) as i32;
    }
    let mut offsets = [0i32; CELT_NUM_BANDS];
    if effective_bytes > 50 && lm >= 1 {
        let (t1, t2) = if lm <= 1 { (3.0, 5.0) } else { (2.0, 4.0) };
        for i in (start + 1)..end.saturating_sub(1) {
            let mut d2 = 2.0 * band_log_e[0][i] - band_log_e[0][i - 1] - band_log_e[0][i + 1];
            if channels == 2 {
                d2 = 0.5
                    * (d2 + 2.0 * band_log_e[1][i] - band_log_e[1][i - 1] - band_log_e[1][i + 1]);
            }
            if d2 > t1 {
                offsets[i] += 1;
            }
            if d2 > t2 {
                offsets[i] += 1;
            }
        }
    }
    // 10 / 20 ms CELT-only frames: at 5 ms the frame is too small to
    // spare the boost (measured: a 15-byte stereo sweep lost 0.6 dB).
    if start == 0 && lm >= 2 {
        let avail_q3 = ((total_bits << BITRES) - i64::from(enc.tell_frac())) as i32;
        peak_band_boosts(&band_log_e, channels, end, lm, avail_q3, &mut offsets);
    }

    // Dynalloc boost encode (1/8-bit units from here on).
    let total_bits_q3 = (total_bits << BITRES) as i32;
    let mut dynalloc_logp: i32 = 6;
    let mut total_boost: i32 = 0;
    let mut tell_q3 = enc.tell_frac() as i32;
    for i in start..end {
        let width = (channels as i32) * (band_width(i) << lm);
        // quanta of 6 bits, but no more than 1 bit/sample and no less
        // than 1/8 bit/sample.
        let quanta = (width << BITRES).min((6 << BITRES).max(width));
        let mut dynalloc_loop_logp = dynalloc_logp;
        let mut boost = 0i32;
        let mut j = 0i32;
        while tell_q3 + (dynalloc_loop_logp << BITRES) < total_bits_q3 - total_boost
            && boost < cap[i]
        {
            let flag = j < offsets[i];
            enc.enc_bit_logp(flag, dynalloc_loop_logp as u32);
            tell_q3 = enc.tell_frac() as i32;
            if !flag {
                break;
            }
            boost += quanta;
            total_boost += quanta;
            dynalloc_loop_logp = 1;
            j += 1;
        }
        if j > 0 {
            dynalloc_logp = 2.max(dynalloc_logp - 1);
        }
        offsets[i] = boost;
    }

    // Allocation trim.
    let mut alloc_trim = 5i32;
    if tell_q3 + (6 << BITRES) <= total_bits_q3 - total_boost {
        alloc_trim = alloc_trim_analysis(&x, &band_log_e, end, lm, channels, plane);
        enc.enc_icdf(alloc_trim as usize, &TRIM_ICDF, 7);
        tell_q3 = enc.tell_frac() as i32;
    }
    let _ = tell_q3;

    // Stereo decisions (listing heuristics).
    let mut intensity = 0usize;
    let mut dual_stereo = false;
    if channels == 2 {
        // Always use MS for 2.5 ms frames.
        if lm != 0 {
            dual_stereo = stereo_analysis(&x, lm, plane);
        }
        let mut effective_rate = ((8 * effective_bytes - 80) >> lm) as i32;
        effective_rate = 2 * effective_rate / 5;
        let it = if effective_rate < 35 {
            8
        } else if effective_rate < 50 {
            12
        } else if effective_rate < 68 {
            16
        } else if effective_rate < 84 {
            18
        } else if effective_rate < 102 {
            19
        } else if effective_rate < 130 {
            20
        } else {
            100
        };
        intensity = it.clamp(start, end);
    }

    // §4.3.3 allocation.
    let mut bits = ((total_bits << BITRES) - i64::from(enc.tell_frac()) - 1) as i32;
    let anti_collapse_rsv = if transient && lm >= 2 && bits >= ((lm + 2) << BITRES) {
        1 << BITRES
    } else {
        0
    };
    bits -= anti_collapse_rsv;
    let alloc = compute_allocation_encode(
        enc,
        start,
        end,
        &offsets,
        &cap,
        alloc_trim,
        bits,
        channels,
        lm,
        intensity,
        dual_stereo,
        state.last_coded_bands,
    );
    state.last_coded_bands = alloc.coded_bands;

    // §4.3.2.2 fine energy.
    quant_fine_energy(
        enc,
        start,
        end,
        &mut state.old_band_e,
        &mut error,
        &alloc.fine_bits,
        channels,
    );

    // §4.3.4 band shapes.
    quant_all_bands_encode(
        enc,
        start,
        end,
        &mut x,
        channels,
        &band_e,
        &alloc.pulses,
        transient,
        spread,
        alloc.dual_stereo,
        alloc.intensity,
        &tf_res,
        (frame_bytes as i32) * (8 << BITRES) - anti_collapse_rsv,
        alloc.balance,
        lm,
        alloc.coded_bands,
    );

    // §4.3.5 anti-collapse bit.
    if anti_collapse_rsv > 0 {
        let on = state.consec_transient < 2;
        enc.enc_bits(u32::from(on), 1);
    }

    // §4.3.2.3 final fine bits.
    let bits_left = (total_bits - i64::from(enc.tell())) as i32;
    quant_energy_finalise(
        enc,
        start,
        end,
        &mut state.old_band_e,
        &error,
        &alloc.fine_bits,
        &alloc.fine_priority,
        bits_left,
        channels,
    );

    // Frame-tail state roll, mirroring the decoder's
    // finish_energy_state so predictions stay in lockstep.
    if channels == 1 {
        state.old_band_e[1] = state.old_band_e[0];
    }
    for row in state.old_band_e.iter_mut() {
        row[..start].fill(0.0);
        row[end..].fill(0.0);
    }
    state.consec_transient = if transient {
        state.consec_transient + 1
    } else {
        0
    };
    state.force_intra = false;
    state.frame_rng = enc.range_size();

    CeltFrameEncodeInfo {
        silence: false,
        transient,
        intra,
        coded_bands: alloc.coded_bands,
        postfilter_on: pf_on,
        postfilter_period: if pf_on { pitch_index } else { 0 },
        postfilter_gain: if pf_on { gain1 } else { 0.0 },
        postfilter_tapset: if pf_on { coded_tapset } else { 0 },
    }
}

/// How far (log2 amplitude units, 6 dB each) the loudest band must
/// stand above the median band for [`peak_band_boosts`] to act.
const PEAK_BOOST_PROMINENCE: f64 = 4.0;
/// Bands within this distance (log2 units) of the loudest one are
/// boosted with it (a tone on a band edge splits between two bands).
const PEAK_BOOST_SPAN: f64 = 1.75;
/// The boost target, in 1/16 bit per coefficient: one bit per
/// coefficient, well clear of the §5.3.4.3 band-skipping threshold
/// (9/16 bit/sample for a band not coded in the previous frame) and
/// enough for a few pulses on the tone.
const PEAK_BOOST_SIXTEENTHS: i32 = 16;
/// Most boost steps requested for one band.
const PEAK_BOOST_MAX_STEPS: i32 = 8;
/// Share (percent) of the frame's remaining budget the peak boosts
/// may claim together.
const PEAK_BOOST_SHARE_PCT: i32 = 60;

/// §5.3.4.1 band boost for a peaky spectrum (this encoder's extension
/// of the listing's `D_j` rule, 10 and 20 ms CELT-only frames).
///
/// The static allocation (§4.3.3) funds bands from the bottom of the
/// spectrum up and the band skipping drops the top ones, whatever the
/// energy envelope. On a strongly tonal frame — one band 24 dB or more
/// above the median band — at a low rate that leaves the band holding
/// nearly all the energy unfunded: the decoder fills it by folding at
/// its full energy, so a pure tone comes back as a noise-like band
/// whose crest factor puts sample peaks at 4–6x the source peak. The
/// `D_j` rule cannot catch it (the listing gates it at 50 bytes, its
/// one or two steps are far short of the band's skip threshold, and
/// a tone on a band edge has two equal neighbours).
///
/// Here every band within [`PEAK_BOOST_SPAN`] of the loudest one,
/// loudest first, is boosted toward [`PEAK_BOOST_SIXTEENTHS`] (at most
/// [`PEAK_BOOST_MAX_STEPS`] steps per band, and all of them together
/// at most [`PEAK_BOOST_SHARE_PCT`] percent of the bits the frame has
/// left: an over-claimed allocation funds none of them). A boosted
/// band is also never skipped (§4.3.3: skipping stops at the last
/// boosted band), so its shape is coded with real pulses. The boost
/// loop's own budget gate keeps the frame within its size.
///
/// `avail_q3` is the frame's remaining budget in 1/8 bits.
fn peak_band_boosts(
    band_log_e: &EnergyGrid,
    channels: usize,
    end: usize,
    lm: i32,
    avail_q3: i32,
    offsets: &mut [i32; CELT_NUM_BANDS],
) {
    if end < 3 {
        return;
    }
    let level = |i: usize| -> f64 {
        (0..channels)
            .map(|c| band_log_e[c][i])
            .fold(f64::NEG_INFINITY, f64::max)
    };
    let mut levels: Vec<f64> = (0..end).map(level).collect();
    let peak = levels.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    levels.sort_by(f64::total_cmp);
    let median = levels[levels.len() / 2];
    if peak - median < PEAK_BOOST_PROMINENCE {
        return;
    }
    let mut order: Vec<usize> = (0..end)
        .filter(|&i| level(i) >= peak - PEAK_BOOST_SPAN)
        .collect();
    order.sort_by(|&a, &b| level(b).total_cmp(&level(a)));
    let mut room = avail_q3 * PEAK_BOOST_SHARE_PCT / 100;
    for i in order {
        let bins = band_width(i) << lm;
        // The boost loop's step size (one step = `quanta` 1/8 bits).
        let width = channels as i32 * bins;
        let quanta = (width << BITRES).min((6 << BITRES).max(width));
        let target = (PEAK_BOOST_SIXTEENTHS * bins) << BITRES >> 4;
        let steps = ((target + quanta - 1) / quanta)
            .min(PEAK_BOOST_MAX_STEPS)
            .min(room / quanta);
        if steps <= 0 {
            break;
        }
        room -= steps * quanta;
        offsets[i] = offsets[i].max(steps);
    }
}

/// §5.3.1 tf encode (the listing's `tf_encode`): difference-coded
/// per-band flags with the budget gates, plus the gated `tf_select`
/// bit. `tf_res` enters as the raw 0/1 change flags and leaves as the
/// Table 60–63 adjustments.
fn tf_encode(
    enc: &mut RangeEncoder,
    start: usize,
    end: usize,
    transient: bool,
    tf_res: &mut [i32; CELT_NUM_BANDS],
    lm: i32,
    total_bits: u32,
) {
    let mut budget = total_bits;
    let mut tell = enc.tell();
    let mut logp: u32 = if transient { 2 } else { 4 };
    let tf_select_rsv = lm > 0 && tell + logp < budget;
    budget -= u32::from(tf_select_rsv);
    let mut curr = 0i32;
    let mut tf_changed = 0i32;
    for tf in tf_res.iter_mut().take(end).skip(start) {
        if tell + logp <= budget {
            enc.enc_bit_logp((*tf ^ curr) == 1, logp);
            tell = enc.tell();
            curr = *tf;
            tf_changed |= curr;
        } else {
            *tf = curr;
        }
        logp = if transient { 4 } else { 5 };
    }
    let table = |select: bool, change: i32| -> i32 {
        let t = match (transient, select) {
            (false, false) => &TF_ADJ_NONTRANSIENT_SELECT0,
            (false, true) => &TF_ADJ_NONTRANSIENT_SELECT1,
            (true, false) => &TF_ADJ_TRANSIENT_SELECT0,
            (true, true) => &TF_ADJ_TRANSIENT_SELECT1,
        };
        i32::from(t[lm as usize][usize::from(change != 0)])
    };
    // tf_select = 0; only code it when it would make a difference.
    let tf_select = false;
    if tf_select_rsv && table(false, tf_changed) != table(true, tf_changed) {
        enc.enc_bit_logp(tf_select, 1);
    }
    for tf in tf_res.iter_mut().take(end).skip(start) {
        *tf = table(tf_select, *tf);
    }
}

/// The listing's `spreading_decision`: a rough per-band CDF of the
/// normalized coefficient magnitudes measures tonality; a recursive
/// average plus hysteresis against the previous decision maps it to
/// one of the four Table 59 spread values.
fn spreading_decision(
    x: &[f64],
    average: &mut i32,
    last_decision: u8,
    end: usize,
    channels: usize,
    m: usize,
    plane: usize,
) -> u8 {
    if m * (band_edge(end) - band_edge(end - 1)) as usize <= 8 {
        return 0; // SPREAD_NONE
    }
    let mut sum = 0i32;
    let mut nb_bands = 0i32;
    for c in 0..channels {
        for i in 0..end {
            let off = c * plane + m * band_edge(i) as usize;
            let n = m * band_width(i) as usize;
            if n <= 8 {
                continue;
            }
            let mut tcount = [0i32; 3];
            for &v in &x[off..off + n] {
                let x2n = v * v * n as f64;
                if x2n < 0.25 {
                    tcount[0] += 1;
                }
                if x2n < 0.0625 {
                    tcount[1] += 1;
                }
                if x2n < 0.015625 {
                    tcount[2] += 1;
                }
            }
            let tmp = i32::from(2 * tcount[2] >= n as i32)
                + i32::from(2 * tcount[1] >= n as i32)
                + i32::from(2 * tcount[0] >= n as i32);
            sum += tmp * 256;
            nb_bands += 1;
        }
    }
    debug_assert!(nb_bands > 0);
    sum /= nb_bands.max(1);
    // Recursive averaging + hysteresis against the last decision.
    sum = (sum + *average) >> 1;
    *average = sum;
    sum = (3 * sum + (((3 - i32::from(last_decision)) << 7) + 64) + 2) >> 2;
    if sum < 80 {
        3 // SPREAD_AGGRESSIVE
    } else if sum < 256 {
        2 // SPREAD_NORMAL
    } else if sum < 384 {
        1 // SPREAD_LIGHT
    } else {
        0 // SPREAD_NONE
    }
}

/// The listing's `alloc_trim_analysis`: stereo low-band correlation
/// plus a spectral-tilt estimate over the log energies.
fn alloc_trim_analysis(
    x: &[f64],
    band_log_e: &EnergyGrid,
    end: usize,
    lm: i32,
    channels: usize,
    plane: usize,
) -> i32 {
    let m = 1usize << lm;
    let mut trim_index = 5i32;
    if channels == 2 {
        // Inter-channel correlation over the first 8 bands.
        let mut sum = 0.0f64;
        for i in 0..8 {
            let lo = m * band_edge(i) as usize;
            let hi = m * band_edge(i + 1) as usize;
            let mut partial = 0.0f64;
            for j in lo..hi {
                partial += x[j] * x[plane + j];
            }
            sum += partial;
        }
        sum *= 1.0 / 8.0;
        if sum > 0.995 {
            trim_index -= 4;
        } else if sum > 0.92 {
            trim_index -= 3;
        } else if sum > 0.85 {
            trim_index -= 2;
        } else if sum > 0.8 {
            trim_index -= 1;
        }
    }
    // Spectral tilt.
    let mut diff = 0.0f64;
    for row in band_log_e.iter().take(channels) {
        for (i, v) in row.iter().enumerate().take(end - 1) {
            diff += v * f64::from(2 + 2 * i as i32 - CELT_NUM_BANDS as i32);
        }
    }
    diff /= f64::from(2 * channels as i32 * (end as i32 - 1));
    if diff > 2.0 {
        trim_index -= 1;
    }
    if diff > 8.0 {
        trim_index -= 1;
    }
    if diff < -4.0 {
        trim_index += 1;
    }
    if diff < -10.0 {
        trim_index += 1;
    }
    trim_index.clamp(0, 10)
}

/// The listing's `stereo_analysis`: L1-norm entropy model of L/R vs
/// M/S over the first 13 bands.
fn stereo_analysis(x: &[f64], lm: i32, plane: usize) -> bool {
    let m = 1usize << lm;
    let mut sum_lr = 1e-15f64;
    let mut sum_ms = 1e-15f64;
    for i in 0..13 {
        let lo = m * band_edge(i) as usize;
        let hi = m * band_edge(i + 1) as usize;
        for j in lo..hi {
            let l = x[j];
            let r = x[plane + j];
            sum_lr += l.abs() + r.abs();
            sum_ms += (l + r).abs() + (l - r).abs();
        }
    }
    sum_ms *= std::f64::consts::FRAC_1_SQRT_2;
    let mut thetas = 13i32;
    if lm <= 1 {
        thetas -= 8;
    }
    let edge13 = f64::from(band_edge(13) << (lm + 1));
    (edge13 + f64::from(thetas)) * sum_ms > edge13 * sum_lr
}
