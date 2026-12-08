//! Closed-loop excitation quantisation for the SILK encoder — the
//! §5.2.3.8 noise-shaping-quantizer role, RFC 6716.
//!
//! Given the frame's already-quantized parameters (gains, LPC, LTP)
//! and the target signal at the internal rate, choose the §4.2.7.8
//! excitation `e_raw[]` so that the DECODER's reconstruction tracks
//! the target. §5.2.3.8's spectral noise shaping and delayed-decision
//! search are encoder freedoms this implementation trades away; what
//! it keeps is the essential closed-loop structure: each sample's
//! pulse is chosen against the prediction the decoder will actually
//! form from the previously chosen (quantized) samples, so
//! quantisation error does not accumulate through the synthesis
//! recursion.
//!
//! Per subframe:
//!
//!  1. Probe the real §4.2.7.9.1 LTP synthesis with an all-zero
//!     excitation. Because the voiced residual recursion is linear in
//!     the excitation, the probe yields the "zero-input response"
//!     `res_zero[i]` (rewhitened lookback + LTP ringing), and the
//!     actual residual is `res[i] = res_zero[i] + D[i]` with
//!     `D[i] = e_Q23[i]/2^23 + sum_k b_Q7[k]/128 * D[i-lag+2-k]`
//!     (`D = 0` in the lookback region) — no duplicate rewhitening.
//!  2. Walk the subframe sample by sample: form the decoder's LPC
//!     prediction from the (quantized) local history seeded by the
//!     real [`LpcSynthState`], derive the excitation value that would
//!     land the output on the target, and round it to the nearest
//!     representable `e_raw` — accounting for the §4.2.7.8.6 LCG sign
//!     inversion, whose flip decision is a deterministic function of
//!     the seed state at that sample.
//!  3. Feed the chosen excitation through the real
//!     [`ltp_synthesis_subframe`](crate::silk_ltp_synth::ltp_synthesis_subframe) / [`lpc_synthesis_subframe`] /
//!     [`ltp_synth_commit_subframe`] chain so the carried decoder
//!     state is authoritative (bit-identical to a decoder walking the
//!     produced bitstream).
//!
//! Magnitudes are capped at 1024 per sample, which guarantees every
//! 16-sample shell block satisfies the Table 46 pre-LSB pulse cap
//! with at most 10 extra LSBs (`16 * 1024 >> 10 = 16`); the per-block
//! LSB counts are derived afterwards as the smallest depth that fits,
//! and the §4.2.7.8.1 rate level is chosen by scratch-encoding the
//! excitation at all nine levels and keeping the smallest.
//!
//! All truth is taken from RFC 6716 §4.2.7.8 / §4.2.7.9 / §5.2.3.8.
//! No external library source is consulted.

use crate::Error;
use crate::silk_excitation::{
    Excitation, ExcitationConfig, ExcitationSymbols, SHELL_BLOCK_SAMPLES, SilkFrameSize,
    quantization_offset_q23, shell_block_count,
};
use crate::silk_frame::{QuantizationOffsetType, SignalType};
use crate::silk_lpc_synth::{LpcSynthState, lpc_synthesis_subframe, subframe_samples};
use crate::silk_ltp::{LTP_FILTER_TAPS, LTP_MAX_SUBFRAMES};
use crate::silk_ltp_synth::{
    LtpSynthState, LtpSynthSubframe, ltp_lookback, ltp_synth_commit_subframe,
};
use crate::toc::Bandwidth;

/// Per-sample excitation magnitude cap: keeps every shell block
/// encodable (`16 * 1024 >> 10 = 16` pre-LSB pulses max).
pub const MAX_PULSE_MAGNITUDE: i32 = 1024;

/// The voiced-frame LTP parameters the quantiser needs (all already
/// quantized to decoder-identical values).
#[derive(Debug, Clone, Copy)]
pub struct LtpFrameParams {
    /// Decoded per-subframe pitch lags.
    pub pitch_lags: [i32; LTP_MAX_SUBFRAMES],
    /// Decoder-identical Q7 taps per subframe.
    pub taps_q7: [[i8; LTP_FILTER_TAPS]; LTP_MAX_SUBFRAMES],
    /// §4.2.7.6.3 Q14 LTP scaling in force for this frame.
    pub ltp_scaling_q14: u16,
}

