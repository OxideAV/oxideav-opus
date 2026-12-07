//! SILK lost-frame handling: concealment, comfort noise and the
//! concealed-to-decoded seam, in the fixed-point arithmetic of the
//! normative decoder (the RFC 6716 Appendix A listing: `silk_PLC`,
//! `silk_PLC_glue_frames`, `silk_CNG`).
//!
//! RFC 6716 §4.4 leaves concealment to the implementation, but a
//! decoder's choice is not free of consequences for the frames that
//! follow: the concealed samples enter the long-term prediction
//! history and the short-term filter state, the first decoded frame
//! after a gap is faded in against the concealed energy, and a frame
//! of at most one byte (a DTX slot) is concealed too. Running the
//! normative decoder's own procedure at the internal SILK rate keeps
//! every one of those states where an encoder that was tuned against
//! that decoder expects it, and makes SILK output across DTX and loss
//! bit-identical to the listing's.
//!
//! The three pieces, in the order the listing's `silk_decode_frame`
//! runs them on every frame:
//!
//! 1. [`PlcState`] — after a decoded frame, remember what is needed to
//!    extrapolate (`silk_PLC_update`); for a lost frame, extrapolate
//!    (`silk_PLC_conceal`): the previous excitation as a noise source,
//!    a single-tap long-term predictor at the last pitch lag with a
//!    slowly growing lag and decaying gain, through the previous
//!    short-term filter (slightly bandwidth-expanded).
//! 2. [`PlcState::glue`] — after a gap, fade the first decoded frame
//!    in from the concealed energy.
//! 3. [`CngState`] — track the spectrum and level of inactive frames;
//!    during a gap, add noise of that shape.

use crate::silk_decode_core::{
    inverse32_varq, lpc_analysis_filter, rshift_round, sat16, smlawb, smmul, smulbb, smulwb, smulww,
};
use crate::silk_frame::SignalType;
use crate::toc::Bandwidth;

const LTP_ORDER: usize = 5;
const MAX_LPC_ORDER: usize = 16;
const MAX_FRAME_LENGTH: usize = 320;
const MAX_SUB_FRAME_LENGTH: usize = 80;

/// Harmonic (long-term predictor) attenuation per subframe, Q15:
/// first lost frame, later lost frames (0.99, 0.95).
const HARM_ATT_Q15: [i32; 2] = [32440, 31130];
/// Noise-component attenuation per subframe after a voiced frame, Q15
/// (0.95, 0.8).
const RAND_ATTENUATE_V_Q15: [i32; 2] = [31130, 26214];
/// Noise-component attenuation per subframe after an unvoiced frame,
/// Q15 (0.99, 0.9).
const RAND_ATTENUATE_UV_Q15: [i32; 2] = [32440, 29491];
/// Bandwidth expansion of the concealment filter per lost frame
/// (0.99 in Q16).
const BWE_COEF_Q16: i32 = 64881;
/// Bandwidth expansion of the first decoded frame's filters after a
/// gap (Q16).
pub(crate) const BWE_AFTER_LOSS_Q16: i32 = 63570;
/// Pitch gain window for the start of a concealment, Q14 (0.7, 0.95).
const V_PITCH_GAIN_START_MIN_Q14: i32 = 11469;
const V_PITCH_GAIN_START_MAX_Q14: i32 = 15565;
/// Longest concealment pitch lag in milliseconds.
const MAX_PITCH_LAG_MS: i32 = 18;
/// Size of the excitation window the noise component draws from.
const RAND_BUF_SIZE: usize = 128;
/// Per-subframe growth of the concealment pitch lag (0.01 in Q16).
const PITCH_DRIFT_FAC_Q16: i32 = 655;
/// log2 of the inverse prediction gains between which the noise
/// component of an unvoiced concealment is scaled down.
const LOG2_INV_LPC_GAIN_HIGH_THRES: u32 = 3;
const LOG2_INV_LPC_GAIN_LOW_THRES: u32 = 8;
/// Comfort-noise smoothing factors (Q16) and excitation index mask.
const CNG_NLSF_SMTH_Q16: i32 = 16348;
const CNG_GAIN_SMTH_Q16: i32 = 4634;
const CNG_BUF_MASK_MAX: i32 = 255;

