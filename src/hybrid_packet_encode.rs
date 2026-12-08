//! Hybrid (SILK + CELT) Opus **packet** encoder — the §4.5 mode's
//! two-layer frame: a WB-internal §4.2 SILK layer for 0–8 kHz and a
//! §4.3 CELT layer for bands 17.. (8 kHz up), sharing one range coder,
//! with the §4.5.1 redundancy flag signalled off (RFC 6716 §2.1.2 /
//! §4.5 / §5.3).
//!
//! ## Layer time alignment
//!
//! The decoder sums the two layers sample for sample (§4.4), so the
//! encoder must present them on one timeline. The CELT analysis path
//! delays by the 120-sample §4.3.7 MDCT overlap; the SILK path delays
//! by this encoder's 48→16 kHz decimator plus the decoder's §4.2.9
//! WB→48 kHz resampler (≈ 34 samples, frequency-dependent: its 2×
//! allpass stage delays 33.9 samples at 100 Hz and 36.9 at 7.5 kHz)
//! and the §4.2.8 one-sample internal-rate delay (3 samples). The
//! decimator is designed against the resampler's measured response
//! so the sum is 120 samples across its pass band (within 0.2
//! sample); both layers therefore land 120 samples late together, and
//! the encoder feeds the same input frame to both.
//!
//! ## Provenance
//!
//! RFC 6716 §2.1.2 / §4.5 / §5 + the normative Appendix A reference
//! listing (staged `docs/audio/opus/rfc6716-opus.txt`, hash-verified
//! per §A.1). No external library source was consulted.

use crate::Error;
use crate::celt_frame_encode::{CeltEncoderState, encode_celt_frame};
use crate::celt_packet_encode::{
    REDUNDANT_FRAME_MAX_BYTES, REDUNDANT_FRAME_MIN_BYTES, REDUNDANT_FRAME_SAMPLES,
    encode_redundant_celt_frame,
};
use crate::celt_redundancy::{
    HYBRID_REDUNDANCY_MIN_REMAINING_BITS, HYBRID_REDUNDANCY_SIZE_BASELINE_BYTES,
    REDUNDANCY_FLAG_ICDF, REDUNDANCY_FLAG_ICDF_FTB, REDUNDANCY_POSITION_ICDF,
    REDUNDANCY_POSITION_ICDF_FTB,
};
use crate::pcm_sample::PcmSample;
use crate::range_encoder::RangeEncoder;
use crate::silk_decode::{SilkFrameConfig, StereoHeaderContext, encode_silk_frame};
use crate::silk_encoder::{
    ACTIVITY_RMS, AnalyzedFrame, ChannelAnalyzer, DtxState, LBRR_ONSET_ONLY_MAX_LOSS_PERC,
    elect_by_size, interval_rms, lbrr_interval_is_onset, lbrr_ratio_for_loss,
};
use crate::silk_excitation::SilkFrameSize;
use crate::silk_frame::{StereoPredictionWeights, StereoWeightSymbols};
use crate::silk_header::{PerFrameLbrr, SilkChannelHeader, SilkHeaderBits};
use crate::silk_resampler::{SilkChannelPath, SilkUpsampler};
use crate::silk_stereo::{StereoDownmixState, StereoWeightsQ13, stereo_lr_to_ms};
use crate::toc::{Bandwidth, FrameCountCode, Mode, OpusTocByte};
use std::sync::Arc;

/// §3.2 maximum Opus frame payload.
const MAX_FRAME_BYTES: usize = 1275;

/// Default share of the elected Hybrid payload (after any §4.5.1
/// redundant frame) the WB SILK layer targets; the CELT layer (bands
/// 17.. — 8 kHz and up) gets the rest. Elected per packet on the SILK
/// pulse-RMS knob exactly like the SILK-only arm's rate control
/// (`set_silk_share` adjusts it). Measured optimum over the corpus of
/// `tests/signal_adaptive_election.rs` at 16–48 kb/s: 0.8 minimises
/// the log-spectral distance on speech, real speech, music and mixed
/// content alike (0.9 ties within 0.1 dB, 0.5–0.6 lose 0.3–3 dB).
pub const HYBRID_SILK_SHARE: f64 = 0.8;

/// Smallest SILK-layer target the share election asks for.
const HYBRID_SILK_MIN_BYTES: usize = 8;

/// Minimum CELT-layer tail (bytes past the coded SILK layer) that
/// [`HybridEncoderMono::encode_packet_elected`] guarantees, so the
/// §4.3 layer always has a working budget for its gated symbols.
pub const HYBRID_MIN_CELT_TAIL_BYTES: usize = 12;

/// Share of the input energy above 8 kHz below which a Hybrid frame
/// counts as SILK-band-only (−30 dB; see `LayerSplit::for_frame`).
const HYBRID_LF_ONLY_HF_FRACTION: f64 = 1.0e-3;

/// SILK-layer share of a SILK-band-only Hybrid frame.
const HYBRID_LF_SILK_SHARE: f64 = 0.95;

/// CELT tail a SILK-band-only Hybrid frame leaves (its bands are
/// silent: a few bits of energy coding).
const HYBRID_LF_CELT_TAIL_BYTES: usize = 3;

/// CELT tail a SILK-band-only Hybrid frame carrying a §4.5.1 redundant
/// frame leaves: room for the redundancy flag, position and size
/// (≤ 12 bits) plus the range decoder's read-ahead past them, which
/// must stay inside the main layer once the decoder shrinks its
/// buffer by the redundant frame (§4.5.1.3).
const HYBRID_LF_REDUNDANT_CELT_TAIL_BYTES: usize = 6;

/// Decimator FIR length at 48 kHz for the WB (48 → 16 kHz) path:
/// 165 taps → 82-sample group delay (see the module docs' alignment
/// budget).
const DECIM_TAPS: usize = 165;

/// The 48 kHz delay every coded layer lands on: the CELT layer's
/// §4.3.7 120-sample MDCT overlap (RFC 7845 pre-skip 120).
pub(crate) const SILK_CHAIN_DELAY_48K: f64 = 120.0;

/// Frequency-grid points over `[0, 24 kHz]` of the decimator design.
const DECIM_DESIGN_GRID: usize = 1024;

/// Pass-band edge of the decimator design, as a fraction of the
/// internal Nyquist frequency. An edge at 0.8 lost the top fifth of
/// every SILK band (NB −8 dB at 3.5 kHz, WB from 6.4 kHz) and, in
/// Hybrid, left a 6.4–8 kHz hole below the CELT bands (17.., 8 kHz
/// up): on the Voip clips the balanced score was 0.2–0.5 dB lower
/// and the noise-to-mask 0.05–0.27 dB higher at 8–32 kb/s.
const DECIM_PASS_FRACTION: f64 = 0.92;

/// Stop-band edge of the decimator design, as a fraction of the
/// internal Nyquist frequency. The transition band straddles Nyquist
/// symmetrically: what folds back lands in the top 8 % of the band,
/// already in the decimator's own roll-off.
const DECIM_STOP_FRACTION: f64 = 1.08;

/// Stop-band weight of the least-squares design (pass band 1).
const DECIM_STOP_WEIGHT: f64 = 20.0;

type DecimTapCache = std::sync::Mutex<Vec<((usize, usize, usize), Arc<[f64]>)>>;

/// The designs of [`aligned_decimator_taps`], shared by every
/// decimator built later (arm switches build new ones).
static DECIM_TAP_CACHE: DecimTapCache = std::sync::Mutex::new(Vec::new());

/// Frequency response of the decoder's §4.2.9 SILK → 48 kHz resampler
/// for the internal rate `48 / ratio` kHz, at `f` cycles per 48 kHz
/// sample, referenced to the 48 kHz instant of the input sample
/// (input sample `q` sits at 48 kHz index `ratio · q`). The
/// resampler is linear and periodically time-varying (its fractional
/// interpolation phases), so the response is averaged over impulse
/// positions spanning the phase period.
fn silk_resampler_response(ratio: usize, freqs: &[f64]) -> Vec<(f64, f64)> {
    let bandwidth = match ratio {
        6 => Bandwidth::Nb,
        4 => Bandwidth::Mb,
        _ => Bandwidth::Wb,
    };
    let fs_khz = 48 / ratio;
    const POSITIONS: usize = 6;
    let mut resp = vec![(0.0f64, 0.0f64); freqs.len()];
    for p in 0..POSITIONS {
        let Some(mut up) = SilkUpsampler::new(bandwidth, SilkChannelPath::Mono) else {
            return vec![(1.0, 0.0); freqs.len()];
        };
        let q0 = 2 * fs_khz + p;
        let mut input = vec![0i16; 30 * fs_khz];
        input[q0] = 16_384;
        let mut out = vec![0i16; 30 * 48];
        up.process_i16(&input, &mut out);
        let t0 = (ratio * q0) as f64;
        for (r, &f) in resp.iter_mut().zip(freqs) {
            let w = std::f64::consts::TAU * f;
            for (n, &v) in out.iter().enumerate() {
                if v != 0 {
                    let a = w * (n as f64 - t0);
                    let h = f64::from(v) / 16_384.0;
                    r.0 += h * a.cos();
                    r.1 -= h * a.sin();
                }
            }
        }
    }
    resp.iter()
        .map(|&(re, im)| (re / POSITIONS as f64, im / POSITIONS as f64))
        .collect()
}

/// Least-squares design of a `taps_len`-tap 48 kHz → `48 / ratio`
/// kHz anti-alias FIR that **equalises the phase** of the downstream
/// chain: in the pass band its response is
/// `exp(-j·(ω·T − arg H(ω)))` with `T = SILK_CHAIN_DELAY_48K −
/// ratio · internal_delay` and `H` the decoder's §4.2.9 resampler
/// ([`silk_resampler_response`]), unity magnitude, and zero in the
/// stop band. The resampler's 2× allpass section makes its delay
/// frequency-dependent (NB 25.9 samples at 100 Hz, 30.3 at 3.5 kHz;
/// WB 33.9 → 36.9 at 7.5 kHz), which no whole-sample (or any pure)
/// delay can match; the equalised decimator puts the decoded SILK
/// signal on the 120-sample timeline across the pass band. Returned
/// in the decimator's dot-product order (oldest input first).
fn aligned_decimator_taps(ratio: usize, taps_len: usize, internal_delay: usize) -> Arc<[f64]> {
    let key = (ratio, taps_len, internal_delay);
    if let Ok(cache) = DECIM_TAP_CACHE.lock()
        && let Some((_, t)) = cache.iter().find(|(k, _)| *k == key)
    {
        return Arc::clone(t);
    }
    let nyq = 0.5 / ratio as f64;
    let (fp, fs) = (DECIM_PASS_FRACTION * nyq, DECIM_STOP_FRACTION * nyq);
    let freqs: Vec<f64> = (0..=DECIM_DESIGN_GRID)
        .map(|k| 0.5 * k as f64 / DECIM_DESIGN_GRID as f64)
        .collect();
    let pass: Vec<f64> = freqs.iter().copied().filter(|&f| f <= fp).collect();
    let h = silk_resampler_response(ratio, &pass);
    let target = SILK_CHAIN_DELAY_48K - (ratio * internal_delay) as f64;
    // Normal equations: Σ_n g[n] r[n−m] = b[m], r Toeplitz.
    let mut r = vec![0.0f64; taps_len];
    let mut b = vec![0.0f64; taps_len];
    for &f in &freqs {
        let weight = if f <= fp {
            1.0
        } else if f >= fs {
            DECIM_STOP_WEIGHT
        } else {
            continue;
        };
        let w = std::f64::consts::TAU * f;
        for (d, rd) in r.iter_mut().enumerate() {
            *rd += weight * (w * d as f64).cos();
        }
    }
    for (&f, &(hr, hi)) in pass.iter().zip(&h) {
        let w = std::f64::consts::TAU * f;
        // D(ω) = exp(-j(ωT + arg H)).
        let phase = -(w * target + hi.atan2(hr));
        for (m, bm) in b.iter_mut().enumerate() {
            *bm += (phase + w * m as f64).cos();
        }
    }
    let ridge = r[0] * 1.0e-9;
    let mut a = vec![0.0f64; taps_len * taps_len];
    for i in 0..taps_len {
        for j in 0..taps_len {
            a[i * taps_len + j] = r[i.abs_diff(j)] + if i == j { ridge } else { 0.0 };
        }
    }
    let g = solve_spd(&mut a, &b, taps_len);
    let sum: f64 = g.iter().sum();
    let taps: Arc<[f64]> = g.iter().rev().map(|&v| v / sum).collect();
    if let Ok(mut cache) = DECIM_TAP_CACHE.lock() {
        cache.push((key, Arc::clone(&taps)));
    }
    taps
}