/// Rate-control knobs of the §5.2.3.8 pulse decisions — the encoder
/// freedoms the SILK-layer rate control drives. The default is the
/// pure closed-loop tracker (full quality, prior behaviour).
///
/// The pure closed loop spends roughly one pulse per sample
/// cancelling its own previous rounding noise — and the resonant
/// §4.2.7.9 synthesis recursion amplifies that noise back into every
/// following decision — so coarsening the §4.2.7.4 gains alone
/// cannot push the coded pulse rate below the noise-chasing
/// equilibrium. §5.2.3.8's noise shaping quantizer names the two
/// mechanisms that break it (per §5.2.3.9 adjusted "in an iterative
/// loop" for rate control):
///
/// * `lambda_pulses` — the linear rate penalty on each pulse
///   decision: candidate `q` costs `(r − q)² + λ·|q|` (in pulse
///   units), so noise-level corrections quantize to zero while large
///   signal-driven residuals still code (see `choose_pulse`).
/// * `a_syn` — the §5.2.3.3 synthesis-shaping coefficients (the
///   quantized predictor bandwidth-expanded by `g_syn`). When
///   present, each pulse target ADDS the a_syn-filtered quantized
///   history: the reconstruction then satisfies
///   `xq ≈ (1/Wsyn)(target) + (1/Wsyn)(gain·ε)`, i.e. the coded
///   signal re-colors the (Wana-prefiltered) target through the
///   stable chirped synthesis filter and the quantization noise is
///   shaped by the same stable `1/Wsyn` — no resonant noise chase,
///   because the §4.2.7.9 predictions cancel identically between
///   the pulse target and the reconstruction. The caller passes the
///   `Wana`-prefiltered signal as `target` in this mode (§5.2.3.7).
///   `None` = the pure closed-loop tracker on the raw target.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PulseRateControl {
    /// Linear per-pulse rate penalty λ, in pulse units (`>= 0`).
    pub lambda_pulses: f32,
    /// §5.2.3.3 synthesis-shaping coefficients (`a_syn[k]` applied to
    /// the quantized history at delay `k + 1`), or `None` for the
    /// pure closed loop.
    pub a_syn: Option<Vec<f32>>,
}

/// Result of quantizing one SILK frame's excitation.
#[derive(Debug, Clone, PartialEq)]
pub struct ExcitationQuantized {
    /// Signed excitation values, one per coded sample (padded with
    /// zeros to `16 * shell_blocks` — the 10 ms MB case codes 128
    /// samples for a 120-sample frame).
    pub e_raw: Vec<i32>,
    /// Per-shell-block extra-LSB counts (smallest depth that fits the
    /// Table 46 pulse cap).
    pub lsb_counts: Vec<u8>,
    /// §4.2.7.8.1 rate level chosen by measured size.
    pub rate_level: u8,
    /// The reconstruction the decoder will produce for this frame
    /// (from the real §4.2.7.9 synthesis chain).
    pub reconstructed: Vec<f32>,
    /// The §4.2.7.8.6 excitation the decoder derives from the coded
    /// values (Q23, one per frame sample).
    pub e_q23: Vec<i32>,
    /// Measured whole-frame rate/distortion cost: the sum of the
    /// per-sample `(recon − want)² + λ·|e_raw|` quantizer costs (Q23²
    /// units — see `choose_pulse`'s cost). Comparable across
    /// quantizer variants run on the same frame (the §5.2.3.8
    /// delayed-decision election's measure).
    pub rd_q23: f64,
}

