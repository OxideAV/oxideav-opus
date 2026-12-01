//! Objective encoder-quality measures of a decode against its SOURCE,
//! used by the `oggopus_tool measure` command (the README's
//! quality-versus-a-black-box-encoder table) and by the tool-free
//! regression tests.
//!
//! All figures are computed at 48 kHz on signals aligned by a
//! cross-correlation search. What each one can and cannot say:
//!
//! * **Segmental SNR** (dB, higher is better): mean over active 20 ms
//!   segments of the per-segment waveform SNR, each clamped to
//!   −10…+60 dB. Meaningful only where the coder matches the waveform;
//!   a parametric layer (noise-filled or folded bands, a noise-excited
//!   predictor) scores near 0 dB however it sounds.
//! * **Log-spectral distortion** (dB, lower is better): RMS difference
//!   of the two signals' log energies in 24 critical-band-spaced bands
//!   over 20 ms Hann frames. Blind to phase and to noise that keeps
//!   the band energy (so it rewards energy preservation, and a coder
//!   that replaces a tone by noise of equal power is not penalised).
//! * **Noise-to-mask ratio** (dB, lower is better): the waveform error
//!   spectrum per band against a crude masking threshold derived from
//!   the source spectrum (band energy spread ±1 band at −10 dB, minus
//!   a 14 dB offset). A proxy of *audible* error for waveform-matching
//!   coders; it over-penalises parametric bands exactly like the
//!   segmental SNR does, and the threshold has no tonality model.
//! * **Pre-echo** (dB, lower is better): at each source onset (a 5 ms
//!   block at least 15 dB above the 20 ms before it), the error energy
//!   in the 8 ms before the onset relative to the source energy in the
//!   8 ms after it. Only defined on signals with onsets.
//! * **Stereo image error**: mean absolute difference between source
//!   and decode of the inter-channel level difference (dB) and of the
//!   inter-channel correlation coefficient, over active 20 ms frames.
//!   Broadband — it does not see a band-wise image collapse that
//!   leaves the totals intact.
#![allow(dead_code)]

const FS: usize = 48_000;
const FRAME: usize = 960;
const FFT: usize = 1024;

/// Upper edges (Hz) of the analysis bands: critical-band-like spacing.
const BAND_EDGES_HZ: [f64; 25] = [
    0.0, 100.0, 200.0, 300.0, 400.0, 510.0, 630.0, 770.0, 920.0, 1080.0, 1270.0, 1480.0, 1720.0,
    2000.0, 2320.0, 2700.0, 3150.0, 3700.0, 4400.0, 5300.0, 6400.0, 7700.0, 9500.0, 12000.0,
    20000.0,
];
const NBANDS: usize = 24;

/// The figures of one decode against its source.
#[derive(Debug, Clone, Copy, Default)]
pub struct Metrics {
    /// Delay of the decode behind the source, in samples.
    pub delay: isize,
    /// Decode level relative to the source, dB.
    pub level_db: f64,
    pub seg_snr_db: f64,
    pub lsd_db: f64,
    pub nmr_db: f64,
    /// `NaN` when the source has no onsets.
    pub pre_echo_db: f64,
    /// `NaN` for mono.
    pub ild_err_db: f64,
    /// `NaN` for mono.
    pub icc_err: f64,
}

fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -std::f64::consts::TAU / len as f64;
        let (wr, wi) = (ang.cos(), ang.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let tr = re[b] * cr - im[b] * ci;
                let ti = re[b] * ci + im[b] * cr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                let ncr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = ncr;
            }
        }
        len <<= 1;
    }
}

/// Band energies of one Hann-windowed 20 ms frame.
fn band_energies(frame: &[f64]) -> [f64; NBANDS] {
    let mut re = vec![0.0f64; FFT];
    let mut im = vec![0.0f64; FFT];
    for (i, &v) in frame.iter().enumerate().take(FRAME) {
        let w = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / FRAME as f64).cos();
        re[i] = v * w;
    }
    fft(&mut re, &mut im);
    let mut out = [0.0f64; NBANDS];
    for (b, slot) in out.iter_mut().enumerate() {
        let lo = (BAND_EDGES_HZ[b] * FFT as f64 / FS as f64).ceil() as usize;
        let hi = (BAND_EDGES_HZ[b + 1] * FFT as f64 / FS as f64).ceil() as usize;
        for k in lo..hi.min(FFT / 2) {
            *slot += re[k] * re[k] + im[k] * im[k];
        }
    }
    out
}

