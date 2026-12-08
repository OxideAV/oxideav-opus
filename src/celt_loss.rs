//! CELT packet-loss concealment (RFC 6716 §4.4), following the
//! decoder in the RFC 6716 Appendix A reference listing.
//!
//! §4.4 leaves concealment to the implementation, but describes the
//! reference one for CELT: it "finds a periodicity in the decoded
//! signal and repeats the windowed waveform using the pitch offset",
//! overlapped "to preserve the time-domain aliasing cancellation with
//! the previous frame and the next frame". The listing's CELT decoder
//! has two branches, and this module supplies the signal-processing
//! pieces of both:
//!
//! * **Pitch extension** — the first four concealed frames of a
//!   CELT-only stream. A pitch lag is found once per loss run on a
//!   2:1 decimated, whitened copy of the decoder's 2048-sample
//!   synthesis history ([`find_loss_pitch`]). A 24th-order LPC fit of
//!   the last 1024 samples ([`lpc_from_history`]) turns the history
//!   into a residual, the last pitch period of the residual repeats
//!   (shrinking by a factor measured from the last two periods, and
//!   squared again on every further period), and the LPC synthesis
//!   filter turns it back into signal ([`extend_channel`]). The
//!   extension runs one MDCT overlap past the frame plus one more, so
//!   the decoder can fold its tail into the next frame's overlap.
//! * **Shaped noise** — the Hybrid CELT layer, and a CELT-only stream
//!   from the fifth concealed frame on: unit-norm LCG noise per band,
//!   scaled to decaying (or, later, background) band energies and run
//!   through the inverse MDCT. That branch lives in the decoder;
//!   [`noise_band`] draws one band at unit norm.
//!
//! All arithmetic is on the decoder's signal scale (±32768 full
//! scale), as in the listing's floating-point build.

/// Depth of the per-channel synthesis history the pitch search reads
/// (the listing's decode buffer).
pub const DECODE_BUFFER: usize = 2048;
/// Span of history the extension works from (the listing's maximum
/// period).
pub const MAX_PERIOD: usize = 1024;
/// LPC order of the extension's short-term predictor.
pub const LPC_ORDER: usize = 24;

/// Lag offset of the pitch search (a minimum pitch of about 67 Hz).
const PITCH_OFFSET: usize = 720;
/// Shortest searched period: `PITCH_OFFSET - (PITCH_OFFSET - 100)`.
const PITCH_SPAN: usize = PITCH_OFFSET - 100;

/// Autocorrelation of `x` for lags `0..=lag`, with the first and last
/// `window.len()` samples tapered by `window`; lag 0 gets a +10 floor.
///
/// Computed in single precision with the listing's summation order:
/// the LPC fit below stops at a 30 dB prediction gain, and on the
/// strongly low-passed histories of a reduced bandwidth (or output
/// rate) that gain is reached on a slowly falling plateau, where the
/// rounding of a 1024-term float sum decides the predictor order.
/// Accumulating in double precision lands a few tenths of a percent
/// off the listing's error there and picks a different order.
fn autocorr(x: &[f64], window: &[f64], lag: usize) -> Vec<f64> {
    let n = x.len();
    let mut xx: Vec<f32> = x.iter().map(|&v| v as f32).collect();
    for (i, &w) in window.iter().enumerate() {
        xx[i] = x[i] as f32 * w as f32;
        xx[n - 1 - i] = x[n - 1 - i] as f32 * w as f32;
    }
    let mut ac = vec![0.0f64; lag + 1];
    for (k, slot) in ac.iter_mut().enumerate() {
        let mut d = 0.0f32;
        for i in k..n {
            d += xx[i] * xx[i - k];
        }
        *slot = f64::from(d);
    }
    ac[0] = f64::from(ac[0] as f32 + 10.0);
    ac
}

/// The -40 dB noise floor and the Gaussian lag window applied to an
/// autocorrelation before the LPC fit (single precision, as
/// [`autocorr`]).
fn condition(ac: &mut [f64]) {
    ac[0] = f64::from(ac[0] as f32 * 1.0001f32);
    for (i, a) in ac.iter_mut().enumerate().skip(1) {
        let t = 0.008f32 * i as f32;
        let v = *a as f32;
        *a = f64::from(v - v * t * t);
    }
}