/// Quantize one SILK frame's excitation closed-loop against `target`.
///
/// * `gains_q16` — per-subframe DEQUANTIZED §4.2.7.4 gains (from
///   [`crate::silk_gains::SubframeGains::dequant_q16`]).
/// * `a_q12` — the §4.2.7.5.8 stabilised Q12 predictor used for every
///   subframe (this encoder always signals `w_Q2 = 4`, so there is no
///   first-half filter).
/// * `ltp` — `Some` iff `signal_type == Voiced`.
/// * `target` — the frame's target signal at the internal rate
///   (`num_subframes * subframe_samples(bandwidth)` samples).
/// * `rate` — the [`PulseRateControl`] knobs
///   ([`PulseRateControl::default`] = the pure closed-loop tracker;
///   see that type for the low-rate behaviour).
/// * `ltp_state` / `lpc_state` — the carried §4.2.7.9 histories;
///   updated through the real synthesis functions so they end the
///   frame exactly as a decoder's would.
#[allow(clippy::too_many_arguments)]
pub fn quantize_excitation_frame(
    bandwidth: Bandwidth,
    frame_size: SilkFrameSize,
    signal_type: SignalType,
    qoff_type: QuantizationOffsetType,
    lcg_seed: u8,
    gains_q16: &[u32],
    a_q12: &[i32],
    ltp: Option<&LtpFrameParams>,
    target: &[f32],
    rate: &PulseRateControl,
    ltp_state: &mut LtpSynthState,
    lpc_state: &mut LpcSynthState,
) -> Result<ExcitationQuantized, Error> {
    let n = subframe_samples(bandwidth)?;
    let num_subframes = match frame_size {
        SilkFrameSize::TenMs => 2usize,
        SilkFrameSize::TwentyMs => 4usize,
    };
    let frame_len = n * num_subframes;
    if lcg_seed > 3
        || gains_q16.len() != num_subframes
        || target.len() != frame_len
        || (signal_type == SignalType::Voiced) != ltp.is_some()
    {
        return Err(Error::MalformedPacket);
    }
    let d_lpc = lpc_state.d_lpc();
    if a_q12.len() != d_lpc {
        return Err(Error::MalformedPacket);
    }
    let a_i16: Vec<i16> = a_q12
        .iter()
        .map(|&c| c.clamp(i16::MIN as i32, i16::MAX as i32) as i16)
        .collect();
    let a_f: Vec<f32> = a_i16.iter().map(|&c| c as f32 / 4096.0).collect();

    let offset_q23 = quantization_offset_q23(signal_type, qoff_type);
    let mut seed: u32 = lcg_seed as u32;
    let mut e_raw_all: Vec<i32> = Vec::with_capacity(frame_len);
    let mut e_q23_all: Vec<i32> = Vec::with_capacity(frame_len);
    let mut reconstructed = vec![0.0f32; frame_len];
    let mut rd_q23 = 0.0f64;

    if rate
        .a_syn
        .as_ref()
        .is_some_and(|a_syn| a_syn.len() != d_lpc)
    {
        return Err(Error::MalformedPacket);
    }
    ltp_state.start_frame();

    for s in 0..num_subframes {
        let gain_q16 = gains_q16[s];
        let gain_f = gain_q16 as f32 / 65536.0;
        let inv_gain = 65536.0 / gain_q16 as f32;
        let (pitch_lag, b_q7) = match ltp {
            Some(p) => (p.pitch_lags[s], p.taps_q7[s]),
            None => (1i32, [0i8; LTP_FILTER_TAPS]),
        };
        let cfg = LtpSynthSubframe {
            bandwidth,
            signal_type,
            frame_size,
            subframe_index: s as u8,
            gain_q16,
            pitch_lag,
            b_q7,
            ltp_scaling_q14: ltp.map(|p| p.ltp_scaling_q14).unwrap_or(0),
            a_q12: &a_i16,
            lsf_interp_used: false,
        };

        // Step 1: zero-input response of the LTP stage (res_zero).
        // The rewhitened lookback also serves step 3 (the state does
        // not move in between).
        let lookback = ltp_lookback(ltp_state, cfg)?;
        let zeros = vec![0i32; n];
        let mut res_zero = vec![0.0f32; n];
        lookback.synthesize(&zeros, &mut res_zero)?;

        // Step 2: per-sample closed-loop pulse decisions.
        let b_f: [f32; LTP_FILTER_TAPS] = core::array::from_fn(|k| b_q7[k] as f32 / 128.0);
        let voiced = signal_type == SignalType::Voiced;
        // Local unclamped-lpc history: seeded from the carried state
        // (oldest first), extended as we produce samples.
        let mut lpc_local: Vec<f32> = lpc_state.history().to_vec();
        let hist_len = lpc_local.len();
        // Excitation-delta history for the LTP recursion (local
        // subframe coordinates; lookback is zero by definition).
        let mut delta = vec![0.0f32; n];
        let mut e_sub = vec![0i32; n];

        for i in 0..n {
            // LTP part: res_base = res_zero + delta ringing.
            let mut res_base = res_zero[i];
            if voiced {
                for (k, &bf) in b_f.iter().enumerate() {
                    let src = i as i32 - pitch_lag + 2 - k as i32;
                    if src >= 0 {
                        res_base += delta[src as usize] * bf;
                    }
                }
            }
            // LPC prediction from the quantized local history, and
            // — in shaped mode — the §5.2.3.8 n_AR synthesis-shaping
            // feedback of that same history (see
            // [`PulseRateControl::a_syn`]).
            let mut lpc_pred = 0.0f32;
            let mut n_ar = 0.0f32;
            // lpc[i - k - 1] sits at local index hist_len + i - k - 1.
            let recent = &lpc_local[hist_len + i - d_lpc..hist_len + i];
            match &rate.a_syn {
                Some(a_syn) => {
                    for (k, (&af, &sf)) in a_f.iter().zip(a_syn.iter()).enumerate() {
                        let past = recent[d_lpc - 1 - k];
                        lpc_pred += past * af;
                        n_ar += past * sf;
                    }
                }
                None => {
                    for (k, &af) in a_f.iter().enumerate() {
                        lpc_pred += recent[d_lpc - 1 - k] * af;
                    }
                }
            }

            // Desired residual and excitation target (Q23). In
            // shaped mode the target signal is the Wana-prefiltered
            // input and n_AR re-colors it through 1/Wsyn.
            let desired_res = (target[s * n + i] + n_ar - lpc_pred) * inv_gain;
            let e_target_q23 = (desired_res - res_base) * 8_388_608.0;

            // §4.2.7.8.6 LCG: the flip decision precedes the e_raw
            // choice; the seed update after depends on it.
            seed = seed.wrapping_mul(196_314_165).wrapping_add(907_633_515);
            let flip = (seed & 0x8000_0000) != 0;
            let want = if flip { -e_target_q23 } else { e_target_q23 };
            let e_raw = choose_pulse(want, offset_q23, rate.lambda_pulses);
            rd_q23 += f64::from(pulse_cost(
                e_raw,
                want,
                offset_q23,
                256.0 * 256.0 * rate.lambda_pulses.max(0.0),
            ));
            seed = seed.wrapping_add(e_raw as u32);

            // Decoder-identical reconstruction of this sample's e_Q23.
            let sign_e = match e_raw.cmp(&0) {
                core::cmp::Ordering::Less => -1,
                core::cmp::Ordering::Greater => 1,
                core::cmp::Ordering::Equal => 0,
            };
            let mut e_q23 = (e_raw << 8) - sign_e * 20 + offset_q23;
            if flip {
                e_q23 = -e_q23;
            }

            // Advance the local decoder mirror.
            let e_f = e_q23 as f32 / 8_388_608.0;
            delta[i] = e_f + (res_base - res_zero[i]);
            let res_i = res_base + e_f;
            let lpc_i = gain_f * res_i + lpc_pred;
            lpc_local.push(lpc_i);
            e_sub[i] = e_raw;
            e_q23_all.push(e_q23);
        }

        // Step 3: authoritative state update through the real chain.
        let mut res_actual = vec![0.0f32; n];
        lookback.synthesize(&e_q23_all[s * n..(s + 1) * n], &mut res_actual)?;
        let mut out_sub = vec![0.0f32; n];
        let lpc_unclamped = lpc_synthesis_subframe(
            bandwidth,
            lpc_state,
            &res_actual,
            gain_q16,
            &a_i16,
            &mut out_sub,
        )?;
        ltp_synth_commit_subframe(ltp_state, &out_sub, &lpc_unclamped)?;
        reconstructed[s * n..(s + 1) * n].copy_from_slice(&out_sub);
        e_raw_all.extend_from_slice(&e_sub);
    }

    // Pad to whole shell blocks (10 ms MB codes 128 samples for a
    // 120-sample frame; the §4.2.7.8 tail is discarded by synthesis).
    let shell_blocks = shell_block_count(bandwidth, frame_size)?;
    e_raw_all.resize(shell_blocks * SHELL_BLOCK_SAMPLES, 0);

    let (lsb_counts, rate_level) = finish_excitation_symbols(
        bandwidth,
        frame_size,
        signal_type,
        qoff_type,
        lcg_seed,
        &e_raw_all,
    )?;

    Ok(ExcitationQuantized {
        e_raw: e_raw_all,
        lsb_counts,
        rate_level,
        reconstructed,
        e_q23: e_q23_all,
        rd_q23,
    })
}