/// The listing's linear congruential generator (`silk_RAND`).
#[inline]
fn rand(seed: i32) -> i32 {
    seed.wrapping_mul(196_314_165).wrapping_add(907_633_515)
}

/// In-place chirp of a Q12 filter (`silk_bwexpander`).
pub(crate) fn bwexpander(ar: &mut [i16], mut chirp_q16: i32) {
    let d = ar.len();
    if d == 0 {
        return;
    }
    let chirp_minus_one_q16 = chirp_q16 - 65536;
    for a in ar.iter_mut().take(d - 1) {
        *a = rshift_round(chirp_q16.wrapping_mul(i32::from(*a)), 16) as i16;
        chirp_q16 += rshift_round(chirp_q16.wrapping_mul(chirp_minus_one_q16), 16);
    }
    ar[d - 1] = rshift_round(chirp_q16.wrapping_mul(i32::from(ar[d - 1])), 16) as i16;
}

/// Energy of `x` scaled to leave two leading zero bits, with the
/// applied right shift (`silk_sum_sqr_shift`). The scan mirrors the
/// listing step for step, including its re-visit of the pair on which
/// the first overflow was detected.
fn sum_sqr_shift(x: &[i16]) -> (i32, i32) {
    let sq = |v: i16| i32::from(v).wrapping_mul(i32::from(v));
    let mut nrg: i32 = 0;
    let mut shft: i32 = 0;
    let len = x.len() as isize - 1;
    let mut i: isize = 0;
    while i < len {
        nrg = nrg.wrapping_add(sq(x[i as usize]));
        nrg = nrg.wrapping_add(sq(x[i as usize + 1]));
        if nrg < 0 {
            nrg = ((nrg as u32) >> 2) as i32;
            shft = 2;
            break;
        }
        i += 2;
    }
    while i < len {
        let mut nrg_tmp = sq(x[i as usize]);
        nrg_tmp = nrg_tmp.wrapping_add(sq(x[i as usize + 1]));
        nrg = (nrg as u32).wrapping_add((nrg_tmp as u32) >> shft) as i32;
        if nrg < 0 {
            nrg = ((nrg as u32) >> 2) as i32;
            shft += 2;
        }
        i += 2;
    }
    if i == len {
        let nrg_tmp = sq(x[i as usize]);
        nrg = (nrg as u32).wrapping_add((nrg_tmp as u32) >> shft) as i32;
    }
    if (nrg as u32) & 0xC000_0000 != 0 {
        nrg = ((nrg as u32) >> 2) as i32;
        shft += 2;
    }
    (nrg, shft)
}

/// Square-root approximation (`silk_SQRT_APPROX`).
fn sqrt_approx(x: i32) -> i32 {
    if x <= 0 {
        return 0;
    }
    let lz = x.leading_zeros() as i32;
    let rot = 24 - lz;
    let rotated = if rot >= 0 {
        (x as u32).rotate_right(rot as u32)
    } else {
        (x as u32).rotate_left((-rot) as u32)
    };
    let frac_q7 = (rotated & 0x7f) as i32;
    let mut y: i32 = if lz & 1 != 0 { 32768 } else { 46214 };
    y >>= lz >> 1;
    smlawb(y, y, smulbb(213, frac_q7))
}