/// Solve `A x = b` for a symmetric positive-definite `n × n` `A`
/// (row-major, overwritten by its Cholesky factor).
fn solve_spd(a: &mut [f64], b: &[f64], n: usize) -> Vec<f64> {
    for j in 0..n {
        let mut d = a[j * n + j];
        for k in 0..j {
            d -= a[j * n + k] * a[j * n + k];
        }
        let d = d.max(f64::MIN_POSITIVE).sqrt();
        a[j * n + j] = d;
        for i in j + 1..n {
            let mut v = a[i * n + j];
            for k in 0..j {
                v -= a[i * n + k] * a[j * n + k];
            }
            a[i * n + j] = v / d;
        }
    }
    let mut y = b.to_vec();
    for i in 0..n {
        for k in 0..i {
            y[i] -= a[i * n + k] * y[k];
        }
        y[i] /= a[i * n + i];
    }
    for i in (0..n).rev() {
        for k in i + 1..n {
            y[i] -= a[k * n + i] * y[k];
        }
        y[i] /= a[i * n + i];
    }
    y
}

/// 48 kHz → SILK-internal-rate decimator with carried history
/// (streaming). `ratio` is 6 / 4 / 3 for the NB / MB / WB internal
/// rates; the taps ([`aligned_decimator_taps`]) put its output, after
/// the §4.2.8 delay and the decoder's §4.2.9 resampler, on the CELT
/// chain's 120-sample timeline.
#[derive(Debug, Clone)]
pub(crate) struct Decimator48 {
    ratio: usize,
    taps: Vec<f64>,
    hist: Vec<f64>,
}

/// The WB-path decimator the Hybrid arms use.
pub(crate) type Decimator48To16 = Decimator48;

impl Decimator48 {
    /// The Hybrid arms' 48 → 16 kHz decimator (165 taps, the §4.2.8
    /// one-sample delay downstream).
    pub(crate) fn new() -> Self {
        Self::aligned(3, DECIM_TAPS, 1)
    }

    /// A decimator by `ratio` (6 / 4 / 3) of `taps_len` taps whose
    /// output, after `internal_delay` internal-rate samples of encoder
    /// and §4.2.8 delay and the decoder's §4.2.9 resampler, lands on
    /// the [`SILK_CHAIN_DELAY_48K`] timeline at every pass-band
    /// frequency (see [`aligned_decimator_taps`]).
    pub(crate) fn aligned(ratio: usize, taps_len: usize, internal_delay: usize) -> Self {
        let taps = aligned_decimator_taps(ratio, taps_len, internal_delay);
        Self {
            ratio,
            hist: vec![0.0; taps.len() - 1],
            taps: taps.to_vec(),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.hist.fill(0.0);
    }

    /// Re-prime the carried history from the most recent 48 kHz input
    /// samples (`recent` oldest-first; shorter histories are
    /// zero-extended at the old end). Lets a decimator built at a
    /// configuration switch continue the input timeline seamlessly.
    pub(crate) fn prime(&mut self, recent: &[f64]) {
        let keep = self.hist.len();
        self.hist.fill(0.0);
        let take = recent.len().min(keep);
        self.hist[keep - take..].copy_from_slice(&recent[recent.len() - take..]);
    }

    /// The internal-rate output sample the decimator produced LAST
    /// (i.e. for the final output slot of the most recent packet),
    /// recomputed from raw recent 48 kHz history (oldest first; must
    /// hold at least `taps + ratio - 1` samples for an exact value —
    /// shorter histories zero-extend). Used to seed the stereo
    /// SILK-only arm's one-sample §4.2.8 lookahead hold at a
    /// configuration switch.
    pub(crate) fn sample_before(&self, recent48: &[f64]) -> f32 {
        let taps_len = self.taps.len();
        let need = taps_len + self.ratio - 1;
        let mut ext = vec![0.0f64; need.saturating_sub(recent48.len())];
        ext.extend_from_slice(recent48);
        let start = ext.len() - need;
        let mut acc = 0.0f64;
        for (j, &t) in self.taps.iter().enumerate() {
            acc += t * ext[start + j];
        }
        (acc / 32768.0) as f32
    }

    /// Consume `ratio * n` 48 kHz samples, produce `n` internal-rate
    /// samples (f32 in [-1, 1] for the SILK analyzer).
    pub(crate) fn process(&mut self, input48: &[f64]) -> Vec<f32> {
        let n_out = input48.len() / self.ratio;
        let mut ext = Vec::with_capacity(self.hist.len() + input48.len());
        ext.extend_from_slice(&self.hist);
        ext.extend_from_slice(input48);
        let mut out = Vec::with_capacity(n_out);
        let taps = &self.taps[..];
        let len = taps.len();
        // Output sample k corresponds to input index ratio*k (plus
        // the FIR delay carried by the history offset). Four outputs
        // are accumulated together — four independent chains, each
        // sum in the same tap order as one output at a time.
        let mut k = 0usize;
        while k + 4 <= n_out {
            let w0 = &ext[self.ratio * k..self.ratio * k + len];
            let w1 = &ext[self.ratio * (k + 1)..self.ratio * (k + 1) + len];
            let w2 = &ext[self.ratio * (k + 2)..self.ratio * (k + 2) + len];
            let w3 = &ext[self.ratio * (k + 3)..self.ratio * (k + 3) + len];
            let mut acc = [0.0f64; 4];
            for j in 0..len {
                let t = taps[j];
                acc[0] += t * w0[j];
                acc[1] += t * w1[j];
                acc[2] += t * w2[j];
                acc[3] += t * w3[j];
            }
            for a in acc {
                out.push((a / 32768.0) as f32);
            }
            k += 4;
        }
        for k in k..n_out {
            let base = self.ratio * k;
            let mut acc = 0.0f64;
            for (j, &t) in taps.iter().enumerate() {
                acc += t * ext[base + j];
            }
            out.push((acc / 32768.0) as f32);
        }
        let keep = self.hist.len();
        self.hist.copy_from_slice(&ext[ext.len() - keep..]);
        out
    }
}

/// Where a §4.5.1 redundant CELT frame sits in a Hybrid Opus frame
/// being written (see [`HybridEncoderMono::encode_packet_elected_with`]).
#[derive(Debug, Clone)]
pub enum RedundancyPlan {
    /// No redundant frame: the §4.5.1.1 flag is coded off (when the
    /// 37-bit window is open).
    None,
    /// A **beginning-position** redundant frame (Figure 18 `R & |H`,
    /// CELT → Hybrid): the frame bytes were already coded by the
    /// caller on the carried CELT state (§4.5.2: no reset for the
    /// redundant frame; the main CELT layer then starts from a
    /// reset state, which the caller applies before this call).
    Beginning(Vec<u8>),
    /// An **end-position** redundant frame of `bytes` bytes (Figure 18
    /// `!R`, Hybrid → CELT / NB-MB SILK): coded here after the main
    /// CELT layer, on the CELT state RESET (§4.5.2: "the CELT state is
    /// reset before decoding the redundant CELT frame embedded in the
    /// SILK-only or Hybrid frame, but it is not reset before decoding
    /// the following CELT-only frame"), from the carrier's last 5 ms
    /// of input; the warmed state is what this encoder carries out.
    End { bytes: usize },
}

impl RedundancyPlan {
    /// Bytes the plan appends to the Opus frame.
    pub(crate) fn bytes(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Beginning(f) => f.len(),
            Self::End { bytes } => *bytes,
        }
    }
}