/// Derive the per-shell-block extra-LSB depths and the measured-size
/// §4.2.7.8.1 rate level for a whole frame's `e_raw` (shared by the
/// single-state and delayed-decision quantizers). `e_raw_all` must
/// already be padded to whole shell blocks.
pub(crate) fn finish_excitation_symbols(
    bandwidth: Bandwidth,
    frame_size: SilkFrameSize,
    signal_type: SignalType,
    qoff_type: QuantizationOffsetType,
    lcg_seed: u8,
    e_raw_all: &[i32],
) -> Result<(Vec<u8>, u8), Error> {
    let shell_blocks = shell_block_count(bandwidth, frame_size)?;
    if e_raw_all.len() != shell_blocks * SHELL_BLOCK_SAMPLES {
        return Err(Error::MalformedPacket);
    }
    // Per-block LSB depth: smallest L with sum(mag >> L) <= 16.
    let mut lsb_counts = vec![0u8; shell_blocks];
    for (block, slot) in lsb_counts.iter_mut().enumerate() {
        let base = block * SHELL_BLOCK_SAMPLES;
        let mut l = 0u8;
        loop {
            let sum: u32 = e_raw_all[base..base + SHELL_BLOCK_SAMPLES]
                .iter()
                .map(|&v| v.unsigned_abs() >> l)
                .sum();
            if sum <= 16 {
                break;
            }
            l += 1;
            if l > 10 {
                // Unreachable with the magnitude cap; defend anyway.
                return Err(Error::MalformedPacket);
            }
        }
        *slot = l;
    }

    // Rate level by measured size over the nine §4.2.7.8.1 choices.
    let ex_cfg = ExcitationConfig {
        bandwidth,
        frame_size,
        signal_type,
        qoff_type,
        lcg_seed,
    };
    let rate_level = Excitation::smallest_rate_level(
        ex_cfg,
        &ExcitationSymbols {
            rate_level: 0,
            lsb_counts: &lsb_counts,
            e_raw: e_raw_all,
        },
    )?;
    Ok((lsb_counts, rate_level))
}