/// Levinson-Durbin recursion: the `p` predictor coefficients `a` of
/// `A(z) = 1 + Σ a[j] z^-(j+1)` from `ac[0..=p]`, stopping early once
/// the prediction gain reaches 30 dB (single precision, as
/// [`autocorr`]: the stopping test is the order decision).
fn levinson(ac: &[f64], p: usize) -> Vec<f64> {
    let ac: Vec<f32> = ac.iter().map(|&v| v as f32).collect();
    let mut lpc = vec![0.0f32; p];
    let mut error = ac[0];
    if ac[0] != 0.0 {
        for i in 0..p {
            let mut rr = 0.0f32;
            for j in 0..i {
                rr += lpc[j] * ac[i - j];
            }
            rr += ac[i + 1];
            let r = -(rr / error);
            lpc[i] = r;
            for j in 0..i.div_ceil(2) {
                let t1 = lpc[j];
                let t2 = lpc[i - 1 - j];
                lpc[j] = t1 + r * t2;
                lpc[i - 1 - j] = t2 + r * t1;
            }
            error -= r * r * error;
            if error < 0.001f32 * ac[0] {
                break;
            }
        }
    }
    lpc.into_iter().map(f64::from).collect()
}

/// In-place analysis filter `y[i] = x[i] + Σ a[j] x[i-1-j]`, where the
/// samples before `x[0]` come from `mem` (most recent first).
fn fir_in_place(x: &mut [f64], a: &[f64], mem: &mut [f64]) {
    for v in x.iter_mut() {
        let xi = *v;
        let mut sum = xi;
        for (aj, mj) in a.iter().zip(mem.iter()) {
            sum += aj * mj;
        }
        mem.copy_within(..mem.len() - 1, 1);
        mem[0] = xi;
        *v = sum;
    }
}

/// 2:1 decimation of the summed channel histories (a [1 2 1]/4
/// smoother), whitened by a bandwidth-expanded 4th-order LPC and
/// tilted by `1 + 0.8 z^-1`.
fn pitch_downsample(hist: &[&[f64]]) -> Vec<f64> {
    let len = hist[0].len() / 2;
    let mut lp = vec![0.0f64; len];
    for x in hist {
        lp[0] += 0.5 * (0.5 * x[1] + x[0]);
        for i in 1..len {
            lp[i] += 0.5 * (0.5 * (x[2 * i - 1] + x[2 * i + 1]) + x[2 * i]);
        }
    }
    let mut ac = autocorr(&lp, &[], 4);
    condition(&mut ac);
    let mut a = levinson(&ac, 4);
    let mut tmp = 1.0f64;
    for v in a.iter_mut() {
        tmp *= 0.9;
        *v *= tmp;
    }
    fir_in_place(&mut lp, &a, &mut [0.0; 4]);
    fir_in_place(&mut lp, &[0.8], &mut [0.0]);
    lp
}

/// The two lags `0..max_pitch` whose normalized correlation
/// `xcorr² / energy(y[i..i+len])` is largest (best first).
fn best_two(xcorr: &[f64], y: &[f64], len: usize, max_pitch: usize) -> [usize; 2] {
    let mut best_num = [-1.0f64; 2];
    let mut best_den = [0.0f64; 2];
    let mut best = [0usize, 1];
    let mut syy = 1.0 + y[..len].iter().map(|v| v * v).sum::<f64>();
    for i in 0..max_pitch {
        if xcorr[i] > 0.0 {
            let num = xcorr[i] * xcorr[i];
            if num * best_den[1] > best_num[1] * syy {
                if num * best_den[0] > best_num[0] * syy {
                    best_num[1] = best_num[0];
                    best_den[1] = best_den[0];
                    best[1] = best[0];
                    best_num[0] = num;
                    best_den[0] = syy;
                    best[0] = i;
                } else {
                    best_num[1] = num;
                    best_den[1] = syy;
                    best[1] = i;
                }
            }
        }
        syy += y[i + len] * y[i + len] - y[i] * y[i];
        syy = syy.max(1.0);
    }
    best
}