/// Phase 2 of a Hybrid frame, shared by the mono and stereo arms:
/// the §4.5.1.1 redundancy flag (on with the §4.5.1.2 position and
/// §4.5.1.3 size when `plan` carries a frame, else off — either way
/// only when the decoder's 37-bit window is open), then the §4.3
/// CELT layer (bands 17..) on the same coder against the payload
/// REDUCED by the redundant frame's bytes (§4.5.1.3: "the decoder
/// reduces the size of the buffer currently in use by the range coder
/// by that amount … all calculations of the number of bits remaining
/// in the buffer must be done using this new, reduced size"), then
/// the redundant frame's bytes appended.
#[allow(clippy::too_many_arguments)]
fn finish_hybrid_celt<S: PcmSample>(
    celt: &mut CeltEncoderState,
    pcm: &[S],
    toc: u8,
    mut re: RangeEncoder,
    payload_bytes: usize,
    end_band: usize,
    lm: i32,
    carrier_bandwidth: Bandwidth,
    plan: RedundancyPlan,
) -> Result<Vec<u8>, Error> {
    let total_bits = payload_bytes as u32 * 8;
    debug_assert!(re.tell() <= total_bits, "SILK layer over budget");
    let window_open = total_bits.saturating_sub(re.tell()) >= HYBRID_REDUNDANCY_MIN_REMAINING_BITS;
    let red_bytes = plan.bytes();
    if red_bytes > 0 && !window_open {
        // §4.5.1.1: with fewer than 37 bits left the decoder never
        // reads the redundancy flag, so a planned redundant frame
        // cannot be signalled. Dropping it here would leave the
        // caller's bookkeeping (and, for a beginning-position frame,
        // the CELT state it was already coded on) believing it rides
        // along; refuse instead, so the caller re-codes the frame
        // without it from its saved state.
        return Err(Error::MalformedPacket);
    }
    let plan = if window_open && red_bytes > 0 {
        if !(REDUNDANT_FRAME_MIN_BYTES..=REDUNDANT_FRAME_MAX_BYTES).contains(&red_bytes)
            || red_bytes + HYBRID_MIN_CELT_TAIL_BYTES > payload_bytes
        {
            return Err(Error::MalformedPacket);
        }
        re.enc_icdf(1, &REDUNDANCY_FLAG_ICDF, REDUNDANCY_FLAG_ICDF_FTB);
        let pos = match &plan {
            RedundancyPlan::Beginning(_) => 1,
            _ => 0,
        };
        re.enc_icdf(pos, &REDUNDANCY_POSITION_ICDF, REDUNDANCY_POSITION_ICDF_FTB);
        re.enc_uint(
            (red_bytes - HYBRID_REDUNDANCY_SIZE_BASELINE_BYTES) as u32,
            256,
        );
        // §4.5.1.3: the decoder shrinks its buffer by the redundant
        // bytes, and a main layer whose (shrunk) size no longer holds
        // what was already read (SILK plus these symbols) is invalid
        // — the Appendix A listing drops the redundancy and decodes
        // nothing past it. The 37-bit window is measured against the
        // whole frame, so it does not guarantee this; refuse the plan
        // (the CELT state is still untouched) rather than emit a
        // frame whose budgets disagree.
        if re.tell() > (payload_bytes - red_bytes) as u32 * 8 {
            return Err(Error::MalformedPacket);
        }
        plan
    } else {
        if window_open {
            re.enc_icdf(0, &REDUNDANCY_FLAG_ICDF, REDUNDANCY_FLAG_ICDF_FTB);
        }
        RedundancyPlan::None
    };
    let main_bytes = payload_bytes - plan.bytes();
    let _info = encode_celt_frame(
        celt,
        &mut re,
        pcm,
        main_bytes,
        crate::celt_band_layout::HYBRID_FIRST_CODED_BAND,
        end_band,
        lm,
    );
    debug_assert!(re.tell() <= main_bytes as u32 * 8, "hybrid CELT layer bust");
    let body = re.finish_fixed(main_bytes).ok_or(Error::MalformedPacket)?;
    let mut packet = Vec::with_capacity(1 + payload_bytes);
    packet.push(toc);
    packet.extend_from_slice(&body);
    match plan {
        RedundancyPlan::None => {}
        RedundancyPlan::Beginning(frame) => packet.extend_from_slice(&frame),
        RedundancyPlan::End { bytes } => {
            let channels = celt.channels();
            let tail = &pcm[pcm.len() - channels * REDUNDANT_FRAME_SAMPLES..];
            celt.reset();
            let frame = encode_redundant_celt_frame(celt, tail, carrier_bandwidth, bytes)?;
            packet.extend_from_slice(&frame);
        }
    }
    Ok(packet)
}

/// The SILK-layer byte target for an elected payload carrying
/// `red_bytes` of §4.5.1 redundancy. Under a hard ceiling the target
/// never exceeds the primary payload itself (see
/// [`hybrid_payload_floor`]).
fn silk_share_target(
    elected_payload_bytes: usize,
    red_bytes: usize,
    split: LayerSplit,
    hard_ceiling: bool,
) -> usize {
    let LayerSplit { share, celt_tail } = split;
    let primary = elected_payload_bytes.saturating_sub(red_bytes);
    // Never more than what leaves the MDCT layer its minimum tail.
    let room = primary.saturating_sub(celt_tail);
    let target = ((primary as f64 * share) as usize)
        .min(room)
        .max(HYBRID_SILK_MIN_BYTES);
    if hard_ceiling {
        target.min(primary)
    } else {
        target
    }
}

/// The smallest payload a Hybrid frame whose SILK layer took
/// `silk_bytes` may be sent in. Normally the SILK layer plus a working
/// CELT tail (`celt_tail`, see [`LayerSplit`]); under a hard ceiling
/// (§2.1.8 CBR) whatever the elected payload leaves past the SILK
/// layer is enough: every §4.3 symbol is budget-gated, and a CELT
/// layer with no bits left decodes its bands as decaying energy — the
/// SILK band still plays, where the alternative (a zero-length frame)
/// leaves the whole frame to concealment.
fn hybrid_payload_floor(
    silk_bytes: usize,
    red_bytes: usize,
    elected_payload_bytes: usize,
    hard_ceiling: bool,
    celt_tail: usize,
) -> usize {
    let tight = silk_bytes + red_bytes;
    if hard_ceiling && red_bytes == 0 && tight <= elected_payload_bytes {
        tight
    } else {
        tight + celt_tail
    }
}

/// How a Hybrid frame's payload is split between the layers: the
/// SILK layer's share of the primary payload and the CELT tail it
/// must leave.
#[derive(Debug, Clone, Copy)]
struct LayerSplit {
    share: f64,
    celt_tail: usize,
}

impl LayerSplit {
    /// The split for one frame: the configured share and the working
    /// [`HYBRID_MIN_CELT_TAIL_BYTES`] tail, unless the input has
    /// (next to) nothing above the SILK band (`hf_fraction` of its
    /// energy below [`HYBRID_LF_ONLY_HF_FRACTION`]). Then the CELT
    /// layer — bands 17.., 8 kHz up — has nothing to code but silence,
    /// which its energy coding expresses in a few bits, and the SILK
    /// layer takes [`HYBRID_LF_SILK_SHARE`] with only a
    /// [`HYBRID_LF_CELT_TAIL_BYTES`] tail left over: at 10 ms and
    /// 24 kb/s stereo (30 bytes) that is 26 bytes for the layer that
    /// carries the whole signal instead of 17.
    ///
    /// A frame carrying §4.5.1 redundancy leaves the slightly longer
    /// [`HYBRID_LF_REDUNDANT_CELT_TAIL_BYTES`]: the decoder shrinks its
    /// range-coder buffer to the main layer (§4.5.1.3) after reading
    /// the redundancy symbols, and this crate's decoder refuses a
    /// shrink below the bytes it has already read ahead.
    fn for_frame(configured_share: f64, hf_fraction: f64, red_bytes: usize) -> Self {
        if hf_fraction < HYBRID_LF_ONLY_HF_FRACTION {
            Self {
                share: HYBRID_LF_SILK_SHARE.max(configured_share),
                celt_tail: if red_bytes == 0 {
                    HYBRID_LF_CELT_TAIL_BYTES
                } else {
                    HYBRID_LF_REDUNDANT_CELT_TAIL_BYTES
                },
            }
        } else {
            Self {
                share: configured_share,
                celt_tail: HYBRID_MIN_CELT_TAIL_BYTES,
            }
        }
    }
}

/// Half-length of the [`hf_fraction`] high-pass (taps `2·H + 1`).
const HF_PROBE_HALF_TAPS: usize = 31;

/// Cutoff (Hz) of the [`hf_fraction`] high-pass: the transition of
/// its Hann-windowed design spans about 5.5–8.5 kHz, and everything
/// below 4 kHz is ≥ 44 dB down.
const HF_PROBE_CUTOFF_HZ: f64 = 7_000.0;

/// The [`hf_fraction`] high-pass taps (spectral inversion of a
/// Hann-windowed sinc low-pass).
fn hf_probe_taps() -> &'static [f64] {
    static TAPS: std::sync::OnceLock<Vec<f64>> = std::sync::OnceLock::new();
    TAPS.get_or_init(|| {
        let h = HF_PROBE_HALF_TAPS as f64;
        let fc = HF_PROBE_CUTOFF_HZ / 48_000.0;
        let mut lp: Vec<f64> = (0..=2 * HF_PROBE_HALF_TAPS)
            .map(|i| {
                let x = i as f64 - h;
                let sinc = if x == 0.0 {
                    2.0 * fc
                } else {
                    (std::f64::consts::TAU * fc * x).sin() / (std::f64::consts::PI * x)
                };
                let w = 0.5 + 0.5 * (std::f64::consts::PI * x / (h + 1.0)).cos();
                sinc * w
            })
            .collect();
        let sum: f64 = lp.iter().sum();
        for v in lp.iter_mut() {
            *v = -*v / sum;
        }
        lp[HF_PROBE_HALF_TAPS] += 1.0;
        lp
    })
}

/// Fraction of a 48 kHz frame's energy above the SILK band (8 kHz),
/// per channel of `channels` interleaved, summed: the frame through a
/// fixed high-pass ([`hf_probe_taps`]) against the frame itself, both
/// over the samples where the filter has full support.
fn hf_fraction(pcm48: &[f64], channels: usize) -> f64 {
    let taps = hf_probe_taps();
    let n = pcm48.len() / channels.max(1);
    let (mut e_all, mut e_hf) = (0.0f64, 0.0f64);
    for c in 0..channels {
        let x = |i: usize| pcm48[i * channels + c];
        for i in taps.len() - 1..n {
            let mut acc = 0.0;
            for (k, &t) in taps.iter().enumerate() {
                acc += t * x(i - k);
            }
            e_hf += acc * acc;
            let v = x(i - HF_PROBE_HALF_TAPS);
            e_all += v * v;
        }
    }
    if e_all <= 0.0 {
        return 0.0;
    }
    (e_hf / e_all).clamp(0.0, 1.0)
}

/// A mono Hybrid packet encoder (configs 12–15: SWB/FB × 10/20 ms).
#[derive(Debug, Clone)]
pub struct HybridEncoderMono {
    analyzer: ChannelAnalyzer,
    celt: CeltEncoderState,
    decim: Decimator48To16,
    bandwidth: Bandwidth,
    frame_tenths_ms: u16,
    silk_frame_size: SilkFrameSize,
    end_band: usize,
    lm: i32,
    n: usize,
    /// §4.2.5 LBRR (in-band FEC) emission switch.
    fec: bool,
    /// The previous packet's internal-rate PCM + pre-packet analyzer
    /// snapshot (see [`crate::silk_encoder::SilkEncoderMono`]).
    pending_fec: Option<PendingFecHybridMono>,
    /// §2.1.7 expected packet-loss percentage (0 = knob unset).
    loss_perc: u8,
    /// Previous LBRR-processed interval's RMS (§2.1.7 onset baseline).
    lbrr_prev_rms: f64,
    /// §2.1.9 DTX driver.
    dtx: DtxState,
    /// SILK-layer share of the elected payload.
    silk_share: f64,
}

/// The previous Hybrid packet's material a FEC-enabled encoder keeps
/// so the NEXT packet can carry its §4.2.5 LBRR re-encode of the WB
/// SILK layer.
#[derive(Debug, Clone)]
struct PendingFecHybridMono {
    pcm16: Vec<f32>,
    analyzer: ChannelAnalyzer,
}

impl HybridEncoderMono {
    /// New mono Hybrid encoder. `bandwidth` is SWB or FB;
    /// `frame_tenths_ms` is 100 or 200 (10 / 20 ms).
    pub fn new(bandwidth: Bandwidth, frame_tenths_ms: u16) -> Result<Self, Error> {
        let end_band = match bandwidth {
            Bandwidth::Swb => 19,
            Bandwidth::Fb => 21,
            _ => return Err(Error::MalformedPacket),
        };
        let (lm, silk_frame_size) = match frame_tenths_ms {
            100 => (2i32, SilkFrameSize::TenMs),
            200 => (3, SilkFrameSize::TwentyMs),
            _ => return Err(Error::MalformedPacket),
        };
        let _ = OpusTocByte::compose_byte(
            Mode::Hybrid,
            bandwidth,
            frame_tenths_ms,
            false,
            FrameCountCode::One,
        )?;
        let n = 120usize << lm;
        Ok(Self {
            // The Hybrid SILK layer always runs WB internal (§2.1.2).
            analyzer: ChannelAnalyzer::new(Bandwidth::Wb)?,
            celt: CeltEncoderState::new(1, n),
            decim: Decimator48To16::new(),
            bandwidth,
            frame_tenths_ms,
            silk_frame_size,
            end_band,
            lm,
            n,
            fec: false,
            pending_fec: None,
            loss_perc: 0,
            lbrr_prev_rms: 0.0,
            dtx: DtxState::default(),
            silk_share: HYBRID_SILK_SHARE,
        })
    }