/// Pick the `e_raw` minimizing the rate-penalized cost
/// `(recon − want)² + λ·|e_raw|` (the §5.2.3.8 quantizer's
/// rate/distortion measure, in Q23² with `λ = 256²·lambda_pulses`),
/// where the §4.2.7.8.6 pre-flip reconstruction is
/// `(e_raw << 8) - sign(e_raw)*20 + offset` (Q23). The linear
/// magnitude penalty widens the zero region and shifts every
/// boundary toward zero by `λ/2` pulses; the resulting per-sample
/// bias is safe because the shaped feedback loop (see
/// [`PulseRateControl::shape_gain`]) is damped. `lambda_pulses == 0`
/// reduces to nearest-reconstruction rounding. The cost is convex in
/// `e_raw` on each side of zero, so the floor/ceiling of the
/// unpenalized and the λ-shifted estimates, plus zero, cover the
/// optimum.
fn choose_pulse(want: f32, offset_q23: i32, lambda_pulses: f32) -> i32 {
    let est = (want - offset_q23 as f32) / 256.0;
    let lo = floor_i32(est);
    let lambda = 256.0 * 256.0 * lambda_pulses.max(0.0);
    // λ shifts the optimum toward zero by λ/(2·256²) pulses.
    let shift = 0.5 * lambda_pulses.max(0.0) * if est >= 0.0 { 1.0 } else { -1.0 };
    let lo_s = floor_i32(est - shift);
    let mut best = (0i32, pulse_cost(0, want, offset_q23, lambda));
    for cand in [lo, lo + 1, lo_s, lo_s + 1] {
        let c = cand.clamp(-MAX_PULSE_MAGNITUDE, MAX_PULSE_MAGNITUDE);
        let cost = pulse_cost(c, want, offset_q23, lambda);
        if cost < best.1 {
            best = (c, cost);
        }
    }
    best.0
}