/// Inverse prediction gain of a Q12 filter in Q30, zero when the
/// filter is unstable (`silk_LPC_inverse_pred_gain`).
fn lpc_inverse_pred_gain(a_q12: &[i16]) -> i32 {
    const QA: u32 = 24;
    // 0.99975 in Q24.
    const A_LIMIT: i32 = 16_773_022;
    let order = a_q12.len();
    let mul32_frac_q = |a: i32, b: i32, q: u32| -> i32 {
        let p = i64::from(a) * i64::from(b);
        if q == 1 {
            ((p >> 1) + (p & 1)) as i32
        } else {
            (((p >> (q - 1)) + 1) >> 1) as i32
        }
    };
    let mut bufs = [[0i32; MAX_LPC_ORDER]; 2];
    let mut dc_resp: i32 = 0;
    let mut cur = order & 1;
    for (k, &a) in a_q12.iter().enumerate() {
        dc_resp += i32::from(a);
        bufs[cur][k] = i32::from(a) << (QA - 12);
    }
    if dc_resp >= 4096 {
        return 0;
    }
    let mut inv_gain_q30: i32 = 1 << 30;
    for k in (1..order).rev() {
        if bufs[cur][k] > A_LIMIT || bufs[cur][k] < -A_LIMIT {
            return 0;
        }
        let rc_q31 = (bufs[cur][k] << (31 - QA)).wrapping_neg();
        let rc_mult1_q30 = (1i32 << 30) - smmul(rc_q31, rc_q31);
        let mult2q = 32 - rc_mult1_q30.unsigned_abs().leading_zeros() as i32;
        let rc_mult2 = inverse32_varq(rc_mult1_q30, mult2q + 30);
        inv_gain_q30 = smmul(inv_gain_q30, rc_mult1_q30) << 2;
        let old = cur;
        cur = k & 1;
        for n in 0..k {
            let tmp = bufs[old][n].wrapping_sub(mul32_frac_q(bufs[old][k - n - 1], rc_q31, 31));
            bufs[cur][n] = mul32_frac_q(tmp, rc_mult2, mult2q as u32);
        }
    }
    if bufs[cur][0] > A_LIMIT || bufs[cur][0] < -A_LIMIT {
        return 0;
    }
    let rc_q31 = (bufs[cur][0] << (31 - QA)).wrapping_neg();
    let rc_mult1_q30 = (1i32 << 30) - smmul(rc_q31, rc_q31);
    smmul(inv_gain_q30, rc_mult1_q30) << 2
}

/// What a decoded frame leaves behind for the loss machinery.
pub(crate) struct DecodedFrameFacts<'a> {
    pub signal_type: SignalType,
    /// Subframe gains, Q16.
    pub gains_q16: &'a [i32],
    /// Subframe pitch lags (zeros for an unvoiced frame).
    pub pitch_l: &'a [i32],
    /// Subframe long-term predictor taps, Q14 (zeros when unvoiced).
    pub ltp_coef_q14: &'a [[i32; LTP_ORDER]],
    /// Second-half short-term filter, Q12.
    pub a_q12: &'a [i16],
    /// Long-term prediction state scaling, Q14 (zero when unvoiced).
    pub ltp_scale_q14: i32,
    /// Subframe length in samples.
    pub subfr_length: usize,
}

/// Concealment state (`silk_PLC_struct`).
#[derive(Debug, Clone)]
pub(crate) struct PlcState {
    pitch_l_q8: i32,
    ltp_coef_q14: [i16; LTP_ORDER],
    prev_lpc_q12: [i16; MAX_LPC_ORDER],
    last_frame_lost: bool,
    rand_seed: i32,
    rand_scale_q14: i16,
    conc_energy: i32,
    conc_energy_shift: i32,
    prev_ltp_scale_q14: i16,
    prev_gain_q16: [i32; 2],
    /// Internal rate (kHz) the state was last reset for (0: never).
    fs_khz: usize,
    nb_subfr: usize,
    subfr_length: usize,
}

impl PlcState {
    pub(crate) fn new() -> Self {
        Self {
            pitch_l_q8: 0,
            ltp_coef_q14: [0; LTP_ORDER],
            prev_lpc_q12: [0; MAX_LPC_ORDER],
            last_frame_lost: false,
            rand_seed: 0,
            rand_scale_q14: 0,
            conc_energy: 0,
            conc_energy_shift: 0,
            prev_ltp_scale_q14: 0,
            prev_gain_q16: [1 << 16; 2],
            fs_khz: 0,
            nb_subfr: 2,
            subfr_length: 20,
        }
    }

    /// `silk_PLC_Reset`, run by `silk_PLC` on its first call at an
    /// internal rate — at the start and after every internal-rate
    /// change, whether that call conceals or updates. Only the pitch
    /// lag, the two gains and the subframe geometry restart; the
    /// fade-in bookkeeping of a gap that straddles the change (the
    /// concealed energy, the "last frame lost" mark) and the noise
    /// generator carry on.
    fn arm(&mut self, frame_length: usize, fs_khz: usize) {
        if self.fs_khz != fs_khz {
            self.pitch_l_q8 = (frame_length as i32) << 7;
            self.prev_gain_q16 = [1 << 16; 2];
            self.subfr_length = 20;
            self.nb_subfr = 2;
            self.fs_khz = fs_khz;
        }
    }