    /// 48 kHz samples per packet.
    #[must_use]
    pub fn frame_samples(&self) -> usize {
        self.n
    }

    /// Enable / disable §2.1.9 discontinuous transmission (see
    /// [`crate::silk_encoder::SilkEncoderMono::set_dtx`]): an
    /// inactive packet is (after the transmitted hangover) replaced
    /// by the 1-byte Hybrid TOC marker, with one coded refresh per
    /// 400 ms of suppression. The refresh (and any resume) codes its
    /// CELT energies INTRA and its SILK frame without LTP, so its
    /// reconstruction never depends on what a decoder's own
    /// non-normative concealment left behind.
    /// Share of the elected payload (after redundancy) the WB SILK
    /// layer targets (clamped to `0.3..=0.9`; default
    /// [`HYBRID_SILK_SHARE`]).
    pub fn set_silk_share(&mut self, share: f64) {
        self.silk_share = share.clamp(0.3, 0.9);
    }

    /// See [`ChannelAnalyzer::set_hard_ceiling`].
    pub fn set_hard_ceiling(&mut self, hard: bool) {
        self.analyzer.set_hard_ceiling(hard);
    }

    pub fn set_dtx(&mut self, enabled: bool) {
        self.dtx.enabled = enabled;
        self.dtx.reset();
    }

    /// Enable / disable §4.2.5 LBRR (in-band FEC) emission on the WB
    /// SILK layer: when on, every packet after the first carries a
    /// reduced-rate re-encode of the previous packet's SILK band
    /// (recoverable with
    /// [`crate::decoder::OpusDecoder::decode_packet_fec`] — the
    /// recovery is the 0–8 kHz LP layer, §2.1.7's re-encoded speech
    /// information). Disabling drops any pending redundancy.
    pub fn set_fec(&mut self, enabled: bool) {
        self.fec = enabled;
        self.analyzer.set_envelope_rd(!enabled);
        if !enabled {
            self.pending_fec = None;
        }
    }

    /// §2.1.7 loss-optimised LBRR (see
    /// [`crate::silk_encoder::SilkEncoderMono::set_packet_loss_perc`]):
    /// the onset gate and the redundancy rate-ratio ramp on the
    /// Hybrid SILK layer's LBRR.
    pub fn set_packet_loss_perc(&mut self, loss_perc: u8) {
        self.loss_perc = loss_perc.min(100);
        self.analyzer
            .set_lbrr_rate_ratio(lbrr_ratio_for_loss(self.loss_perc));
    }

    /// Arm the §5.2.3.8 delayed-decision noise shaping quantiser on
    /// the Hybrid SILK layer (see
    /// [`ChannelAnalyzer::set_nsq_delayed_decision`]; the CELT bands
    /// 17.. are unaffected).
    pub fn set_nsq_delayed_decision(&mut self, n_states: usize) {
        self.analyzer.set_nsq_delayed_decision(n_states);
    }

    /// Complexity ladder (0..=10; see
    /// [`crate::silk_encoder::SilkEncoderMono::set_complexity`]) —
    /// maps to the SILK layer's delayed-decision state count. A
    /// Hybrid frame never runs the §5.3.1 pre-filter (the decoder's
    /// `start == 0` gate), so the CELT rungs do not apply.
    pub fn set_complexity(&mut self, complexity: u8) {
        self.set_nsq_delayed_decision(crate::silk_encoder::silk_states_for_complexity(complexity));
    }

    /// Reset all carried state (§4.5.2).
    pub fn reset(&mut self) {
        self.analyzer.reset();
        self.celt.reset();
        self.decim.reset();
        self.pending_fec = None;
        self.lbrr_prev_rms = 0.0;
        self.dtx.reset();
    }

    /// Encode one packet: `pcm` holds `frame_samples()` mono 48 kHz
    /// samples; the packet is `1 + payload_bytes` bytes (code 0).
    pub fn encode_packet<S: PcmSample>(
        &mut self,
        pcm: &[S],
        payload_bytes: usize,
    ) -> Result<Vec<u8>, Error> {
        if pcm.len() != self.n {
            return Err(Error::MalformedPacket);
        }
        if !(2..=MAX_FRAME_BYTES).contains(&payload_bytes) {
            return Err(Error::MalformedPacket);
        }
        let pcm16 = self.decimate(pcm);
        if let Some(marker) = self.dtx_gate(&pcm16)? {
            return Ok(marker);
        }
        let (toc, re) = self.encode_silk_layer(&pcm16)?;
        // The SILK layer has no rate control (its quantizer targets a
        // fixed quality); when it alone exceeds the payload budget the
        // packet cannot be emitted. The analysis state has already
        // advanced (as with the SILK CBR helper), so pick payloads
        // with headroom for the configured content.
        if re.tell() > payload_bytes as u32 * 8 {
            return Err(Error::MalformedPacket);
        }
        self.finish_with_celt(pcm, toc, re, payload_bytes, RedundancyPlan::None)
    }

    /// Encode one packet with a VBR-elected payload size, raising the
    /// election to the SILK-layer floor when the elected size cannot
    /// carry the coded SILK frame plus a working CELT tail.
    ///
    /// The §4.2 SILK layer is coded first at its natural (quality-
    /// driven) size; `elected_payload_bytes` is then honoured when it
    /// leaves room, and otherwise raised to
    /// `ceil(silk_bits / 8) + HYBRID_MIN_CELT_TAIL_BYTES` (capped at
    /// the §3.2.1 1275-byte frame limit — a SILK frame that busts even
    /// that is rejected). Returns the finished packet; its length is
    /// `1 + actual_payload` where `actual_payload >= 2`.
    pub fn encode_packet_elected<S: PcmSample>(
        &mut self,
        pcm: &[S],
        elected_payload_bytes: usize,
    ) -> Result<Vec<u8>, Error> {
        self.encode_packet_elected_with(pcm, elected_payload_bytes, RedundancyPlan::None)
    }

    /// [`Self::encode_packet_elected`] carrying §4.5.1 transition side
    /// information per `plan` (the redundant frame's bytes are part
    /// of the elected payload; the SILK floor is raised to fit them).
    /// A §2.1.9 DTX-suppressed packet carries no redundancy (the
    /// 1-byte marker is returned as is).
    pub fn encode_packet_elected_with<S: PcmSample>(
        &mut self,
        pcm: &[S],
        elected_payload_bytes: usize,
        plan: RedundancyPlan,
    ) -> Result<Vec<u8>, Error> {
        if pcm.len() != self.n {
            return Err(Error::MalformedPacket);
        }
        let pcm48: Vec<f64> = pcm.iter().map(|&v| v.to_f64()).collect();
        let pcm16 = self.decimate(pcm);
        if let Some(marker) = self.dtx_gate(&pcm16)? {
            return Ok(marker);
        }
        let hard = self.analyzer.hard_ceiling();
        let split = LayerSplit::for_frame(self.silk_share, hf_fraction(&pcm48, 1), plan.bytes());
        let silk_target = silk_share_target(elected_payload_bytes, plan.bytes(), split, hard);
        let retry = (hard && self.pending_fec.is_some()).then(|| self.clone());
        let (mut toc, mut re) = self.elect_silk_layer(&pcm16, silk_target)?;
        let over = |re: &RangeEncoder| {
            hybrid_payload_floor(
                (re.tell() as usize).div_ceil(8),
                plan.bytes(),
                elected_payload_bytes,
                hard,
                split.celt_tail,
            ) > elected_payload_bytes
        };
        if let Some(mut base) = retry
            && over(&re)
        {
            // §2.1.7 FEC is best effort: under a hard ceiling (§2.1.8
            // CBR) a packet that cannot hold its LBRR frame goes
            // without it rather than bust the budget.
            base.pending_fec = None;
            let (t2, re2) = base.elect_silk_layer(&pcm16, silk_target)?;
            if re2.tell() < re.tell() {
                *self = base;
                (toc, re) = (t2, re2);
            }
        }
        let silk_bytes = (re.tell() as usize).div_ceil(8);
        let floor = hybrid_payload_floor(
            silk_bytes,
            plan.bytes(),
            elected_payload_bytes,
            hard,
            split.celt_tail,
        );
        if floor > MAX_FRAME_BYTES {
            return Err(Error::MalformedPacket);
        }
        let payload_bytes = elected_payload_bytes.clamp(floor, MAX_FRAME_BYTES);
        self.finish_with_celt(pcm, toc, re, payload_bytes, plan)
    }

    /// Code the SILK layer at the pulse-RMS knob that lands its bytes
    /// on `target_bytes` (secant election over cloned state; the
    /// adopted clone's analyzer carries the knob as the next packet's
    /// warm start).
    fn elect_silk_layer(
        &mut self,
        pcm16: &[f32],
        target_bytes: usize,
    ) -> Result<(u8, RangeEncoder), Error> {
        // The noise-shaping chirps follow the SILK layer's own rate
        // (its share of the payload), like a SILK-only stream's.
        let seconds = self.n as f64 / 48_000.0;
        self.analyzer
            .note_shaping_rate(target_bytes as f64 * 8.0 / seconds, seconds);
        let start = self.analyzer.pulse_target();
        let hard = self.analyzer.hard_ceiling();
        let (adopted, product) = elect_by_size(self, start, target_bytes, hard, |enc, q| {
            enc.analyzer.set_pulse_target(q);
            let (toc, re) = enc.encode_silk_layer(pcm16)?;
            let size = (re.tell() as usize).div_ceil(8);
            Ok(((toc, re), size, false))
        })?;
        *self = adopted;
        Ok(product)
    }

    /// The carried CELT state (see
    /// [`crate::celt_packet_encode::CeltEncoder::celt_state_mut`]).
    pub(crate) fn celt_state_mut(&mut self) -> &mut CeltEncoderState {
        &mut self.celt
    }

    /// Replace the carried CELT state (geometry re-applied).
    pub(crate) fn adopt_celt_state(&mut self, mut state: CeltEncoderState) {
        state.set_geometry(1, self.n);
        self.celt = state;
    }

    /// The WB SILK analyzer (the §4.5.2 "SILK decoder state" mirror —
    /// carried across the normative WB SILK ↔ Hybrid transitions,
    /// which reset neither side's SILK state).
    pub(crate) fn silk_analyzer_mut(&mut self) -> &mut ChannelAnalyzer {
        &mut self.analyzer
    }

