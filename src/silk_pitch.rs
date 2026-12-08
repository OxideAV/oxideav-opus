//! Open-loop pitch analysis for the SILK encoder — RFC 6716 §5.2.3.2.
//!
//! Finds the voiced/unvoiced classification, the per-subframe pitch
//! lags, and their quantisation to the §4.2.7.6.1 wire indices
//! (primary lag high/low or relative delta + contour codebook index).
//!
//! The search follows §5.2.3.2's coarse-to-fine outline on the
//! LPC-whitened input:
//!
//!  1. The whitened signal is low-passed and decimated to 4 kHz and
//!     correlated over the whole lag range. Each subframe may drift by
//!     one 4 kHz sample from the frame lag, so a gliding pitch (several
//!     samples over a 20 ms frame at the internal rate, where the
//!     whitened pitch pulses are only a sample or two wide) still
//!     correlates. The correlation carries the §5.2.3.2 "small bias
//!     towards short lags to avoid ending up with a multiple of the
//!     true pitch lag", and the best few lags go on.
//!  2. Around each, every primary lag and every Table 33-36 contour
//!     codebook entry is scored at the internal rate by the frame's
//!     normalized correlation at the per-subframe lags the decoder
//!     will reconstruct (primary + offset, clamped exactly as
//!     §4.2.7.6.1 does). The lags and the contour are thereby chosen
//!     jointly, for prediction rather than for a lag-distance fit.
//!  3. The frame is voiced when the best (unbiased) score exceeds
//!     [`PITCH_CORR_THRESHOLD`].
//!
//! The caller hands the analysis the whitened signal (see
//! [`crate::silk_lpc_analysis::lpc_residual`]) as one contiguous
//! buffer with at least `lag_max` history samples ahead of the frame.
//!
//! All truth is taken from RFC 6716 §4.2.7.6.1 (wire semantics) and
//! §5.2.3.2 (analysis outline). No external library source is
//! consulted.

use crate::Error;
use crate::silk_lpc_synth::subframe_samples;
use crate::silk_ltp::{LagSymbols, contour_codebook_len, contour_offsets, lag_range};
use crate::toc::Bandwidth;

/// Voicing decision threshold on the contour-aligned normalized
/// correlation (encoder freedom; §5.2.3.2's reference threshold adapts
/// to speech activity and spectral tilt, which this front end does not
/// model).
pub const PITCH_CORR_THRESHOLD: f64 = 0.45;

/// Strength of the short-lag bias: a score is scaled by
/// `1 - BIAS * log2(lag / lag_min) / log2(lag_max / lag_min)`.
const SHORT_LAG_BIAS: f64 = 0.1;

/// Lags kept from the 4 kHz search for the full-rate refinement.
const STAGE1_CANDIDATES: usize = 3;

/// Result of the §5.2.3.2 pitch analysis for one SILK frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PitchAnalysis {
    /// Voicing decision (correlation above [`PITCH_CORR_THRESHOLD`]).
    pub voiced: bool,
    /// Best contour-aligned normalized correlation of the frame
    /// (unbiased, for diagnostics / mode decisions).
    pub correlation: f64,
    /// The quantized primary lag the decoder will reconstruct.
    pub primary_lag: i32,
    /// Chosen Table 33-36 contour codebook index.
    pub contour_index: u8,
    /// The DECODED per-subframe lags (primary + contour offset,
    /// clamped) — exactly what §4.2.7.6.1 reconstructs. Only
    /// `num_subframes` entries are valid.
    pub subframe_lags: [i32; 4],
}