    /// `silk_PLC_update`: remember the decoded frame's parameters.
    pub(crate) fn update(&mut self, f: &DecodedFrameFacts<'_>, fs_khz: usize) {
        let nb_subfr = f.gains_q16.len();
        self.arm(nb_subfr * f.subfr_length, fs_khz);
        let mut ltp_gain_q14: i32 = 0;
        if f.signal_type == SignalType::Voiced {
            let last_lag = f.pitch_l[nb_subfr - 1];
            let mut j = 0usize;
            while ((j * f.subfr_length) as i32) < last_lag {
                if j == nb_subfr {
                    break;
                }
                let taps = &f.ltp_coef_q14[nb_subfr - 1 - j];
                let temp: i32 = taps.iter().sum();
                if temp > ltp_gain_q14 {
                    ltp_gain_q14 = temp;
                    for (dst, &src) in self.ltp_coef_q14.iter_mut().zip(taps) {
                        *dst = src as i16;
                    }
                    self.pitch_l_q8 = f.pitch_l[nb_subfr - 1 - j] << 8;
                }
                j += 1;
            }
            self.ltp_coef_q14 = [0; LTP_ORDER];
            self.ltp_coef_q14[LTP_ORDER / 2] = ltp_gain_q14 as i16;
            if ltp_gain_q14 < V_PITCH_GAIN_START_MIN_Q14 {
                let scale_q10 = (V_PITCH_GAIN_START_MIN_Q14 << 10) / ltp_gain_q14.max(1);
                for c in &mut self.ltp_coef_q14 {
                    *c = (smulbb(i32::from(*c), scale_q10) >> 10) as i16;
                }
            } else if ltp_gain_q14 > V_PITCH_GAIN_START_MAX_Q14 {
                let scale_q14 = (V_PITCH_GAIN_START_MAX_Q14 << 14) / ltp_gain_q14.max(1);
                for c in &mut self.ltp_coef_q14 {
                    *c = (smulbb(i32::from(*c), scale_q14) >> 14) as i16;
                }
            }
        } else {
            self.pitch_l_q8 = smulbb(fs_khz as i32, 18) << 8;
            self.ltp_coef_q14 = [0; LTP_ORDER];
        }
        self.prev_lpc_q12[..f.a_q12.len()].copy_from_slice(f.a_q12);
        self.prev_ltp_scale_q14 = f.ltp_scale_q14 as i16;
        self.prev_gain_q16 = [f.gains_q16[nb_subfr - 2], f.gains_q16[nb_subfr - 1]];
        self.subfr_length = f.subfr_length;
        self.nb_subfr = nb_subfr;
    }