/// Open-loop pitch search of `x` against the earlier signal `y`
/// (both at the 2:1 rate; `len` and `max_pitch` in full-rate
/// samples): a coarse pass at a further 2:1, a fine pass around the
/// two coarse winners, and a three-point refinement. Returns the lag
/// in full-rate samples.
fn pitch_search(x: &[f64], y: &[f64], len: usize, max_pitch: usize) -> i32 {
    let x4: Vec<f64> = x.iter().step_by(2).take(len >> 2).copied().collect();
    let y4: Vec<f64> = y
        .iter()
        .step_by(2)
        .take((len + max_pitch) >> 2)
        .copied()
        .collect();
    let mut xcorr = vec![0.0f64; max_pitch >> 1];
    for i in 0..max_pitch >> 2 {
        let sum: f64 = x4.iter().zip(&y4[i..]).map(|(a, b)| a * b).sum();
        xcorr[i] = sum.max(-1.0);
    }
    let coarse = best_two(&xcorr, &y4, len >> 2, max_pitch >> 2);
    let half = len >> 1;
    for i in 0..max_pitch >> 1 {
        xcorr[i] = 0.0;
        let near = |b: usize| (i as i64 - 2 * b as i64).abs() <= 2;
        if !near(coarse[0]) && !near(coarse[1]) {
            continue;
        }
        let sum: f64 = x[..half].iter().zip(&y[i..]).map(|(a, b)| a * b).sum();
        xcorr[i] = sum.max(-1.0);
    }
    let fine = best_two(&xcorr, y, half, max_pitch >> 1);
    let b = fine[0];
    let offset = if b > 0 && b < (max_pitch >> 1) - 1 {
        let (xa, xb, xc) = (xcorr[b - 1], xcorr[b], xcorr[b + 1]);
        if xc - xa > 0.7 * (xb - xa) {
            1
        } else if xa - xc > 0.7 * (xb - xc) {
            -1
        } else {
            0
        }
    } else {
        0
    };
    2 * b as i32 - offset
}

/// The pitch lag (full-rate samples, about 100..=720) a loss run
/// repeats, from the per-channel [`DECODE_BUFFER`]-sample histories.
pub fn find_loss_pitch(hist: &[&[f64]]) -> usize {
    let lp = pitch_downsample(hist);
    let lag = pitch_search(
        &lp[PITCH_OFFSET >> 1..],
        &lp,
        DECODE_BUFFER - PITCH_OFFSET,
        PITCH_SPAN,
    );
    (PITCH_OFFSET as i32 - lag) as usize
}

/// The 24th-order short-term predictor of the last [`MAX_PERIOD`]
/// samples of history (`recent`), tapered at both ends by the CELT
/// overlap `window`.
pub fn lpc_from_history(recent: &[f64], window: &[f64]) -> [f64; LPC_ORDER] {
    let mut ac = autocorr(recent, window, LPC_ORDER);
    condition(&mut ac);
    let a = levinson(&ac, LPC_ORDER);
    let mut out = [0.0f64; LPC_ORDER];
    out.copy_from_slice(&a);
    out
}

/// Extend one channel's history (`recent`, the last [`MAX_PERIOD`]
/// samples) by `total` samples: the LPC residual's last pitch period
/// repeated with a decay, scaled by `fade`, resynthesised through the
/// predictor, and kept no louder than the history it repeats
/// (silenced outright if it blows up).
///
/// Computed in single precision with the listing's operation order
/// (its floating-point build keeps the extension in `float`): the
/// explosion test compares two energies that can sit within rounding
/// of each other, and the high-order synthesis filter amplifies the
/// rounding of a near-unstable predictor.
pub fn extend_channel(
    recent: &[f64],
    lpc: &[f64; LPC_ORDER],
    pitch: usize,
    fade: f64,
    total: usize,
) -> Vec<f64> {
    debug_assert_eq!(recent.len(), MAX_PERIOD);
    let hist: Vec<f32> = recent.iter().map(|&v| v as f32).collect();
    let a: [f32; LPC_ORDER] = lpc.map(|v| v as f32);
    // The predictor state starts from the newest samples (most
    // recent first), for the analysis and the synthesis alike.
    let start_mem = || -> [f32; LPC_ORDER] {
        let mut mem = [0.0f32; LPC_ORDER];
        for (i, m) in mem.iter_mut().enumerate() {
            *m = hist[MAX_PERIOD - 1 - i];
        }
        mem
    };

    // Analysis: `exc[i] = x[i] + Σ a[j] x[i-1-j]`.
    let mut exc = hist.clone();
    let mut mem = start_mem();
    for v in exc.iter_mut() {
        let xi = *v;
        let mut sum = xi;
        for (aj, mj) in a.iter().zip(mem.iter()) {
            sum += aj * mj;
        }
        mem.copy_within(..LPC_ORDER - 1, 1);
        mem[0] = xi;
        *v = sum;
    }

    // How fast the residual is decaying, from its last two periods.
    let period = pitch.min(MAX_PERIOD / 2);
    let mut e1 = 1.0f32;
    let mut e2 = 1.0f32;
    for i in 0..period {
        let x1 = exc[MAX_PERIOD - period + i];
        let x2 = exc[MAX_PERIOD - 2 * period + i];
        e1 += x1 * x1;
        e2 += x2 * x2;
    }
    let mut decay = f64::from(e1.min(e2) / e2).sqrt() as f32;

    let mut e = vec![0.0f32; total];
    // The read position `start + i` stays inside the last period;
    // `start` itself goes negative once the extension is longer than
    // the history before that period.
    let mut start = (MAX_PERIOD - pitch) as isize;
    let mut s1 = 0.0f32;
    for (i, slot) in e.iter_mut().enumerate() {
        if start + i as isize >= MAX_PERIOD as isize {
            start -= pitch as isize;
            decay *= decay;
        }
        let at = (start + i as isize) as usize;
        *slot = decay * exc[at];
        let t = hist[at];
        s1 += t * t;
    }
    let fade = fade as f32;
    // Synthesis: `y[i] = x[i] - Σ a[j] y[i-1-j]`.
    let mut mem = start_mem();
    for v in e.iter_mut() {
        let mut sum = *v * fade;
        for (aj, mj) in a.iter().zip(mem.iter()) {
            sum -= aj * mj;
        }
        mem.copy_within(..LPC_ORDER - 1, 1);
        mem[0] = sum;
        *v = sum;
    }

    let mut s2 = 0.0f32;
    for v in &e {
        s2 += v * v;
    }
    // An extension five times louder than what it repeats (or a NaN)
    // is an explosion of the synthesis filter.
    let sane = s1.partial_cmp(&(0.2 * s2)) == Some(std::cmp::Ordering::Greater);
    if !sane {
        e.fill(0.0);
    } else if s1 < s2 {
        let ratio = f64::from((s1 + 1.0) / (s2 + 1.0)).sqrt() as f32;
        for v in e.iter_mut() {
            *v *= ratio;
        }
    }
    e.into_iter().map(f64::from).collect()
}