    /// Re-prime the 48 → 16 kHz decimator from recent 48 kHz input
    /// (mono samples, oldest first).
    pub(crate) fn prime_decimator(&mut self, recent48: &[f64]) {
        self.decim.prime(recent48);
    }

    /// Drop any pending §4.2.5 LBRR material (a configuration switch
    /// changes the rate the previous packet was analysed at).
    pub(crate) fn drop_pending_fec(&mut self) {
        self.pending_fec = None;
    }

    /// 48 kHz → WB internal rate (advances the decimator history —
    /// input-side state, rolled for suppressed packets too).
    fn decimate<S: PcmSample>(&mut self, pcm: &[S]) -> Vec<f32> {
        let pcm48: Vec<f64> = pcm.iter().map(|&v| v.to_f64()).collect();
        self.decim.process(&pcm48)
    }

    /// §2.1.9 DTX gate: run the driver on this packet's activity;
    /// when it suppresses, roll the analysis lookback, freeze every
    /// decoder-authoritative mirror (SILK synthesis state and the
    /// CELT energy/synthesis carries alike — the decoder decodes
    /// nothing for a zero-length frame), drop the (inactive) pending
    /// redundancy, and return the 1-byte TOC-only marker. When the
    /// packet is the first CODED one after a run, arm the resume
    /// treatment: CELT energies intra + SILK frame without LTP.
    fn dtx_gate(&mut self, pcm16: &[f32]) -> Result<Option<Vec<u8>>, Error> {
        let all_inactive = interval_rms(pcm16) < ACTIVITY_RMS;
        let lbrr_pending_active = self
            .pending_fec
            .as_ref()
            .is_some_and(|p| interval_rms(&p.pcm16) >= ACTIVITY_RMS);
        if self.dtx.step(
            all_inactive,
            lbrr_pending_active,
            u32::from(self.frame_tenths_ms),
        ) {
            self.analyzer.skip_frame_untransmitted(pcm16);
            self.lbrr_prev_rms = interval_rms(pcm16);
            self.pending_fec = None;
            let toc = OpusTocByte::compose_byte(
                Mode::Hybrid,
                self.bandwidth,
                self.frame_tenths_ms,
                false,
                FrameCountCode::One,
            )?;
            return Ok(Some(vec![toc]));
        }
        if self.dtx.take_resume() {
            self.celt.force_intra = true;
            self.analyzer.set_force_unvoiced(true);
        }
        Ok(None)
    }

    /// Phase 1: the §4.2 SILK layer (decimate to the WB internal rate
    /// and encode one SILK frame — a Hybrid frame carries exactly one)
    /// on a fresh range coder. Independent of the final payload size.
    fn encode_silk_layer(&mut self, pcm16: &[f32]) -> Result<(u8, RangeEncoder), Error> {
        let toc = OpusTocByte::compose_byte(
            Mode::Hybrid,
            self.bandwidth,
            self.frame_tenths_ms,
            false,
            FrameCountCode::One,
        )?;
        let mut re = RangeEncoder::new();

        // §4.2.5 / §2.1.7: this packet's LBRR frame is a reduced-rate
        // re-encode of the PREVIOUS packet's SILK band, from the
        // pre-packet analyzer snapshot (exactly the SILK-only path,
        // one frame per Hybrid packet). The §2.1.7 importance gate
        // applies at low declared loss.
        let lbrr_frame: Option<AnalyzedFrame> = match self.pending_fec.take() {
            Some(pending) => {
                let mut la = pending.analyzer;
                la.rearm_for_lbrr();
                let rms = interval_rms(&pending.pcm16);
                let important = !(1..=LBRR_ONSET_ONLY_MAX_LOSS_PERC).contains(&self.loss_perc)
                    || lbrr_interval_is_onset(rms, self.lbrr_prev_rms);
                self.lbrr_prev_rms = rms;
                let f = la.analyze_frame_sized(&pending.pcm16, true, self.silk_frame_size)?;
                (f.header.frame_type >= 2 && important).then_some(f)
            }
            None => None,
        };
        if self.fec {
            self.pending_fec = Some(PendingFecHybridMono {
                pcm16: pcm16.to_vec(),
                analyzer: self.analyzer.clone(),
            });
        }

        let analyzed = self
            .analyzer
            .analyze_frame_sized(pcm16, true, self.silk_frame_size)?;
        // Clear a one-shot §2.1.9 resume treatment (see `dtx_gate`).
        self.analyzer.set_force_unvoiced(false);
        let vad = analyzed.header.frame_type >= 2;
        let header = SilkHeaderBits {
            num_silk_frames: 1,
            mid: SilkChannelHeader {
                vad_flags: u8::from(vad),
                lbrr_flag: lbrr_frame.is_some(),
            },
            side: None,
            // n = 1: the global LBRR flag IS the per-frame flag.
            per_frame_lbrr: PerFrameLbrr {
                mid: u8::from(lbrr_frame.is_some()),
                side: 0,
            },
        };
        header.encode(&mut re)?;
        // §4.2.5: the LBRR frame precedes the regular frame, coded
        // like a first-in-sequence active frame (independent gain,
        // absolute lag, §4.2.7.6.3 scaling present).
        if let Some(lf) = &lbrr_frame {
            let cfg = SilkFrameConfig {
                bandwidth: Bandwidth::Wb,
                frame_size: self.silk_frame_size,
                voice_active: true,
                first_subframe_independent: true,
                previous_log_gain: None,
                previous_primary_lag: None,
                ltp_scaling_present: true,
                lsf_interp_after_reset: true,
                previous_nlsf_q15: None,
                previous_nlsf_len: 0,
                stereo: None,
            };
            let _ = encode_silk_frame(&mut re, cfg, &lf.symbols())?;
        }
        let cfg = SilkFrameConfig {
            bandwidth: Bandwidth::Wb,
            frame_size: self.silk_frame_size,
            voice_active: vad,
            first_subframe_independent: true,
            previous_log_gain: None,
            previous_primary_lag: None,
            ltp_scaling_present: true,
            lsf_interp_after_reset: true,
            previous_nlsf_q15: None,
            previous_nlsf_len: 0,
            stereo: None,
        };
        let _decoded = encode_silk_frame(&mut re, cfg, &analyzed.symbols())?;
        Ok((toc, re))
    }

    /// Phase 2: the §4.5.1.1 redundancy side information and the §4.3
    /// CELT layer (bands 17..) on the same coder, finalized to exactly
    /// `payload_bytes` bytes (see [`finish_hybrid_celt`]).
    fn finish_with_celt<S: PcmSample>(
        &mut self,
        pcm: &[S],
        toc: u8,
        re: RangeEncoder,
        payload_bytes: usize,
        plan: RedundancyPlan,
    ) -> Result<Vec<u8>, Error> {
        finish_hybrid_celt(
            &mut self.celt,
            pcm,
            toc,
            re,
            payload_bytes,
            self.end_band,
            self.lm,
            self.bandwidth,
            plan,
        )
    }
}

/// A stereo Hybrid packet encoder (configs 12–15 with the stereo
/// flag): the §4.2.2 WB SILK stereo layer (one mid frame with the
/// §4.2.7.1 weights + §4.2.7.2 mid-only escape, then the side frame)
/// and the stereo §4.3 CELT layer for bands 17.., sharing one range
/// coder on the mono encoder's delay-matched timeline (the §4.2.8
/// stereo unmix carries the same one-sample internal-rate delay as
/// the mono path).
#[derive(Debug, Clone)]
pub struct HybridEncoderStereo {
    mid: ChannelAnalyzer,
    side: ChannelAnalyzer,
    downmix: StereoDownmixState,
    /// Previous packet's trailing raw-mid sample (the §4.2.8 `p0`
    /// boundary term of the weight estimate).
    prev_mid: f32,
    celt: CeltEncoderState,
    decim_l: Decimator48To16,
    decim_r: Decimator48To16,
    bandwidth: Bandwidth,
    frame_tenths_ms: u16,
    silk_frame_size: SilkFrameSize,
    end_band: usize,
    lm: i32,
    n: usize,
    /// §4.2.5 LBRR (in-band FEC) emission switch.
    fec: bool,
    /// The previous packet's mix products + pre-packet analyzer
    /// snapshots (see [`crate::silk_encoder::SilkEncoderStereo`]).
    pending_fec: Option<PendingFecHybridStereo>,
    /// §2.1.7 expected packet-loss percentage (0 = knob unset).
    loss_perc: u8,
    /// Previous LBRR-processed interval's MID RMS (§2.1.7 onset
    /// baseline).
    lbrr_prev_rms: f64,
    /// §2.1.9 DTX driver.
    dtx: DtxState,
    /// SILK-layer share of the elected payload.
    silk_share: f64,
    /// Running side-channel share of the SILK layer's bits (see
    /// [`crate::silk_encoder::note_stereo_shaping_rates`]).
    side_share: Option<f64>,
}

/// The previous stereo Hybrid packet's material a FEC-enabled encoder
/// keeps: the §4.2.8 downmix products and coded weights from the
/// regular pass (so the redundant copy codes the identical mix),
/// whether an ACTIVE side frame was coded, and the pre-packet
/// analyzer snapshots.
#[derive(Debug, Clone)]
struct PendingFecHybridStereo {
    mid_pcm: Vec<f32>,
    side_pcm: Vec<f32>,
    side_active: bool,
    weights: StereoWeightSymbols,
    mid_analyzer: ChannelAnalyzer,
    side_analyzer: ChannelAnalyzer,
}

impl HybridEncoderStereo {
    /// New stereo Hybrid encoder. `bandwidth` is SWB or FB;
    /// `frame_tenths_ms` is 100 or 200 (10 / 20 ms).
    pub fn new(bandwidth: Bandwidth, frame_tenths_ms: u16) -> Result<Self, Error> {
        let end_band = match bandwidth {
            Bandwidth::Swb => 19,
            Bandwidth::Fb => 21,
            _ => return Err(Error::MalformedPacket),
        };
        let (lm, silk_frame_size) = match frame_tenths_ms {
            100 => (2i32, SilkFrameSize::TenMs),
            200 => (3, SilkFrameSize::TwentyMs),
            _ => return Err(Error::MalformedPacket),
        };
        let _ = OpusTocByte::compose_byte(
            Mode::Hybrid,
            bandwidth,
            frame_tenths_ms,
            true,
            FrameCountCode::One,
        )?;
        let n = 120usize << lm;
        Ok(Self {
            mid: ChannelAnalyzer::new(Bandwidth::Wb)?,
            side: ChannelAnalyzer::new(Bandwidth::Wb)?,
            downmix: StereoDownmixState::new(),
            prev_mid: 0.0,
            celt: CeltEncoderState::new(2, n),
            decim_l: Decimator48To16::new(),
            decim_r: Decimator48To16::new(),
            bandwidth,
            frame_tenths_ms,
            silk_frame_size,
            end_band,
            lm,
            n,
            fec: false,
            pending_fec: None,
            loss_perc: 0,
            lbrr_prev_rms: 0.0,
            dtx: DtxState::default(),
            silk_share: HYBRID_SILK_SHARE,
            side_share: None,
        })
    }