    /// `silk_PLC_conceal`: extrapolate one frame of `nb_subfr`
    /// subframes. Returns the samples and the final pitch lag.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn conceal(
        &mut self,
        nb_subfr: usize,
        subfr_length: usize,
        fs_khz: usize,
        lpc_order: usize,
        loss_cnt: i32,
        prev_signal_type: SignalType,
        first_frame_after_reset: bool,
        exc_q14: &[i32; MAX_FRAME_LENGTH],
        out_buf: &[i16],
        s_lpc_q14_buf: &mut [i32; MAX_LPC_ORDER],
    ) -> (Vec<i16>, i32) {
        let frame_length = nb_subfr * subfr_length;
        let ltp_mem_length = 20 * fs_khz;
        self.arm(frame_length, fs_khz);

        let prev_gain_q10 = [self.prev_gain_q16[0] >> 6, self.prev_gain_q16[1] >> 6];
        if first_frame_after_reset {
            self.prev_lpc_q12 = [0; MAX_LPC_ORDER];
        }

        // The quieter of the last two subframes' excitation is the
        // noise source.
        let psl = self.subfr_length;
        let mut exc_buf = [0i16; 2 * MAX_SUB_FRAME_LENGTH];
        for k in 0..2 {
            for i in 0..psl {
                let e = exc_q14[(i + (k + self.nb_subfr - 2) * psl).min(MAX_FRAME_LENGTH - 1)];
                exc_buf[k * psl + i] = sat16(smulww(e, prev_gain_q10[k]) >> 8);
            }
        }
        let (energy1, shift1) = sum_sqr_shift(&exc_buf[..psl]);
        let (energy2, shift2) = sum_sqr_shift(&exc_buf[psl..2 * psl]);
        let rand_off = if (energy1 >> shift2) < (energy2 >> shift1) {
            ((self.nb_subfr - 1) * psl).saturating_sub(RAND_BUF_SIZE)
        } else {
            (self.nb_subfr * psl).saturating_sub(RAND_BUF_SIZE)
        };

        let mut rand_scale_q14 = i32::from(self.rand_scale_q14);
        let att = loss_cnt.clamp(0, 1) as usize;
        let harm_gain_q15 = HARM_ATT_Q15[att];
        let voiced = prev_signal_type == SignalType::Voiced;
        let mut rand_gain_q15 = if voiced {
            RAND_ATTENUATE_V_Q15[att]
        } else {
            RAND_ATTENUATE_UV_Q15[att]
        };

        bwexpander(&mut self.prev_lpc_q12[..lpc_order], BWE_COEF_Q16);
        let a_q12 = self.prev_lpc_q12;

        if loss_cnt == 0 {
            rand_scale_q14 = 1 << 14;
            if voiced {
                for &b in &self.ltp_coef_q14 {
                    rand_scale_q14 = i32::from((rand_scale_q14 - i32::from(b)) as i16);
                }
                rand_scale_q14 = rand_scale_q14.max(3277);
                rand_scale_q14 = i32::from(
                    (smulbb(rand_scale_q14, i32::from(self.prev_ltp_scale_q14)) >> 14) as i16,
                );
            } else {
                let inv_gain_q30 = lpc_inverse_pred_gain(&self.prev_lpc_q12[..lpc_order]);
                let mut down_scale_q30 =
                    ((1i32 << 30) >> LOG2_INV_LPC_GAIN_HIGH_THRES).min(inv_gain_q30);
                down_scale_q30 = ((1i32 << 30) >> LOG2_INV_LPC_GAIN_LOW_THRES).max(down_scale_q30);
                down_scale_q30 <<= LOG2_INV_LPC_GAIN_HIGH_THRES;
                rand_gain_q15 = smulwb(down_scale_q30, rand_gain_q15) >> 14;
            }
        }

        let mut rand_seed = self.rand_seed;
        let mut lag = rshift_round(self.pitch_l_q8, 8);
        let mut s_ltp_buf_idx = ltp_mem_length;

        // Re-whiten the output history into the long-term state.
        let mut s_ltp = [0i16; MAX_FRAME_LENGTH];
        let mut s_ltp_q14 = [0i32; 2 * MAX_FRAME_LENGTH];
        let idx = (ltp_mem_length as i32 - lag - lpc_order as i32 - (LTP_ORDER as i32) / 2)
            .clamp(0, ltp_mem_length as i32 - lpc_order as i32) as usize;
        lpc_analysis_filter(
            &mut s_ltp[idx..ltp_mem_length],
            &out_buf[idx..ltp_mem_length],
            &a_q12,
            lpc_order,
        );
        let inv_gain_q30 = inverse32_varq(self.prev_gain_q16[1].max(1), 46).min(i32::MAX >> 1);
        for i in idx + lpc_order..ltp_mem_length {
            s_ltp_q14[i] = smulwb(inv_gain_q30, i32::from(s_ltp[i]));
        }

        // Long-term synthesis.
        for _ in 0..nb_subfr {
            let lag_u = (lag.max(LTP_ORDER as i32 / 2 + 1)) as usize;
            let first = (s_ltp_buf_idx + LTP_ORDER / 2).saturating_sub(lag_u);
            for pred_lag in first..first + subfr_length {
                let mut ltp_pred_q12 = 2i32;
                for (t, &b) in self.ltp_coef_q14.iter().enumerate() {
                    let tap = if pred_lag >= t {
                        s_ltp_q14[pred_lag - t]
                    } else {
                        0
                    };
                    ltp_pred_q12 = smlawb(ltp_pred_q12, tap, i32::from(b));
                }
                rand_seed = rand(rand_seed);
                let ridx = ((rand_seed >> 25) & (RAND_BUF_SIZE as i32 - 1)) as usize;
                let noise = exc_q14[(rand_off + ridx).min(MAX_FRAME_LENGTH - 1)];
                s_ltp_q14[s_ltp_buf_idx] = smlawb(ltp_pred_q12, noise, rand_scale_q14) << 2;
                s_ltp_buf_idx += 1;
            }
            for b in &mut self.ltp_coef_q14 {
                *b = (smulbb(harm_gain_q15, i32::from(*b)) >> 15) as i16;
            }
            rand_scale_q14 = i32::from((smulbb(rand_scale_q14, rand_gain_q15) >> 15) as i16);
            self.pitch_l_q8 = smlawb(self.pitch_l_q8, self.pitch_l_q8, PITCH_DRIFT_FAC_Q16);
            self.pitch_l_q8 = self
                .pitch_l_q8
                .min(smulbb(MAX_PITCH_LAG_MS, fs_khz as i32) << 8);
            lag = rshift_round(self.pitch_l_q8, 8);
        }

        // Short-term synthesis over the excitation just built (the
        // filter state sits immediately before it in the same buffer).
        let base = ltp_mem_length - MAX_LPC_ORDER;
        s_ltp_q14[base..base + MAX_LPC_ORDER].copy_from_slice(s_lpc_q14_buf);
        let mut frame = vec![0i16; frame_length];
        for (i, out) in frame.iter_mut().enumerate() {
            let at = base + MAX_LPC_ORDER + i;
            let mut lpc_pred_q10 = (lpc_order as i32) >> 1;
            for (j, &c) in a_q12.iter().enumerate().take(lpc_order) {
                lpc_pred_q10 = smlawb(lpc_pred_q10, s_ltp_q14[at - 1 - j], i32::from(c));
            }
            s_ltp_q14[at] = s_ltp_q14[at].wrapping_add(lpc_pred_q10 << 4);
            *out = sat16(rshift_round(smulww(s_ltp_q14[at], prev_gain_q10[1]), 8));
        }
        s_lpc_q14_buf
            .copy_from_slice(&s_ltp_q14[base + frame_length..base + frame_length + MAX_LPC_ORDER]);

        self.rand_seed = rand_seed;
        self.rand_scale_q14 = rand_scale_q14 as i16;
        (frame, lag)
    }

    /// `silk_PLC_glue_frames`: measure a concealed frame; fade the
    /// first decoded frame after a gap in from the concealed energy.
    pub(crate) fn glue(&mut self, frame: &mut [i16], lost: bool) {
        if lost {
            let (e, s) = sum_sqr_shift(frame);
            self.conc_energy = e;
            self.conc_energy_shift = s;
            self.last_frame_lost = true;
            return;
        }
        if self.last_frame_lost {
            let (mut energy, energy_shift) = sum_sqr_shift(frame);
            if energy_shift > self.conc_energy_shift {
                self.conc_energy >>= energy_shift - self.conc_energy_shift;
            } else if energy_shift < self.conc_energy_shift {
                energy >>= self.conc_energy_shift - energy_shift;
            }
            if energy > self.conc_energy {
                let lz = self.conc_energy.leading_zeros() as i32 - 1;
                self.conc_energy = self.conc_energy.wrapping_shl(lz as u32);
                energy >>= (24 - lz).max(0);
                let frac_q24 = self.conc_energy / energy.max(1);
                let mut gain_q16 = sqrt_approx(frac_q24) << 4;
                let slope_q16 = (((1i32 << 16) - gain_q16) / frame.len() as i32) << 2;
                for v in frame.iter_mut() {
                    *v = smulwb(gain_q16, i32::from(*v)) as i16;
                    gain_q16 += slope_q16;
                    if gain_q16 > 1 << 16 {
                        break;
                    }
                }
            }
        }
        self.last_frame_lost = false;
    }
}