/// One band of the noise branch: `out.len()` LCG draws advancing
/// `seed` (the top 12 bits, signed), renormalised to unit L2 norm in
/// single precision the way the listing's float build does it (the
/// energy summed from a tiny floor, then one reciprocal square root).
/// Returns the energy of the raw draws.
pub fn noise_band(seed: &mut u32, out: &mut [f32]) -> f32 {
    let mut energy = 1e-15f32;
    for v in out.iter_mut() {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *v = ((*seed as i32) >> 20) as f32;
        energy += *v * *v;
    }
    let g = 1.0f32 / energy.sqrt();
    for v in out.iter_mut() {
        *v *= g;
    }
    energy
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(n: usize, period: f64, amp: f64) -> Vec<f64> {
        (0..n)
            .map(|i| amp * (2.0 * std::f64::consts::PI * i as f64 / period).sin())
            .collect()
    }

    #[test]
    fn pitch_search_finds_a_planted_period() {
        for period in [160.0f64, 240.0, 400.0] {
            let h = tone(DECODE_BUFFER, period, 8000.0);
            let p = find_loss_pitch(&[&h]);
            // The lag is the period or a multiple of it.
            let k = (p as f64 / period).round().max(1.0);
            assert!(
                (p as f64 - k * period).abs() <= 3.0,
                "period {period}: lag {p}"
            );
        }
    }

    #[test]
    fn extension_continues_a_periodic_signal() {
        let period = 200usize;
        let h = tone(MAX_PERIOD + 400, period as f64, 6000.0);
        let recent = &h[..MAX_PERIOD];
        let window = crate::celt_mdct_window::celt_overlap_window();
        let lpc = lpc_from_history(recent, &window);
        let e = extend_channel(recent, &lpc, period, 1.0, 400);
        let want = &h[MAX_PERIOD..];
        let err: f64 = e.iter().zip(want).map(|(a, b)| (a - b).powi(2)).sum();
        let sig: f64 = want.iter().map(|v| v * v).sum();
        assert!(10.0 * (sig / err).log10() > 20.0);
    }

    #[test]
    fn silent_history_extends_to_silence() {
        let recent = vec![0.0f64; MAX_PERIOD];
        let window = crate::celt_mdct_window::celt_overlap_window();
        let lpc = lpc_from_history(&recent, &window);
        let e = extend_channel(&recent, &lpc, 300, 1.0, 600);
        assert!(e.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn noise_band_reports_its_energy() {
        let mut seed = 12345u32;
        let mut band = [0.0f32; 16];
        let energy = noise_band(&mut seed, &mut band);
        assert!(energy > 1.0);
        let e: f32 = band.iter().map(|v| v * v).sum();
        assert!((e - 1.0).abs() < 1e-5, "unit norm, got {e}");
        assert_ne!(seed, 12345);
    }
}