    /// Enable / disable §2.1.9 discontinuous transmission (see
    /// [`HybridEncoderMono::set_dtx`]): the activity gate runs on the
    /// decimated mid/side pair; the marker carries the stereo Hybrid
    /// TOC.
    /// Share of the elected payload (after redundancy) the WB SILK
    /// layer targets (clamped to `0.3..=0.9`; default
    /// [`HYBRID_SILK_SHARE`]).
    pub fn set_silk_share(&mut self, share: f64) {
        self.silk_share = share.clamp(0.3, 0.9);
    }

    /// See [`ChannelAnalyzer::set_hard_ceiling`].
    pub fn set_hard_ceiling(&mut self, hard: bool) {
        self.mid.set_hard_ceiling(hard);
        self.side.set_hard_ceiling(hard);
    }

    pub fn set_dtx(&mut self, enabled: bool) {
        self.dtx.enabled = enabled;
        self.dtx.reset();
    }

    /// Enable / disable §4.2.5 LBRR (in-band FEC) emission on the WB
    /// SILK stereo layer (see [`HybridEncoderMono::set_fec`]).
    pub fn set_fec(&mut self, enabled: bool) {
        self.fec = enabled;
        self.mid.set_envelope_rd(!enabled);
        self.side.set_envelope_rd(!enabled);
        if !enabled {
            self.pending_fec = None;
        }
    }

    /// §2.1.7 loss-optimised LBRR (see
    /// [`HybridEncoderMono::set_packet_loss_perc`]): the onset gate
    /// is decided on the mid channel, the rate ratio applies to both
    /// channels' re-encoders.
    pub fn set_packet_loss_perc(&mut self, loss_perc: u8) {
        self.loss_perc = loss_perc.min(100);
        let ratio = lbrr_ratio_for_loss(self.loss_perc);
        self.mid.set_lbrr_rate_ratio(ratio);
        self.side.set_lbrr_rate_ratio(ratio);
    }

    /// 48 kHz samples per channel per packet (`pcm` is interleaved
    /// L/R, so `encode_packet` consumes `2 * frame_samples()`).
    #[must_use]
    pub fn frame_samples(&self) -> usize {
        self.n
    }

    /// Reset all carried state (§4.5.2).
    /// Arm the §5.2.3.8 delayed-decision noise shaping quantiser on
    /// both channels of the Hybrid SILK layer (see
    /// [`ChannelAnalyzer::set_nsq_delayed_decision`]).
    pub fn set_nsq_delayed_decision(&mut self, n_states: usize) {
        self.mid.set_nsq_delayed_decision(n_states);
        self.side.set_nsq_delayed_decision(n_states);
    }

    /// Complexity ladder (0..=10; see
    /// [`HybridEncoderMono::set_complexity`]) on both channels.
    pub fn set_complexity(&mut self, complexity: u8) {
        self.set_nsq_delayed_decision(crate::silk_encoder::silk_states_for_complexity(complexity));
    }

    pub fn reset(&mut self) {
        self.mid.reset();
        self.side.reset();
        self.downmix.reset();
        self.prev_mid = 0.0;
        self.celt.reset();
        self.decim_l.reset();
        self.decim_r.reset();
        self.pending_fec = None;
        self.lbrr_prev_rms = 0.0;
        self.dtx.reset();
        self.side_share = None;
    }

    /// Encode one packet: `pcm` holds `2 * frame_samples()` interleaved
    /// L/R 48 kHz samples; the packet is `1 + payload_bytes` bytes
    /// (code 0). As with the mono encoder, a payload the SILK layer
    /// alone overflows is rejected (the analysis state has already
    /// advanced).
    pub fn encode_packet<S: PcmSample>(
        &mut self,
        pcm: &[S],
        payload_bytes: usize,
    ) -> Result<Vec<u8>, Error> {
        if pcm.len() != 2 * self.n {
            return Err(Error::MalformedPacket);
        }
        if !(2..=MAX_FRAME_BYTES).contains(&payload_bytes) {
            return Err(Error::MalformedPacket);
        }
        let (l16, r16) = self.decimate(pcm);
        if let Some(marker) = self.dtx_gate(&l16, &r16)? {
            return Ok(marker);
        }
        let (toc, re) = self.encode_silk_layer(&l16, &r16)?;
        if re.tell() > payload_bytes as u32 * 8 {
            return Err(Error::MalformedPacket);
        }
        self.finish_with_celt(pcm, toc, re, payload_bytes, RedundancyPlan::None)
    }

    /// Encode one packet with a VBR-elected payload size (see
    /// [`HybridEncoderMono::encode_packet_elected`]).
    pub fn encode_packet_elected<S: PcmSample>(
        &mut self,
        pcm: &[S],
        elected_payload_bytes: usize,
    ) -> Result<Vec<u8>, Error> {
        self.encode_packet_elected_with(pcm, elected_payload_bytes, RedundancyPlan::None)
    }

    /// [`Self::encode_packet_elected`] carrying §4.5.1 transition side
    /// information (see [`HybridEncoderMono::encode_packet_elected_with`]).
    pub fn encode_packet_elected_with<S: PcmSample>(
        &mut self,
        pcm: &[S],
        elected_payload_bytes: usize,
        plan: RedundancyPlan,
    ) -> Result<Vec<u8>, Error> {
        if pcm.len() != 2 * self.n {
            return Err(Error::MalformedPacket);
        }
        let pcm48: Vec<f64> = pcm.iter().map(|&v| v.to_f64()).collect();
        let (l16, r16) = self.decimate(pcm);
        if let Some(marker) = self.dtx_gate(&l16, &r16)? {
            return Ok(marker);
        }
        let hard = self.mid.hard_ceiling();
        let split = LayerSplit::for_frame(self.silk_share, hf_fraction(&pcm48, 2), plan.bytes());
        let silk_target = silk_share_target(elected_payload_bytes, plan.bytes(), split, hard);
        let retry = (hard && self.pending_fec.is_some()).then(|| self.clone());
        let (mut toc, mut re) = self.elect_silk_layer(&l16, &r16, silk_target)?;
        let over = |re: &RangeEncoder| {
            hybrid_payload_floor(
                (re.tell() as usize).div_ceil(8),
                plan.bytes(),
                elected_payload_bytes,
                hard,
                split.celt_tail,
            ) > elected_payload_bytes
        };
        if let Some(mut base) = retry
            && over(&re)
        {
            // See the mono arm: LBRR yields to a hard ceiling.
            base.pending_fec = None;
            let (t2, re2) = base.elect_silk_layer(&l16, &r16, silk_target)?;
            if re2.tell() < re.tell() {
                *self = base;
                (toc, re) = (t2, re2);
            }
        }
        let silk_bytes = (re.tell() as usize).div_ceil(8);
        let floor = hybrid_payload_floor(
            silk_bytes,
            plan.bytes(),
            elected_payload_bytes,
            hard,
            split.celt_tail,
        );
        if floor > MAX_FRAME_BYTES {
            return Err(Error::MalformedPacket);
        }
        let payload_bytes = elected_payload_bytes.clamp(floor, MAX_FRAME_BYTES);
        self.finish_with_celt(pcm, toc, re, payload_bytes, plan)
    }

    /// See [`HybridEncoderMono::elect_silk_layer`] (one knob drives
    /// both the mid and the side analyzer).
    fn elect_silk_layer(
        &mut self,
        l16: &[f32],
        r16: &[f32],
        target_bytes: usize,
    ) -> Result<(u8, RangeEncoder), Error> {
        // Per SILK channel, as in the SILK-only stereo encoder.
        let seconds = self.n as f64 / 48_000.0;
        crate::silk_encoder::note_stereo_shaping_rates(
            &mut self.mid,
            &mut self.side,
            target_bytes as f64 * 8.0 / seconds,
            seconds,
            self.side_share,
        );
        let start = self.mid.pulse_target();
        let hard = self.mid.hard_ceiling();
        let (adopted, product) = elect_by_size(self, start, target_bytes, hard, |enc, q| {
            enc.mid.set_pulse_target(q);
            enc.side.set_pulse_target(q);
            let (toc, re) = enc.encode_silk_layer(l16, r16)?;
            let size = (re.tell() as usize).div_ceil(8);
            Ok(((toc, re), size, false))
        })?;
        *self = adopted;
        Ok(product)
    }

    /// The carried CELT state (see [`HybridEncoderMono::celt_state_mut`]).
    pub(crate) fn celt_state_mut(&mut self) -> &mut CeltEncoderState {
        &mut self.celt
    }

    /// Replace the carried CELT state (geometry re-applied).
    pub(crate) fn adopt_celt_state(&mut self, mut state: CeltEncoderState) {
        state.set_geometry(2, self.n);
        self.celt = state;
    }