/// Comfort-noise state (`silk_CNG_struct`).
#[derive(Debug, Clone)]
pub(crate) struct CngState {
    exc_buf_q14: [i32; MAX_FRAME_LENGTH],
    smth_nlsf_q15: [i16; MAX_LPC_ORDER],
    synth_state: [i32; MAX_LPC_ORDER],
    smth_gain_q16: i32,
    rand_seed: i32,
    /// Internal rate (kHz) the state was last reset for (0: never).
    fs_khz: usize,
}

impl CngState {
    /// `silk_CNG_Reset` for a filter of `lpc_order` coefficients.
    pub(crate) fn new(lpc_order: usize) -> Self {
        let step = 32767 / (lpc_order as i32 + 1);
        let mut smth_nlsf_q15 = [0i16; MAX_LPC_ORDER];
        let mut acc = 0i32;
        for v in smth_nlsf_q15.iter_mut().take(lpc_order) {
            acc += step;
            *v = acc as i16;
        }
        Self {
            exc_buf_q14: [0; MAX_FRAME_LENGTH],
            smth_nlsf_q15,
            synth_state: [0; MAX_LPC_ORDER],
            smth_gain_q16: 0,
            rand_seed: 3_176_576,
            fs_khz: 0,
        }
    }

    /// The rate check at the top of `silk_CNG`, run on every frame
    /// before tracking or generating: the first frame at a new
    /// internal rate restarts the smoothed spectrum (evenly spaced for
    /// the new filter order), the smoothed gain and the noise seed.
    /// The excitation buffer and the synthesis memory carry on.
    pub(crate) fn follow_rate(&mut self, fs_khz: usize, lpc_order: usize) {
        if self.fs_khz != fs_khz {
            let fresh = Self::new(lpc_order);
            self.smth_nlsf_q15[..lpc_order].copy_from_slice(&fresh.smth_nlsf_q15[..lpc_order]);
            self.smth_gain_q16 = 0;
            self.rand_seed = fresh.rand_seed;
            self.fs_khz = fs_khz;
        }
    }