fn energy(x: &[f64]) -> f64 {
    x.iter().map(|v| v * v).sum()
}

/// Delay (in samples, −`max`..=`max`) of `dec` behind `src` that
/// maximises their cross-correlation over the middle of the clip.
fn find_delay(src: &[f64], dec: &[f64], max: isize) -> isize {
    let n = src.len().min(dec.len());
    if n < 4 * max as usize + 4800 {
        return 0;
    }
    let a = max as usize;
    let len = (n - 2 * a).min(48_000);
    let start = a + (n - 2 * a - len) / 2;
    let step = 3; // decimated correlation is enough to find the peak
    let mut best = (0isize, f64::MIN);
    let corr = |d: isize, stride: usize| -> f64 {
        let mut c = 0.0;
        let mut i = start;
        while i < start + len {
            c += src[i] * dec[(i as isize + d) as usize];
            i += stride;
        }
        c
    };
    let mut d = -max;
    while d <= max {
        let c = corr(d, step);
        if c > best.1 {
            best = (d, c);
        }
        d += 1;
    }
    best.0
}

/// Measure an interleaved decode against its interleaved source (both
/// 48 kHz, full scale ±1.0, `channels` 1 or 2).
pub fn measure(source: &[f64], decoded: &[f64], channels: usize) -> Metrics {
    let frames_src = source.len() / channels;
    let frames_dec = decoded.len() / channels;
    let chan = |x: &[f64], c: usize, n: usize| -> Vec<f64> {
        (0..n).map(|i| x[i * channels + c]).collect()
    };
    let src: Vec<Vec<f64>> = (0..channels).map(|c| chan(source, c, frames_src)).collect();
    let dec_raw: Vec<Vec<f64>> = (0..channels)
        .map(|c| chan(decoded, c, frames_dec))
        .collect();
    // One delay for all channels, found on the downmix.
    let mix = |x: &[Vec<f64>]| -> Vec<f64> {
        (0..x[0].len())
            .map(|i| x.iter().map(|c| c[i]).sum::<f64>() / channels as f64)
            .collect()
    };
    let delay = find_delay(&mix(&src), &mix(&dec_raw), 1200);
    let n = frames_src.min(frames_dec);
    let dec: Vec<Vec<f64>> = dec_raw
        .iter()
        .map(|c| {
            (0..n)
                .map(|i| {
                    let j = i as isize + delay;
                    if j >= 0 && (j as usize) < c.len() {
                        c[j as usize]
                    } else {
                        0.0
                    }
                })
                .collect()
        })
        .collect();

    let total_src: f64 = src.iter().map(|c| energy(&c[..n])).sum();
    let total_dec: f64 = dec.iter().map(|c| energy(c)).sum();
    let active_floor = (total_src / (n * channels) as f64) * 1e-4 + 1e-10;

    let (mut seg_sum, mut seg_n) = (0.0f64, 0usize);
    let (mut lsd_sum, mut lsd_n) = (0.0f64, 0usize);
    let (mut nmr_sum, mut nmr_n) = (0.0f64, 0usize);
    let (mut ild_sum, mut icc_sum, mut st_n) = (0.0f64, 0.0f64, 0usize);
    let mut at = 0usize;
    while at + FRAME <= n {
        let mut frame_src_e = 0.0;
        for channel in &src {
            frame_src_e += energy(&channel[at..at + FRAME]);
        }
        let active = frame_src_e / (FRAME * channels) as f64 > active_floor;
        if active {
            for c in 0..channels {
                let s = &src[c][at..at + FRAME];
                let d = &dec[c][at..at + FRAME];
                let err: Vec<f64> = s.iter().zip(d).map(|(a, b)| a - b).collect();
                let (es, ee) = (energy(s), energy(&err));
                let snr = 10.0 * ((es + 1e-12) / (ee + 1e-12)).log10();
                seg_sum += snr.clamp(-10.0, 60.0);
                seg_n += 1;
                let (bs, bd, be) = (band_energies(s), band_energies(d), band_energies(&err));
                // Bands that matter: within 60 dB of the frame's
                // loudest band.
                let peak = bs.iter().copied().fold(0.0f64, f64::max);
                let floor = peak * 1e-6 + 1e-12;
                let (mut l, mut ln) = (0.0f64, 0usize);
                let (mut noise_over_mask, mut mn) = (0.0f64, 0usize);
                for b in 0..NBANDS {
                    if bs[b] > floor {
                        let diff = 10.0 * ((bs[b] + floor) / (bd[b] + floor)).log10();
                        l += diff * diff;
                        ln += 1;
                    }
                    let lower = if b > 0 { bs[b - 1] } else { 0.0 };
                    let upper = if b + 1 < NBANDS { bs[b + 1] } else { 0.0 };
                    let mask = (bs[b] + 0.1 * (lower + upper)) * 0.04 + floor;
                    noise_over_mask += be[b] / mask;
                    mn += 1;
                }
                if ln > 0 {
                    lsd_sum += l / ln as f64;
                    lsd_n += 1;
                }
                nmr_sum += 10.0 * (noise_over_mask / mn as f64 + 1e-12).log10();
                nmr_n += 1;
            }
            if channels == 2 {
                let image = |x: &[Vec<f64>]| -> (f64, f64) {
                    let (l, r) = (&x[0][at..at + FRAME], &x[1][at..at + FRAME]);
                    let (el, er) = (energy(l) + 1e-12, energy(r) + 1e-12);
                    let cross: f64 = l.iter().zip(r).map(|(a, b)| a * b).sum();
                    (10.0 * (el / er).log10(), cross / (el * er).sqrt())
                };
                let (ild_s, icc_s) = image(&src);
                let (ild_d, icc_d) = image(&dec);
                ild_sum += (ild_s - ild_d).abs().min(40.0);
                icc_sum += (icc_s - icc_d).abs();
                st_n += 1;
            }
        }
        at += FRAME;
    }

    // Pre-echo at source onsets.
    let block = 240usize;
    let window = 384usize; // 8 ms
    let mono_src = mix(&src);
    let mono_dec = mix(&dec);
    let (mut pe_sum, mut pe_n) = (0.0f64, 0usize);
    let mut last_onset = 0usize;
    let mut b = 4usize;
    while (b + 1) * block + window <= n {
        let now = energy(&mono_src[b * block..(b + 1) * block]) / block as f64;
        let before = energy(&mono_src[(b - 4) * block..b * block]) / (4 * block) as f64;
        let onset = b * block;
        if now > active_floor * 100.0
            && now > 31.6 * (before + active_floor)
            && onset >= window
            && onset > last_onset + 2400
        {
            // Refine to the first sample above a tenth of the block
            // peak, so the "before" window really is before.
            let peak = mono_src[onset..onset + block]
                .iter()
                .fold(0.0f64, |m, v| m.max(v.abs()));
            let first = (onset..onset + block)
                .find(|&i| mono_src[i].abs() > 0.1 * peak)
                .unwrap_or(onset);
            if first >= window + 48 {
                let pre = first - 48 - window..first - 48;
                let err: f64 = pre
                    .clone()
                    .map(|i| (mono_src[i] - mono_dec[i]).powi(2))
                    .sum();
                let post = energy(&mono_src[first..first + window]);
                pe_sum += 10.0 * ((err + 1e-14) / (post + 1e-14)).log10();
                pe_n += 1;
                last_onset = onset;
            }
        }
        b += 1;
    }

    let mean = |sum: f64, count: usize| {
        if count > 0 {
            sum / count as f64
        } else {
            f64::NAN
        }
    };
    Metrics {
        delay,
        level_db: 10.0 * ((total_dec + 1e-12) / (total_src + 1e-12)).log10(),
        seg_snr_db: mean(seg_sum, seg_n),
        lsd_db: mean(lsd_sum, lsd_n).sqrt(),
        nmr_db: mean(nmr_sum, nmr_n),
        pre_echo_db: mean(pe_sum, pe_n),
        ild_err_db: mean(ild_sum, st_n),
        icc_err: mean(icc_sum, st_n),
    }
}