/// Run the open-loop pitch analysis over one SILK frame.
///
/// * `x` — whitened signal, containing `frame_start` history samples
///   followed by the frame itself. `frame_start` must be at least the
///   bandwidth's `lag_max` and `x.len() - frame_start` must equal
///   `num_subframes * subframe_samples(bandwidth)`.
/// * `num_subframes` — 2 (10 ms) or 4 (20 ms).
///
/// Returns the classification plus the jointly chosen
/// (primary lag, contour) pair when voiced; for an unvoiced frame the
/// quantisation fields hold `lag_min` / index 0 placeholders and
/// should not be coded.
pub fn pitch_analysis(
    bandwidth: Bandwidth,
    x: &[f64],
    frame_start: usize,
    num_subframes: usize,
) -> Result<PitchAnalysis, Error> {
    if num_subframes != 2 && num_subframes != 4 {
        return Err(Error::MalformedPacket);
    }
    let (lag_min, lag_max, _) = lag_range(bandwidth)?;
    let n = subframe_samples(bandwidth)?;
    let frame_len = n * num_subframes;
    if frame_start < lag_max as usize || x.len() != frame_start + frame_len {
        return Err(Error::MalformedPacket);
    }
    let unvoiced = PitchAnalysis {
        voiced: false,
        correlation: 0.0,
        primary_lag: lag_min,
        contour_index: 0,
        subframe_lags: [lag_min; 4],
    };
    let xx_total = energy_of(&x[frame_start..]);
    if xx_total <= 0.0 {
        return Ok(unvoiced);
    }
    let span = (f64::from(lag_max) / f64::from(lag_min)).log2();
    let bias = |lag: f64| 1.0 - SHORT_LAG_BIAS * (lag / f64::from(lag_min)).log2() / span;

    // ---- Stage 1: 4 kHz search. ----
    // Decimation factor 2 / 3 / 4 at NB / MB / WB (a 5 ms subframe is
    // 20 samples at 4 kHz).
    let d = (n / 20).max(1);
    let cands = coarse_candidates(
        x,
        frame_start,
        num_subframes,
        n,
        d,
        (lag_min, lag_max),
        &bias,
    );
    if cands.is_empty() {
        return Ok(unvoiced);
    }

    // ---- Stage 2: full-rate (primary, contour) search. ----
    let lag_count = (lag_max - lag_min + 1) as usize;
    // Per-subframe cross terms and delayed-window energies, filled on
    // demand.
    let mut memo = vec![vec![None::<(f64, f64)>; lag_count]; num_subframes];
    let mut corr_at = |s: usize, lag: i32| -> (f64, f64) {
        let k = (lag - lag_min) as usize;
        *memo[s][k].get_or_insert_with(|| {
            let a0 = frame_start + s * n;
            let b0 = a0 - lag as usize;
            let (mut c, mut e) = (0.0, 0.0);
            for j in 0..n {
                c += x[a0 + j] * x[b0 + j];
                e += x[b0 + j] * x[b0 + j];
            }
            (c, e)
        })
    };
    let cb_len = contour_codebook_len(bandwidth, num_subframes)?;
    let mut contours = Vec::with_capacity(cb_len);
    for idx in 0..cb_len as u8 {
        contours.push(contour_offsets(bandwidth, num_subframes, idx)?);
    }
    // Best (biased score, unbiased score, primary, contour).
    let mut best: Option<(f64, f64, i32, u8)> = None;
    let half = d as i32 + 2;
    for &centre in &cands {
        for primary in (centre - half).max(lag_min)..=(centre + half).min(lag_max) {
            let primary_bias = bias(f64::from(primary));
            for (idx, offs) in contours.iter().enumerate() {
                let (mut num, mut den) = (0.0, 0.0);
                for (s, &o) in offs.iter().enumerate().take(num_subframes) {
                    let lag = (primary + i32::from(o)).clamp(lag_min, lag_max);
                    let (cxy, cyy) = corr_at(s, lag);
                    num += cxy;
                    den += cyy;
                }
                if den <= 0.0 {
                    continue;
                }
                let score = num / (xx_total * den).sqrt();
                let biased = score * primary_bias;
                if best.is_none_or(|b| biased > b.0) {
                    best = Some((biased, score, primary, idx as u8));
                }
            }
        }
    }
    let Some((_, score, primary, contour_index)) = best else {
        return Ok(unvoiced);
    };

    // ---- Stage 3: voicing decision. ----
    if score <= PITCH_CORR_THRESHOLD {
        return Ok(PitchAnalysis {
            correlation: score.max(0.0),
            ..unvoiced
        });
    }
    let offs = contour_offsets(bandwidth, num_subframes, contour_index)?;
    let mut subframe_lags = [lag_min; 4];
    for (s, slot) in subframe_lags.iter_mut().enumerate().take(num_subframes) {
        *slot = (primary + i32::from(offs[s])).clamp(lag_min, lag_max);
    }
    Ok(PitchAnalysis {
        voiced: true,
        correlation: score,
        primary_lag: primary,
        contour_index,
        subframe_lags,
    })
}