    /// The estimation half of `silk_CNG`, after a decoded frame whose
    /// signal type is "inactive": follow its spectrum, level and
    /// excitation.
    pub(crate) fn track(
        &mut self,
        nlsf_q15: &[i16],
        gains_q16: &[i32],
        exc_q14: &[i32; MAX_FRAME_LENGTH],
        subfr_length: usize,
    ) {
        for (s, &n) in self.smth_nlsf_q15.iter_mut().zip(nlsf_q15) {
            *s = (i32::from(*s) + smulwb(i32::from(n) - i32::from(*s), CNG_NLSF_SMTH_Q16)) as i16;
        }
        let nb_subfr = gains_q16.len();
        let mut max_gain = 0i32;
        let mut subfr = 0usize;
        for (i, &g) in gains_q16.iter().enumerate() {
            if g > max_gain {
                max_gain = g;
                subfr = i;
            }
        }
        self.exc_buf_q14
            .copy_within(0..(nb_subfr - 1) * subfr_length, subfr_length);
        self.exc_buf_q14[..subfr_length]
            .copy_from_slice(&exc_q14[subfr * subfr_length..(subfr + 1) * subfr_length]);
        for &g in gains_q16 {
            self.smth_gain_q16 += smulwb(g - self.smth_gain_q16, CNG_GAIN_SMTH_Q16);
        }
    }