    /// The carried stereo SILK front end: mid / side analyzers, the
    /// §4.2.8 downmix state and the boundary mid sample (see
    /// [`HybridEncoderMono::silk_analyzer_mut`]).
    pub(crate) fn silk_stereo_parts_mut(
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

    /// Re-prime both decimators from recent 48 kHz input (per
    /// channel, oldest first).
    pub(crate) fn prime_decimators(&mut self, recent_l: &[f64], recent_r: &[f64]) {
        self.decim_l.prime(recent_l);
        self.decim_r.prime(recent_r);
    }

    /// Drop any pending §4.2.5 LBRR material.
    pub(crate) fn drop_pending_fec(&mut self) {
        self.pending_fec = None;
    }

    /// 48 kHz interleaved L/R → WB internal-rate pair (advances the
    /// decimator histories — input-side state, rolled for suppressed
    /// packets too).
    fn decimate<S: PcmSample>(&mut self, pcm: &[S]) -> (Vec<f32>, Vec<f32>) {
        let mut l48 = Vec::with_capacity(self.n);
        let mut r48 = Vec::with_capacity(self.n);
        for pair in pcm.as_chunks::<2>().0 {
            l48.push(pair[0].to_f64());
            r48.push(pair[1].to_f64());
        }
        (self.decim_l.process(&l48), self.decim_r.process(&r48))
    }

    /// §2.1.9 DTX gate on the decimated pair (see the mono
    /// [`HybridEncoderMono::encode_packet`] path): suppression rolls
    /// both analysis lookbacks with the raw mid/side signals, freezes
    /// every decoder-authoritative mirror (both SILK channels, the
    /// §4.2.7.1 unmix-interp history, the CELT carries), and returns
    /// the stereo Hybrid marker; a resume arms intra CELT energies +
    /// LTP-free SILK frames.
    fn dtx_gate(&mut self, l16: &[f32], r16: &[f32]) -> Result<Option<Vec<u8>>, Error> {
        let flen = l16.len();
        let mid_raw: Vec<f32> = l16.iter().zip(r16).map(|(&a, &b)| (a + b) / 2.0).collect();
        let side_raw: Vec<f32> = l16.iter().zip(r16).map(|(&a, &b)| (a - b) / 2.0).collect();
        let all_inactive =
            interval_rms(&mid_raw) < ACTIVITY_RMS && interval_rms(&side_raw) < ACTIVITY_RMS;
        let lbrr_pending_active = self
            .pending_fec
            .as_ref()
            .is_some_and(|p| p.side_active || interval_rms(&p.mid_pcm) >= ACTIVITY_RMS);
        if self.dtx.step(
            all_inactive,
            lbrr_pending_active,
            u32::from(self.frame_tenths_ms),
        ) {
            self.mid.skip_frame_untransmitted(&mid_raw);
            self.side.skip_frame_untransmitted(&side_raw);
            self.prev_mid = mid_raw[flen - 1];
            self.lbrr_prev_rms = interval_rms(&mid_raw);
            self.pending_fec = None;
            let toc = OpusTocByte::compose_byte(
                Mode::Hybrid,
                self.bandwidth,
                self.frame_tenths_ms,
                true,
                FrameCountCode::One,
            )?;
            return Ok(Some(vec![toc]));
        }
        if self.dtx.take_resume() {
            self.celt.force_intra = true;
            self.mid.set_force_unvoiced(true);
            self.side.set_force_unvoiced(true);
        }
        Ok(None)
    }

    /// Phase 1: the §4.2.2 stereo SILK layer on a fresh range coder —
    /// run the §5.2.2 stereo mixing front end on the decimated pair
    /// (weight estimate → quantize → exact §4.2.8 downmix with the
    /// QUANTIZED pair), analyse mid and side, and write header bits +
    /// mid frame (+ side frame unless mid-only), mirroring the
    /// decoder's single-interval stereo walk.
    fn encode_silk_layer(&mut self, l16: &[f32], r16: &[f32]) -> Result<(u8, RangeEncoder), Error> {
        let toc = OpusTocByte::compose_byte(
            Mode::Hybrid,
            self.bandwidth,
            self.frame_tenths_ms,
            true,
            FrameCountCode::One,
        )?;
        let mut re = RangeEncoder::new();
        let flen = l16.len();

        // §5.2.2 stereo mixing (one §4.2.2 interval per Hybrid frame).
        let mid_raw: Vec<f32> = l16.iter().zip(r16).map(|(&a, &b)| (a + b) / 2.0).collect();
        let side_raw: Vec<f32> = l16.iter().zip(r16).map(|(&a, &b)| (a - b) / 2.0).collect();
        let mid_next = mid_raw[flen - 1];
        let target = crate::silk_encoder::estimate_stereo_weights_ridge(
            &mid_raw,
            &side_raw,
            self.prev_mid,
            mid_next,
        )?;
        let weight_symbols = self.mid.quantize_stereo_weights(StereoPredictionWeights {
            w0_q13: target.w0_q13,
            w1_q13: target.w1_q13,
        });
        let decoded_w = weight_symbols.weights();
        let ms = stereo_lr_to_ms(
            Bandwidth::Wb,
            l16,
            r16,
            StereoWeightsQ13 {
                w0_q13: decoded_w.w0_q13,
                w1_q13: decoded_w.w1_q13,
            },
            None,
            &mut self.downmix,
        )?;
        self.prev_mid = mid_raw[flen - 1];

        // §4.2.7.2 mid-only decision.
        let side_energy: f64 = ms.side.iter().map(|&v| (v as f64) * (v as f64)).sum();
        let code_side = !self.mid.floor_encoding()
            && crate::silk_encoder::side_worth_coding(
                (side_energy / flen as f64).sqrt(),
                interval_rms(&ms.mid),
                self.mid.pulse_target(),
            );

        // §4.2.5 / §2.1.7: this packet's LBRR frames re-encode the
        // PREVIOUS packet's mid/side products from the pre-packet
        // analyzer snapshots (exactly the SILK-only stereo path, one
        // §4.2.2 interval per Hybrid packet). Side first — the mid
        // LBRR frame's §4.2.7.2 flag depends on whether a side LBRR
        // frame actually rides.
        let (lbrr_mid, lbrr_side): (Option<AnalyzedFrame>, Option<AnalyzedFrame>) =
            match self.pending_fec.take() {
                Some(pending) => {
                    let mut lm = pending.mid_analyzer;
                    let mut ls = pending.side_analyzer;
                    lm.rearm_for_lbrr();
                    ls.rearm_for_lbrr();
                    let rms = interval_rms(&pending.mid_pcm);
                    let important = !(1..=LBRR_ONSET_ONLY_MAX_LOSS_PERC).contains(&self.loss_perc)
                        || lbrr_interval_is_onset(rms, self.lbrr_prev_rms);
                    self.lbrr_prev_rms = rms;
                    let side_frame = if pending.side_active && important {
                        ls.follow_mid_target(
                            &lm,
                            interval_rms(&pending.side_pcm),
                            interval_rms(&pending.mid_pcm),
                        );
                        let sf =
                            ls.analyze_frame_sized(&pending.side_pcm, true, self.silk_frame_size)?;
                        (sf.header.frame_type >= 2).then_some(sf)
                    } else {
                        None
                    };
                    let mf =
                        lm.analyze_frame_sized(&pending.mid_pcm, true, self.silk_frame_size)?;
                    let mid_frame = if mf.header.frame_type >= 2 && important {
                        let mut mf = mf;
                        mf.header.stereo = Some(pending.weights);
                        // §4.2.7.2 on an LBRR mid frame: present (and
                        // SET) iff no side LBRR frame rides.
                        mf.header.mid_only_flag = if side_frame.is_some() {
                            None
                        } else {
                            Some(true)
                        };
                        Some(mf)
                    } else {
                        None
                    };
                    (mid_frame, side_frame)
                }
                None => (None, None),
            };
        let fec_snapshot = self.fec.then(|| (self.mid.clone(), self.side.clone()));

        // Per-channel analysis (each Hybrid frame is a fresh Opus
        // frame: first-in-packet threading, decoder carry kept inert
        // by the analyzers' gain floors).
        let mut mid_frame = self
            .mid
            .analyze_frame_sized(&ms.mid, true, self.silk_frame_size)?;
        mid_frame.header.stereo = Some(weight_symbols);
        let side_frame = if code_side {
            self.side.follow_mid_target(
                &self.mid,
                (side_energy / flen as f64).sqrt(),
                interval_rms(&ms.mid),
            );
            Some(
                self.side
                    .analyze_frame_sized(&ms.side, true, self.silk_frame_size)?,
            )
        } else {
            // Mid-only: the decoder clears the side carried state
            // after the uncoded side frame — mirror it.
            self.side.reset();
            None
        };
        // Clear a one-shot §2.1.9 resume treatment (see `dtx_gate`).
        self.mid.set_force_unvoiced(false);
        self.side.set_force_unvoiced(false);
        let side_active = side_frame
            .as_ref()
            .is_some_and(|f| f.header.frame_type >= 2);
        // §4.2.7.2: flag present iff the side VAD is clear for the
        // interval; set iff no side frame is coded at all.
        mid_frame.header.mid_only_flag = if side_active {
            None
        } else {
            Some(side_frame.is_none())
        };
        // A coded-but-inactive side frame keeps the flag present and
        // cleared; the frame itself still rides the bitstream.

        // Arm the NEXT packet's redundancy from THIS packet's mix
        // products and pre-packet snapshots.
        if let Some((mid_analyzer, side_analyzer)) = fec_snapshot {
            self.pending_fec = Some(PendingFecHybridStereo {
                mid_pcm: ms.mid.clone(),
                side_pcm: ms.side.clone(),
                side_active,
                weights: weight_symbols,
                mid_analyzer,
                side_analyzer,
            });
        }

        let header = SilkHeaderBits {
            num_silk_frames: 1,
            mid: SilkChannelHeader {
                vad_flags: u8::from(mid_frame.header.frame_type >= 2),
                lbrr_flag: lbrr_mid.is_some(),
            },
            side: Some(SilkChannelHeader {
                vad_flags: u8::from(side_active),
                lbrr_flag: lbrr_side.is_some(),
            }),
            // n = 1: the global LBRR flags ARE the per-frame flags.
            per_frame_lbrr: PerFrameLbrr {
                mid: u8::from(lbrr_mid.is_some()),
                side: u8::from(lbrr_side.is_some()),
            },
        };
        header.encode(&mut re)?;

        // §4.2.5: the LBRR frames precede the regular frames, mid
        // then side, each coded like a first-in-sequence active frame.
        if let Some(lf) = &lbrr_mid {
            let cfg = SilkFrameConfig {
                bandwidth: Bandwidth::Wb,
                frame_size: self.silk_frame_size,
                voice_active: true,
                first_subframe_independent: true,
                previous_log_gain: None,
                previous_primary_lag: None,
                ltp_scaling_present: true,
                lsf_interp_after_reset: true,
                previous_nlsf_q15: None,
                previous_nlsf_len: 0,
                stereo: Some(StereoHeaderContext {
                    has_mid_only_flag: lbrr_side.is_none(),
                }),
            };
            let _ = encode_silk_frame(&mut re, cfg, &lf.symbols())?;
        }
        if let Some(sf) = &lbrr_side {
            let cfg = SilkFrameConfig {
                bandwidth: Bandwidth::Wb,
                frame_size: self.silk_frame_size,
                voice_active: true,
                first_subframe_independent: true,
                previous_log_gain: None,
                previous_primary_lag: None,
                ltp_scaling_present: true,
                lsf_interp_after_reset: true,
                previous_nlsf_q15: None,
                previous_nlsf_len: 0,
                stereo: None,
            };
            let _ = encode_silk_frame(&mut re, cfg, &sf.symbols())?;
        }

        let stereo_ctx = StereoHeaderContext {
            has_mid_only_flag: !side_active,
        };
        let mid_cfg = SilkFrameConfig {
            bandwidth: Bandwidth::Wb,
            frame_size: self.silk_frame_size,
            voice_active: mid_frame.header.frame_type >= 2,
            first_subframe_independent: true,
            previous_log_gain: None,
            previous_primary_lag: None,
            ltp_scaling_present: true,
            lsf_interp_after_reset: true,
            previous_nlsf_q15: None,
            previous_nlsf_len: 0,
            stereo: Some(stereo_ctx),
        };
        let _ = encode_silk_frame(&mut re, mid_cfg, &mid_frame.symbols())?;
        let before_side = re.tell();
        if let Some(side) = &side_frame {
            let side_cfg = SilkFrameConfig {
                bandwidth: Bandwidth::Wb,
                frame_size: self.silk_frame_size,
                voice_active: side_active,
                first_subframe_independent: true,
                previous_log_gain: None,
                previous_primary_lag: None,
                ltp_scaling_present: true,
                lsf_interp_after_reset: true,
                previous_nlsf_q15: None,
                previous_nlsf_len: 0,
                stereo: None,
            };
            let _ = encode_silk_frame(&mut re, side_cfg, &side.symbols())?;
        }
        crate::silk_encoder::update_side_share(
            &mut self.side_share,
            re.tell() - before_side,
            re.tell(),
        );
        Ok((toc, re))
    }

    /// Phase 2: identical to the mono encoder's (see
    /// [`finish_hybrid_celt`]).
    fn finish_with_celt<S: PcmSample>(
        &mut self,
        pcm: &[S],
        toc: u8,
        re: RangeEncoder,
        payload_bytes: usize,
        plan: RedundancyPlan,
    ) -> Result<Vec<u8>, Error> {
        finish_hybrid_celt(
            &mut self.celt,
            pcm,
            toc,
            re,
            payload_bytes,
            self.end_band,
            self.lm,
            self.bandwidth,
            plan,
        )
    }
}

impl HybridEncoderMono {
    /// Suppress the next packet (see
    /// [`crate::silk_encoder::DtxState::force_suppress_next`]).
    pub(crate) fn suppress_next_packet(&mut self) {
        self.dtx.force_suppress_next();
    }
}

impl HybridEncoderStereo {
    /// Suppress the next packet (see
    /// [`crate::silk_encoder::DtxState::force_suppress_next`]).
    pub(crate) fn suppress_next_packet(&mut self) {
        self.dtx.force_suppress_next();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §4.5.1.1: a planned redundant frame whose SILK layer leaves
    /// fewer than 37 bits is refused (the decoder could not read its
    /// flag), never silently dropped; so is one whose flag fits but
    /// whose main layer, shrunk by the redundant bytes (§4.5.1.3),
    /// cannot hold the SILK layer plus the redundancy symbols. With
    /// room for both the same plan is carried.
    #[test]
    fn redundancy_without_the_37_bit_window_is_refused() {
        let pcm: Vec<i16> = (0..960)
            .map(|i| (8_000.0 * (i as f64 * 0.05).sin()) as i16)
            .collect();
        let mut enc = HybridEncoderMono::new(Bandwidth::Fb, 200).unwrap();
        let pcm16 = enc.decimate(&pcm);
        let (toc, re) = enc.encode_silk_layer(&pcm16).unwrap();
        let silk_bytes = (re.tell() as usize).div_ceil(8);
        let red = REDUNDANT_FRAME_MIN_BYTES + 8;
        // 2 bytes past SILK: < 37 bits for the flag.
        let mut closed = enc.clone();
        let r = closed.finish_with_celt(
            &pcm,
            toc,
            re.clone(),
            silk_bytes + 2,
            RedundancyPlan::End { bytes: red },
        );
        assert!(r.is_err(), "closed window must refuse the plan");
        // 2 bytes past SILK + redundancy: the window (measured on the
        // whole frame) is open, but the ~21 bits of redundancy
        // symbols overrun the shrunk main layer.
        let mut tight = enc.clone();
        let r = tight.finish_with_celt(
            &pcm,
            toc,
            re.clone(),
            silk_bytes + red + 2,
            RedundancyPlan::End { bytes: red },
        );
        assert!(r.is_err(), "main-layer overrun must refuse the plan");
        let r = enc.finish_with_celt(
            &pcm,
            toc,
            re,
            silk_bytes + red + HYBRID_MIN_CELT_TAIL_BYTES,
            RedundancyPlan::End { bytes: red },
        );
        let packet = r.expect("open window carries the plan");
        let mut dec = crate::decoder::OpusDecoder::new();
        let out = dec.decode_packet(&packet).unwrap();
        assert_eq!(out.samples_per_channel(), 960);
        // §6: the final range XORs in the redundant frame's — the
        // decoder read it.
        let main = enc.celt.frame_rng();
        let redundant = enc.celt.redundant_rng();
        assert_ne!(redundant, 0);
        assert_eq!(dec.final_range(), main ^ redundant);
    }

    /// A tight-budget test signal: a tone, LCG noise and (on odd
    /// frames) a click, so frames go transient and non-transient.
    fn tight_budget_frame(frame: usize, n: usize, channels: usize) -> Vec<i16> {
        let mut seed = 0x1234_5678u32 ^ (frame as u32).wrapping_mul(0x9e37_79b9);
        (0..n * channels)
            .map(|k| {
                let i = (frame * n + k / channels) as f64;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = f64::from((seed >> 16) as i16) * 0.25;
                let tone = 9_000.0 * (i * (0.03 + 0.01 * (k % channels) as f64)).sin();
                let click = if frame % 2 == 1 && (k / channels) == n / 2 {
                    20_000.0
                } else {
                    0.0
                };
                (tone + noise + click).clamp(-32_768.0, 32_767.0) as i16
            })
            .collect()
    }

    /// Every way the CELT layer is finished at a tight budget —
    /// payloads from SILK + redundancy up through a few dozen bytes,
    /// with and without end-position redundancy, mono and stereo,
    /// 10 and 20 ms — stays inside the main layer (the
    /// `hybrid CELT layer bust` debug assertion) or is refused, and
    /// each carried frame decodes to the encoder's final range.
    #[test]
    fn tight_hybrid_budgets_never_overrun_the_main_layer() {
        let plans = [
            0usize,
            REDUNDANT_FRAME_MIN_BYTES,
            REDUNDANT_FRAME_MIN_BYTES + 8,
        ];
        let mut carried = 0usize;
        for &(bw, tenths) in &[(Bandwidth::Fb, 200u16), (Bandwidth::Swb, 100)] {
            for stereo in [false, true] {
                let channels = 1 + usize::from(stereo);
                let mut mono = HybridEncoderMono::new(bw, tenths).unwrap();
                let mut st = HybridEncoderStereo::new(bw, tenths).unwrap();
                let n = usize::from(tenths) * 48 / 10;
                let mut dec = crate::decoder::OpusDecoder::new();
                for frame in 0..3 {
                    let pcm = tight_budget_frame(frame, n, channels);
                    let (toc, re) = if stereo {
                        let (l, r) = st.decimate(&pcm);
                        st.encode_silk_layer(&l, &r).unwrap()
                    } else {
                        let p16 = mono.decimate(&pcm);
                        mono.encode_silk_layer(&p16).unwrap()
                    };
                    let silk_bytes = (re.tell() as usize).div_ceil(8);
                    for &red in &plans {
                        for extra in (0..24).chain([32, 48, 80]) {
                            let payload = silk_bytes + red + extra;
                            if payload > MAX_FRAME_BYTES {
                                continue;
                            }
                            let plan = if red == 0 {
                                RedundancyPlan::None
                            } else {
                                RedundancyPlan::End { bytes: red }
                            };
                            let (r, celt) = if stereo {
                                let mut e = st.clone();
                                let r = e.finish_with_celt(&pcm, toc, re.clone(), payload, plan);
                                (r, e.celt)
                            } else {
                                let mut e = mono.clone();
                                let r = e.finish_with_celt(&pcm, toc, re.clone(), payload, plan);
                                (r, e.celt)
                            };
                            let Ok(packet) = r else {
                                assert!(red > 0, "a plain frame is never refused");
                                continue;
                            };
                            assert_eq!(packet.len(), 1 + payload);
                            let mut d = dec.clone();
                            d.decode_packet(&packet).unwrap();
                            let want = if red == 0 {
                                celt.frame_rng()
                            } else {
                                celt.frame_rng() ^ celt.redundant_rng()
                            };
                            assert_eq!(
                                d.final_range(),
                                want,
                                "stereo={stereo} bw={bw:?} frame={frame} red={red} payload={payload}"
                            );
                            carried += 1;
                        }
                    }
                    // Commit a plain mid-rate frame to move the stream on.
                    let payload = silk_bytes + 40;
                    let packet = if stereo {
                        st.finish_with_celt(&pcm, toc, re, payload, RedundancyPlan::None)
                    } else {
                        mono.finish_with_celt(&pcm, toc, re, payload, RedundancyPlan::None)
                    }
                    .unwrap();
                    dec.decode_packet(&packet).unwrap();
                }
            }
        }
        assert!(carried > 300, "only {carried} frames carried");
    }

    #[test]
    fn decimator_peak_sits_near_82_samples() {
        let mut d = Decimator48To16::new();
        // Impulse at 48 kHz position 300 → output peak at 16 kHz
        // position (300 + 82) / 3.
        let mut input = vec![0.0f64; 3 * 400];
        input[300] = 32768.0;
        let out = d.process(&input);
        let peak = out
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .unwrap()
            .0;
        let expect = (300 + 82) / 3;
        assert!(
            (peak as i64 - expect as i64).abs() <= 1,
            "peak {peak} expect {expect}"
        );
    }

    /// Phase delay (48 kHz samples) of encoder decimator → `extra`
    /// internal samples of delay → the decoder's §4.2.9 resampler, at
    /// `f` Hz, measured on a steady tone.
    fn chain_phase_delay(ratio: usize, taps: usize, extra: usize, f: f64) -> f64 {
        let bw = match ratio {
            6 => Bandwidth::Nb,
            4 => Bandwidth::Mb,
            _ => Bandwidth::Wb,
        };
        let mut d = Decimator48::aligned(ratio, taps, extra);
        let mut up = SilkUpsampler::new(bw, SilkChannelPath::Mono).unwrap();
        let w = std::f64::consts::TAU * f / 48_000.0;
        let n = 48_000;
        let x: Vec<f64> = (0..n).map(|i| 9_000.0 * (w * i as f64).sin()).collect();
        let mut internal: Vec<f32> = vec![0.0; extra];
        internal.extend(d.process(&x));
        internal.truncate(n / ratio);
        let mut y = Vec::new();
        for blk in internal.chunks(480 / ratio) {
            let mut o = vec![0f32; blk.len() * ratio];
            up.process(blk, &mut o);
            y.extend(o);
        }
        let (mut s, mut c) = (0.0, 0.0);
        for (i, &v) in y.iter().enumerate().skip(9_600) {
            s += f64::from(v) * (w * i as f64).sin();
            c += f64::from(v) * (w * i as f64).cos();
        }
        let period = 48_000.0 / f;
        let mut delay = (-c).atan2(s) / w;
        while delay < SILK_CHAIN_DELAY_48K - period / 2.0 {
            delay += period;
        }
        while delay > SILK_CHAIN_DELAY_48K + period / 2.0 {
            delay -= period;
        }
        delay
    }

    /// The decimators equalise the decoder resampler's frequency-
    /// dependent delay: encoder decimator + §4.2.8 delay + §4.2.9
    /// resampler lands within 0.2 samples (4 µs) of the 120-sample
    /// timeline across the 92% pass band of every internal band (the
    /// linear-phase design missed by up to 4.3 samples at the NB band
    /// edge). The widest miss, 0.15 samples, is at 100 Hz on the NB
    /// designs; from 350 Hz up every design is within 0.05.
    #[test]
    fn decimator_chain_lands_on_the_120_sample_timeline() {
        for (ratio, taps, extra) in [
            (6, 177, 1),
            (4, 167, 1),
            (3, 165, 1),
            (6, 165, 2),
            (3, 159, 2),
        ] {
            let edge = DECIM_PASS_FRACTION * 24_000.0 / ratio as f64;
            let mut f = 100.0;
            while f <= edge {
                let d = chain_phase_delay(ratio, taps, extra, f);
                assert!(
                    (d - SILK_CHAIN_DELAY_48K).abs() <= 0.2,
                    "ratio {ratio} taps {taps}: {f} Hz delay {d:.3}"
                );
                f += 250.0;
            }
        }
    }

    #[test]
    fn rejects_bad_configs() {
        assert!(HybridEncoderMono::new(Bandwidth::Nb, 200).is_err());
        assert!(HybridEncoderMono::new(Bandwidth::Fb, 400).is_err());
        assert!(HybridEncoderMono::new(Bandwidth::Fb, 200).is_ok());
    }
}