/// Stage 1 of [`pitch_analysis`]: the best [`STAGE1_CANDIDATES`]
/// local maxima (as internal-rate lags) of the biased 4 kHz frame
/// correlation, where each subframe takes its best cross term within
/// one decimated sample of the frame lag.
fn coarse_candidates(
    x: &[f64],
    frame_start: usize,
    num_subframes: usize,
    n: usize,
    d: usize,
    (lag_min, lag_max): (i32, i32),
    bias: &dyn Fn(f64) -> f64,
) -> Vec<i32> {
    // Triangular low-pass ahead of the decimation, on a grid aligned
    // to the frame start.
    let off = frame_start % d;
    let y_len = (x.len() - off) / d;
    let half = d as isize - 1;
    let y: Vec<f64> = (0..y_len)
        .map(|j| {
            let c = (off + j * d) as isize;
            let mut acc = 0.0;
            for t in -half..=half {
                let p = c + t;
                if p >= 0 && (p as usize) < x.len() {
                    acc += (d as isize - t.abs()) as f64 * x[p as usize];
                }
            }
            acc
        })
        .collect();
    let jf = (frame_start - off) / d;
    let n1 = n / d;
    let l_min = (lag_min as usize / d).max(2);
    let l_max = (lag_max as usize).div_ceil(d).min(jf.saturating_sub(1));
    if l_max < l_min + 3 {
        return Vec::new();
    }
    // Lags l_min - 1 ..= l_max + 1 (the drift neighbours of the ends).
    let lags = l_max + 3 - l_min;
    let lag_of = |k: usize| l_min - 1 + k;
    let xx = energy_of(&y[jf..jf + num_subframes * n1]);
    let mut xy = vec![vec![0.0f64; lags]; num_subframes];
    for (s, row) in xy.iter_mut().enumerate() {
        let a0 = jf + s * n1;
        for (k, slot) in row.iter_mut().enumerate() {
            let lag = lag_of(k);
            if a0 >= lag {
                *slot = (0..n1).map(|j| y[a0 + j] * y[a0 + j - lag]).sum();
            }
        }
    }
    let mut score = vec![f64::MIN; lags];
    for k in 1..lags - 1 {
        let lag = lag_of(k);
        if lag > jf {
            continue;
        }
        let yy = energy_of(&y[jf - lag..jf - lag + num_subframes * n1]);
        if xx <= 0.0 || yy <= 0.0 {
            continue;
        }
        let num: f64 = xy
            .iter()
            .map(|row| row[k - 1].max(row[k]).max(row[k + 1]))
            .sum();
        score[k] = num / (xx * yy).sqrt() * bias((lag * d) as f64);
    }
    let mut maxima: Vec<(f64, i32)> = (1..lags - 1)
        .filter(|&k| score[k] > f64::MIN && score[k] >= score[k - 1] && score[k] >= score[k + 1])
        .map(|k| (score[k], (lag_of(k) * d) as i32))
        .collect();
    maxima.sort_by(|a, b| b.0.total_cmp(&a.0));
    maxima.truncate(STAGE1_CANDIDATES);
    maxima.into_iter().map(|(_, lag)| lag).collect()
}

/// Sum of squares of a window, accumulated in sample order.
fn energy_of(window: &[f64]) -> f64 {
    let mut acc = 0.0f64;
    for &v in window {
        acc += v * v;
    }
    acc
}