/// The best and second-best `e_raw` candidates under the same
/// rate-penalized cost as `choose_pulse` — the two quantization
/// level candidates each §5.2.3.8 delayed-decision state forks on
/// (the reference listing's `q1` / `q2` pair, generalized to the
/// λ-shifted candidate set). Returns `[(e_raw, cost); 2]` with
/// distinct values, best first.
#[inline]
pub(crate) fn choose_pulse_pair(want: f32, offset_q23: i32, lambda_pulses: f32) -> [(i32, f32); 2] {
    let est = (want - offset_q23 as f32) / 256.0;
    let lo = floor_i32(est);
    let lambda = 256.0 * 256.0 * lambda_pulses.max(0.0);
    let shift = 0.5 * lambda_pulses.max(0.0) * if est >= 0.0 { 1.0 } else { -1.0 };
    let lo_s = floor_i32(est - shift);
    let mut best = (0i32, pulse_cost(0, want, offset_q23, lambda));
    let mut second: Option<(i32, f32)> = None;
    for cand in [lo, lo + 1, lo_s, lo_s + 1, lo - 1, lo + 2] {
        let c = cand.clamp(-MAX_PULSE_MAGNITUDE, MAX_PULSE_MAGNITUDE);
        if c == best.0 || second.is_some_and(|(s, _)| s == c) {
            continue;
        }
        let cost = pulse_cost(c, want, offset_q23, lambda);
        if cost < best.1 {
            second = Some(best);
            best = (c, cost);
        } else if second.is_none_or(|(_, sc)| cost < sc) {
            second = Some((c, cost));
        }
    }
    // `second` is always filled: the candidate list holds at least
    // two distinct values besides zero.
    let second = second.unwrap_or((best.0 + 1, f32::INFINITY));
    [best, second]
}

/// `x.floor() as i32` (saturating, NaN to 0) without the libm call:
/// truncate, then step down when the truncation rounded up.
#[inline]
fn floor_i32(x: f32) -> i32 {
    let t = x as i32;
    if (t as f32) > x {
        t.saturating_sub(1)
    } else {
        t
    }
}