    /// The generation half of `silk_CNG`: add shaped noise to a
    /// concealed frame.
    pub(crate) fn add_noise(&mut self, frame: &mut [i16], bandwidth: Bandwidth, lpc_order: usize) {
        let length = frame.len();
        let mut exc_mask = CNG_BUF_MASK_MAX;
        while exc_mask > length as i32 {
            exc_mask >>= 1;
        }
        let mut sig = vec![0i32; length + MAX_LPC_ORDER];
        let mut seed = self.rand_seed;
        let gain = self.smth_gain_q16 >> 4;
        for s in sig.iter_mut().skip(MAX_LPC_ORDER) {
            seed = rand(seed);
            let idx = ((seed >> 24) & exc_mask) as usize;
            *s = i32::from(sat16(smulww(self.exc_buf_q14[idx], gain)));
        }
        self.rand_seed = seed;

        // The smoothed NLSFs through the regular NLSF-to-filter chain.
        let a_q12: Vec<i32> = match crate::silk_decode::nlsf_to_stable_lpc(
            bandwidth,
            &self.smth_nlsf_q15[..lpc_order],
        ) {
            Ok(lpc) => lpc.a_q12().to_vec(),
            Err(_) => vec![0; lpc_order],
        };
        sig[..MAX_LPC_ORDER].copy_from_slice(&self.synth_state);
        for (i, out) in frame.iter_mut().enumerate() {
            let at = MAX_LPC_ORDER + i;
            let mut sum_q6 = (lpc_order as i32) >> 1;
            for (j, &c) in a_q12.iter().enumerate() {
                sum_q6 = smlawb(sum_q6, sig[at - 1 - j], c);
            }
            sig[at] = sig[at].wrapping_add(sum_q6 << 4);
            *out = sat16(i32::from(*out) + rshift_round(sum_q6, 6));
        }
        self.synth_state
            .copy_from_slice(&sig[length..length + MAX_LPC_ORDER]);
    }

    /// A decoded frame clears the synthesis memory.
    pub(crate) fn clear_synth(&mut self, lpc_order: usize) {
        self.synth_state[..lpc_order].fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energy_scan_leaves_two_leading_zeros() {
        let quiet = [100i16; 80];
        assert_eq!(sum_sqr_shift(&quiet), (800_000, 0));
        let loud = [30_000i16; 80];
        let (e, s) = sum_sqr_shift(&loud);
        assert!(s > 0 && e > 0 && (e as u32) & 0xC000_0000 == 0);
        let odd = [3i16; 5];
        assert_eq!(sum_sqr_shift(&odd), (45, 0));
    }

    #[test]
    fn square_root_approximation_is_within_its_tolerance() {
        for x in [16i32, 1 << 10, 123_456, 1 << 24, i32::MAX] {
            let got = f64::from(sqrt_approx(x));
            let want = f64::from(x).sqrt();
            assert!((got - want).abs() / want < 0.1, "{x}: {got} vs {want}");
        }
        assert_eq!(sqrt_approx(0), 0);
    }

    #[test]
    fn inverse_prediction_gain_of_simple_filters() {
        // No prediction: unity gain.
        assert_eq!(lpc_inverse_pred_gain(&[0i16; 10]), 1 << 30);
        // A DC-unstable filter reports zero.
        assert_eq!(
            lpc_inverse_pred_gain(&[4096i16, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            0
        );
        // One reflection coefficient of 0.5: gain 1 - 0.25.
        let g = lpc_inverse_pred_gain(&[2048i16, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(
            (f64::from(g) / f64::from(1u32 << 30) - 0.75).abs() < 1e-3,
            "{g}"
        );
    }

    #[test]
    fn chirp_shrinks_later_taps_more() {
        let mut a = [1000i16; 10];
        bwexpander(&mut a, BWE_COEF_Q16);
        assert!(a.windows(2).all(|w| w[1] <= w[0]));
        assert_eq!(a[0], 990);
    }

    #[test]
    fn concealment_of_a_fresh_state_is_silence_and_glue_fades_in() {
        let mut plc = PlcState::new();
        let exc = [0i32; MAX_FRAME_LENGTH];
        let out_buf = [0i16; 480];
        let mut lpc = [0i32; MAX_LPC_ORDER];
        let (mut frame, lag) = plc.conceal(
            4,
            80,
            16,
            16,
            0,
            SignalType::Inactive,
            true,
            &exc,
            &out_buf,
            &mut lpc,
        );
        assert_eq!(frame.len(), 320);
        assert!(frame.iter().all(|&v| v == 0));
        assert!(lag > 0);
        plc.glue(&mut frame, true);
        // The first decoded frame after a silent gap starts from zero
        // and reaches full level within a quarter of the frame.
        let mut decoded = [8000i16; 320];
        plc.glue(&mut decoded, false);
        assert_eq!(decoded[0], 0);
        assert!(decoded[40] > 0 && decoded[40] < 8000);
        assert_eq!(decoded[100], 8000);
        // Only once.
        let mut next = [8000i16; 320];
        plc.glue(&mut next, false);
        assert!(next.iter().all(|&v| v == 8000));
    }
}