/// Quantize a primary pitch lag to the §4.2.7.6.1 [`LagSymbols`],
/// matching the frame's lag-coding context.
///
/// * `previous_lag == None` → absolute coding (Table 29 high part +
///   Table 30 low part). The requested lag is clamped to
///   `[lag_min, lag_max]` and reproduces exactly.
/// * `previous_lag == Some(prev)` → relative coding when the delta
///   fits the non-zero Table 31 support (`delta_index = delta + 9 ∈
///   1..=20`, i.e. `delta ∈ -8..=11`); otherwise the zero-delta
///   fallback carrying the absolute pair.
///
/// Returns the symbols and the lag the decoder will reconstruct.
pub fn quantize_lag(
    bandwidth: Bandwidth,
    lag: i32,
    previous_lag: Option<i32>,
) -> Result<(LagSymbols, i32), Error> {
    let (lag_min, lag_max, scale) = lag_range(bandwidth)?;
    let clamped = lag.clamp(lag_min, lag_max);
    // The absolute pair spans lag_high ∈ 0..=31, lag_low ∈ 0..scale,
    // i.e. lag_min ..= lag_min + 32*scale - 1 = lag_max - 1: the top
    // lag itself is only reachable through relative coding (whose
    // §4.2.7.6.1 reconstruction is unclamped).
    let abs_parts = |lag: i32| {
        let capped = lag.min(lag_max - 1);
        let rel = capped - lag_min;
        ((rel / scale) as u8, (rel % scale) as u8, capped)
    };
    match previous_lag {
        None => {
            let (lag_high, lag_low, decoded) = abs_parts(clamped);
            Ok((LagSymbols::Absolute { lag_high, lag_low }, decoded))
        }
        Some(prev) => {
            // §4.2.7.6.1: decoded = prev + (delta_index - 9), unclamped.
            let delta = clamped - prev;
            let idx = delta + 9;
            if (1..=20).contains(&idx) {
                Ok((
                    LagSymbols::RelativeDelta {
                        delta_index: idx as u8,
                    },
                    clamped,
                ))
            } else {
                let (lag_high, lag_low, decoded) = abs_parts(clamped);
                Ok((LagSymbols::RelativeFallback { lag_high, lag_low }, decoded))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::range_decoder::RangeDecoder;
    use crate::range_encoder::RangeEncoder;
    use crate::silk_frame::SignalType;
    use crate::silk_ltp::{LagCoding, LtpConfig, LtpParameters, LtpSymbols};

    /// Deterministic noise for the unvoiced test.
    fn noise(len: usize, mut seed: u32) -> Vec<f64> {
        (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(196_314_165).wrapping_add(907_633_515);
                (seed >> 8) as f64 / (1u32 << 24) as f64 - 0.5
            })
            .collect()
    }

    /// A decaying pulse train with period 80 at WB must classify
    /// voiced with lags ~80 on every subframe.
    #[test]
    fn pulse_train_recovers_lag() {
        let bw = Bandwidth::Wb;
        let (_, lag_max, _) = lag_range(bw).unwrap();
        let n = subframe_samples(bw).unwrap();
        let frame_len = 4 * n;
        let total = lag_max as usize + frame_len;
        let mut x = vec![0.0f64; total];
        for (i, slot) in x.iter_mut().enumerate() {
            if i % 80 == 3 {
                *slot = 1.0;
            }
            if i % 80 == 4 {
                *slot = 0.5;
            }
        }
        let pa = pitch_analysis(bw, &x, lag_max as usize, 4).unwrap();
        assert!(pa.voiced, "corr = {}", pa.correlation);
        assert!(pa.correlation > 0.9);
        for (s, &lag) in pa.subframe_lags.iter().enumerate().take(4) {
            assert!((lag - 80).abs() <= 2, "subframe {s}: {lag}");
        }
    }

    /// White noise must classify unvoiced.
    #[test]
    fn noise_is_unvoiced() {
        let bw = Bandwidth::Nb;
        let (_, lag_max, _) = lag_range(bw).unwrap();
        let n = subframe_samples(bw).unwrap();
        let total = lag_max as usize + 4 * n;
        let x = noise(total, 0xBEEF);
        let pa = pitch_analysis(bw, &x, lag_max as usize, 4).unwrap();
        assert!(!pa.voiced, "corr = {}", pa.correlation);
    }

    /// Silence must classify unvoiced (no division blowups).
    #[test]
    fn silence_is_unvoiced() {
        let bw = Bandwidth::Mb;
        let (_, lag_max, _) = lag_range(bw).unwrap();
        let n = subframe_samples(bw).unwrap();
        let x = vec![0.0f64; lag_max as usize + 2 * n];
        let pa = pitch_analysis(bw, &x, lag_max as usize, 2).unwrap();
        assert!(!pa.voiced);
    }

    /// A sine's fundamental period wins over its multiples thanks to
    /// the short-lag bias.
    #[test]
    fn sine_prefers_fundamental() {
        let bw = Bandwidth::Nb;
        let (_, lag_max, _) = lag_range(bw).unwrap();
        let n = subframe_samples(bw).unwrap();
        let total = lag_max as usize + 4 * n;
        let period = 50.0f64;
        let x: Vec<f64> = (0..total)
            .map(|i| (i as f64 * std::f64::consts::TAU / period).sin())
            .collect();
        let pa = pitch_analysis(bw, &x, lag_max as usize, 4).unwrap();
        assert!(pa.voiced);
        assert!(
            (pa.primary_lag - 50).abs() <= 2,
            "primary = {}",
            pa.primary_lag
        );
    }

    /// quantize_lag absolute path reproduces every representable lag
    /// (`lag_min ..= lag_max - 1`) exactly across all three
    /// bandwidths; `lag_max` itself caps to `lag_max - 1` (it is only
    /// reachable through relative coding).
    #[test]
    fn absolute_lag_quantisation_is_exact() {
        for bw in [Bandwidth::Nb, Bandwidth::Mb, Bandwidth::Wb] {
            let (lag_min, lag_max, scale) = lag_range(bw).unwrap();
            for lag in lag_min..=lag_max {
                let (sym, decoded) = quantize_lag(bw, lag, None).unwrap();
                assert_eq!(decoded, lag.min(lag_max - 1));
                match sym {
                    LagSymbols::Absolute { lag_high, lag_low } => {
                        assert!(lag_high <= 31);
                        assert!((lag_low as i32) < scale);
                        assert_eq!(lag_high as i32 * scale + lag_low as i32 + lag_min, decoded);
                    }
                    _ => panic!("expected absolute"),
                }
            }
        }
    }

    /// Relative deltas in [-8, 11] use the delta path; larger jumps
    /// fall back — and both survive the real §4.2.7.6 wire encode.
    #[test]
    fn relative_lag_quantisation_roundtrips_wire() {
        let bw = Bandwidth::Wb;
        for (prev, lag) in [(100, 105), (100, 92), (100, 111), (100, 140), (100, 60)] {
            let (sym, decoded) = quantize_lag(bw, lag, Some(prev)).unwrap();
            assert_eq!(decoded, lag);
            match sym {
                LagSymbols::RelativeDelta { delta_index } => {
                    assert!((1..=20).contains(&delta_index));
                    assert_eq!(prev + delta_index as i32 - 9, lag);
                }
                LagSymbols::RelativeFallback { .. } => {
                    assert!(!(-8..=11).contains(&(lag - prev)));
                }
                LagSymbols::Absolute { .. } => panic!("expected relative"),
            }

            // Wire roundtrip through the real §4.2.7.6 coder.
            let cfg = LtpConfig {
                bandwidth: bw,
                signal_type: SignalType::Voiced,
                num_subframes: 4,
                lag_coding: LagCoding::Relative { previous_lag: prev },
                ltp_scaling_present: false,
            };
            let symbols = LtpSymbols {
                lag: sym,
                contour_index: 0,
                periodicity_index: 0,
                filter_indices: [0; 4],
                ltp_scaling_index: None,
            };
            let mut re = RangeEncoder::new();
            let enc = LtpParameters::encode(&mut re, cfg, Some(&symbols)).unwrap();
            assert_eq!(enc.primary_lag(), lag);
            let bytes = re.finish();
            let mut rd = RangeDecoder::new(&bytes);
            let dec = LtpParameters::decode(&mut rd, cfg).unwrap();
            assert_eq!(dec.primary_lag(), lag);
        }
    }

    /// The joint quantiser's decoded subframe lags match the
    /// §4.2.7.6.1 reconstruction for the chosen (primary, contour):
    /// verified through the real wire coder.
    #[test]
    fn contour_choice_matches_decoder_reconstruction() {
        let bw = Bandwidth::Wb;
        let (_, lag_max, _) = lag_range(bw).unwrap();
        let n = subframe_samples(bw).unwrap();
        let total = lag_max as usize + 4 * n;
        // Slightly drifting period so a non-flat contour can win.
        let mut x = vec![0.0f64; total];
        let mut next = 3usize;
        let mut period = 78usize;
        while next < total {
            x[next] = 1.0;
            next += period;
            if next.is_multiple_of(3) && period < 84 {
                period += 1;
            }
        }
        let pa = pitch_analysis(bw, &x, lag_max as usize, 4).unwrap();
        assert!(pa.voiced);

        let (sym, _) = quantize_lag(bw, pa.primary_lag, None).unwrap();
        let cfg = LtpConfig {
            bandwidth: bw,
            signal_type: SignalType::Voiced,
            num_subframes: 4,
            lag_coding: LagCoding::Absolute,
            ltp_scaling_present: false,
        };
        let symbols = LtpSymbols {
            lag: sym,
            contour_index: pa.contour_index,
            periodicity_index: 0,
            filter_indices: [0; 4],
            ltp_scaling_index: None,
        };
        let mut re = RangeEncoder::new();
        let enc = LtpParameters::encode(&mut re, cfg, Some(&symbols)).unwrap();
        assert_eq!(enc.pitch_lags(), &pa.subframe_lags[..4]);
    }

    #[test]
    fn rejects_bad_geometry() {
        let bw = Bandwidth::Nb;
        let (_, lag_max, _) = lag_range(bw).unwrap();
        let n = subframe_samples(bw).unwrap();
        // Too little history.
        let x = vec![0.0f64; 10 + 4 * n];
        assert!(pitch_analysis(bw, &x, 10, 4).is_err());
        // Wrong frame length.
        let x = vec![0.0f64; lag_max as usize + 4 * n - 1];
        assert!(pitch_analysis(bw, &x, lag_max as usize, 4).is_err());
        // Bad subframe count.
        let x = vec![0.0f64; lag_max as usize + 3 * n];
        assert!(pitch_analysis(bw, &x, lag_max as usize, 3).is_err());
    }
}