#[inline]
pub(crate) fn pulse_cost(e_raw: i32, want: f32, offset_q23: i32, lambda: f32) -> f32 {
    let sign_e = match e_raw.cmp(&0) {
        core::cmp::Ordering::Less => -1,
        core::cmp::Ordering::Greater => 1,
        core::cmp::Ordering::Equal => 0,
    };
    let r = (e_raw << 8) - sign_e * 20 + offset_q23;
    let err = r as f32 - want;
    err * err + lambda * e_raw.unsigned_abs() as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::range_decoder::RangeDecoder;
    use crate::range_encoder::RangeEncoder;
    use crate::silk_lsf_recon::cb1_q8;
    use crate::silk_lsf_to_lpc::LpcQ17;
    use crate::silk_ltp::ltp_filter_taps_q7;
    use crate::silk_ltp_synth::ltp_synthesis_subframe;

    #[test]
    fn floor_i32_matches_floor_cast() {
        let mut probes = vec![
            0.0f32,
            -0.0,
            0.5,
            -0.5,
            1.0,
            -1.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            f32::MIN,
            f32::MIN_POSITIVE,
            -f32::MIN_POSITIVE,
            2_147_483_648.0,
            -2_147_483_648.0,
            -2_147_483_904.0,
            16_777_217.0,
            -8_388_607.5,
        ];
        let mut x = 0x1234_5678u32;
        for _ in 0..200_000 {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let v = f32::from_bits(x);
            probes.push(v);
            probes.push((x as i32) as f32 / 4096.0);
        }
        for v in probes {
            assert_eq!(floor_i32(v), v.floor() as i32, "{v}");
        }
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

    fn wb_codebook_lpc(i1: u8) -> Vec<i32> {
        let cb = cb1_q8(Bandwidth::Wb, i1).unwrap();
        let nlsf: Vec<i16> = cb.iter().map(|&v| (v as i16) << 7).collect();
        LpcQ17::from_nlsf(Bandwidth::Wb, &nlsf)
            .unwrap()
            .range_limited()
            .prediction_gain_limited()
            .a_q12()
            .to_vec()
    }

    /// Unvoiced closed-loop tracking: a lowpass-ish target through a
    /// real codebook LPC filter reconstructs with a healthy SNR, and
    /// the produced e_raw survives the real §4.2.7.8 wire encode with
    /// a decoder-identical e_Q23.
    #[test]
    fn unvoiced_tracks_target_and_roundtrips_wire() {
        let bw = Bandwidth::Wb;
        let n = subframe_samples(bw).unwrap();
        let a_q12 = wb_codebook_lpc(7);
        let mut ltp_state = LtpSynthState::new(bw).unwrap();
        let mut lpc_state = LpcSynthState::new(bw).unwrap();

        // Smooth deterministic target, |x| < 0.2.
        let target: Vec<f32> = (0..4 * n)
            .map(|i| {
                let t = i as f32;
                0.12 * (t * 0.05).sin() + 0.06 * (t * 0.013).sin()
            })
            .collect();
        // Gain sized so pulses land in the ±2..3 range.
        let gains = [40_000_000u32; 4];

        let q = quantize_excitation_frame(
            bw,
            SilkFrameSize::TwentyMs,
            SignalType::Unvoiced,
            QuantizationOffsetType::Low,
            0,
            &gains,
            &a_q12,
            None,
            &target,
            &PulseRateControl::default(),
            &mut ltp_state,
            &mut lpc_state,
        )
        .unwrap();

        let snr = snr_db(&target, &q.reconstructed);
        assert!(snr > 12.0, "unvoiced SNR too low: {snr} dB");

        // Wire roundtrip: encode + decode the excitation and compare
        // e_Q23 with a from-scratch synthesis over the decoded values.
        let ex_cfg = ExcitationConfig {
            bandwidth: bw,
            frame_size: SilkFrameSize::TwentyMs,
            signal_type: SignalType::Unvoiced,
            qoff_type: QuantizationOffsetType::Low,
            lcg_seed: 0,
        };
        let mut re = RangeEncoder::new();
        let symbols = ExcitationSymbols {
            rate_level: q.rate_level,
            lsb_counts: &q.lsb_counts,
            e_raw: &q.e_raw,
        };
        let enc = Excitation::encode(&mut re, ex_cfg, &symbols).unwrap();
        let bytes = re.finish();
        let mut rd = RangeDecoder::new(&bytes);
        let dec = Excitation::decode(&mut rd, ex_cfg).unwrap();
        assert_eq!(enc.e_q23(), dec.e_q23());

        // Re-synthesize from the decoded excitation on fresh states:
        // must match the quantiser's predicted reconstruction.
        let mut ltp2 = LtpSynthState::new(bw).unwrap();
        let mut lpc2 = LpcSynthState::new(bw).unwrap();
        let a_i16: Vec<i16> = a_q12.iter().map(|&c| c as i16).collect();
        ltp2.start_frame();
        let mut out_all = Vec::new();
        for (s, &gain) in gains.iter().enumerate() {
            let cfg = LtpSynthSubframe {
                bandwidth: bw,
                signal_type: SignalType::Unvoiced,
                frame_size: SilkFrameSize::TwentyMs,
                subframe_index: s as u8,
                gain_q16: gain,
                pitch_lag: 1,
                b_q7: [0; LTP_FILTER_TAPS],
                ltp_scaling_q14: 0,
                a_q12: &a_i16,
                lsf_interp_used: false,
            };
            let mut res = vec![0.0f32; n];
            ltp_synthesis_subframe(&ltp2, cfg, &dec.e_q23()[s * n..(s + 1) * n], &mut res).unwrap();
            let mut out = vec![0.0f32; n];
            let lpc_unclamped =
                lpc_synthesis_subframe(bw, &mut lpc2, &res, gain, &a_i16, &mut out).unwrap();
            ltp_synth_commit_subframe(&mut ltp2, &out, &lpc_unclamped).unwrap();
            out_all.extend_from_slice(&out);
        }
        for (a, b) in out_all.iter().zip(q.reconstructed.iter()) {
            assert!((a - b).abs() < 1e-6, "{a} vs {b}");
        }
    }

    /// Voiced closed-loop: a periodic target with real LTP taps
    /// reconstructs with a healthy SNR, across all four LCG seeds
    /// (the flip compensation must be seed-agnostic).
    #[test]
    fn voiced_tracks_target_for_all_seeds() {
        let bw = Bandwidth::Wb;
        let n = subframe_samples(bw).unwrap();
        let a_q12 = wb_codebook_lpc(12);
        let taps = ltp_filter_taps_q7(1, 3).unwrap();
        let ltp = LtpFrameParams {
            pitch_lags: [80; LTP_MAX_SUBFRAMES],
            taps_q7: [taps; LTP_MAX_SUBFRAMES],
            ltp_scaling_q14: 15565,
        };
        let target: Vec<f32> = (0..4 * n)
            .map(|i| {
                let t = i as f32;
                0.25 * (t * core::f32::consts::TAU / 80.0).sin()
            })
            .collect();
        let gains = [30_000_000u32; 4];

        for seed in 0..=3u8 {
            let mut ltp_state = LtpSynthState::new(bw).unwrap();
            let mut lpc_state = LpcSynthState::new(bw).unwrap();
            let q = quantize_excitation_frame(
                bw,
                SilkFrameSize::TwentyMs,
                SignalType::Voiced,
                QuantizationOffsetType::Low,
                seed,
                &gains,
                &a_q12,
                Some(&ltp),
                &target,
                &PulseRateControl::default(),
                &mut ltp_state,
                &mut lpc_state,
            )
            .unwrap();
            let snr = snr_db(&target, &q.reconstructed);
            assert!(snr > 12.0, "seed {seed}: voiced SNR too low: {snr} dB");
        }
    }

    /// Shell-block encodability: even a pathological full-scale step
    /// target produces blocks that Excitation::encode accepts.
    #[test]
    fn pathological_target_stays_encodable() {
        let bw = Bandwidth::Nb;
        let n = subframe_samples(bw).unwrap();
        let a_q12 = vec![0i32; 10];
        let mut ltp_state = LtpSynthState::new(bw).unwrap();
        let mut lpc_state = LpcSynthState::new(bw).unwrap();
        // Full-scale alternating target with the smallest gain: wants
        // enormous pulses; the cap + LSB depths must keep it legal.
        let target: Vec<f32> = (0..4 * n)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let gains = [81_920u32; 4]; // minimum §4.2.7.4 gain
        let q = quantize_excitation_frame(
            bw,
            SilkFrameSize::TwentyMs,
            SignalType::Unvoiced,
            QuantizationOffsetType::Low,
            2,
            &gains,
            &a_q12,
            None,
            &target,
            &PulseRateControl::default(),
            &mut ltp_state,
            &mut lpc_state,
        )
        .unwrap();
        assert!(q.e_raw.iter().all(|&v| v.abs() <= MAX_PULSE_MAGNITUDE));
        let ex_cfg = ExcitationConfig {
            bandwidth: bw,
            frame_size: SilkFrameSize::TwentyMs,
            signal_type: SignalType::Unvoiced,
            qoff_type: QuantizationOffsetType::Low,
            lcg_seed: 2,
        };
        let mut re = RangeEncoder::new();
        let symbols = ExcitationSymbols {
            rate_level: q.rate_level,
            lsb_counts: &q.lsb_counts,
            e_raw: &q.e_raw,
        };
        assert!(Excitation::encode(&mut re, ex_cfg, &symbols).is_ok());
    }

    /// 10 ms MB: 120-sample frame, 128-sample (8-block) excitation —
    /// the pad must appear and stay zero.
    #[test]
    fn ten_ms_mb_pads_to_shell_blocks() {
        let bw = Bandwidth::Mb;
        let n = subframe_samples(bw).unwrap();
        let a_q12 = vec![0i32; 10];
        let mut ltp_state = LtpSynthState::new(bw).unwrap();
        let mut lpc_state = LpcSynthState::new(bw).unwrap();
        let target: Vec<f32> = (0..2 * n).map(|i| 0.05 * (i as f32 * 0.07).sin()).collect();
        let gains = [20_000_000u32; 2];
        let q = quantize_excitation_frame(
            bw,
            SilkFrameSize::TenMs,
            SignalType::Unvoiced,
            QuantizationOffsetType::Low,
            0,
            &gains,
            &a_q12,
            None,
            &target,
            &PulseRateControl::default(),
            &mut ltp_state,
            &mut lpc_state,
        )
        .unwrap();
        assert_eq!(q.e_raw.len(), 128);
        assert!(q.e_raw[120..].iter().all(|&v| v == 0));
    }

    #[test]
    fn rejects_mismatched_args() {
        let bw = Bandwidth::Nb;
        let n = subframe_samples(bw).unwrap();
        let a_q12 = vec![0i32; 10];
        let mut ltp_state = LtpSynthState::new(bw).unwrap();
        let mut lpc_state = LpcSynthState::new(bw).unwrap();
        let target = vec![0.0f32; 4 * n];
        // Voiced without LTP params.
        assert!(
            quantize_excitation_frame(
                bw,
                SilkFrameSize::TwentyMs,
                SignalType::Voiced,
                QuantizationOffsetType::Low,
                0,
                &[100_000; 4],
                &a_q12,
                None,
                &target,
                &PulseRateControl::default(),
                &mut ltp_state,
                &mut lpc_state,
            )
            .is_err()
        );
        // Bad seed.
        assert!(
            quantize_excitation_frame(
                bw,
                SilkFrameSize::TwentyMs,
                SignalType::Unvoiced,
                QuantizationOffsetType::Low,
                4,
                &[100_000; 4],
                &a_q12,
                None,
                &target,
                &PulseRateControl::default(),
                &mut ltp_state,
                &mut lpc_state,
            )
            .is_err()
        );
    }
}
