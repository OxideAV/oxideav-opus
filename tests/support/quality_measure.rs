//! The decoder quality comparison of RFC 6716 §6.1 (the measure the
//! RFC's Appendix A.4 comparison tool computes), shared by the
//! conformance tests and the `oggopus_tool` example: a pseudo
//! noise-to-mask ratio between a 48 kHz reference decode and a test
//! decode at 8 / 12 / 16 / 24 / 48 kHz, reported as a quality figure
//! in percent where 100 is identical and anything below 0 fails.
#![allow(dead_code)]

// ---------------------------------------------------------------------
// §6.1 / Appendix A.4 quality measure.
// ---------------------------------------------------------------------

pub const NBANDS: usize = 21;
pub const NFREQS: usize = 240;
/// Band edges (in 100 Hz bins) the pseudo noise-to-mask ratio is
/// evaluated on.
pub const BANDS: [usize; NBANDS + 1] = [
    0, 2, 4, 6, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 68, 80, 96, 120, 156, 200,
];
pub const TEST_WIN_SIZE: usize = 480;
pub const TEST_WIN_STEP: usize = 120;

/// Power spectrum of one Hann-windowed block: the first bins of the
/// DFT of `window[j] * x[j]`, scaled by `scale`² and floored by the
/// measure's fixed 100000 bias.
pub struct Spectrum {
    window: Vec<f32>,
    cos: Vec<f32>,
    sin: Vec<f32>,
}

impl Spectrum {
    fn new(size: usize) -> Self {
        let pi = std::f32::consts::PI;
        Self {
            window: (0..size)
                .map(|j| 0.5 - 0.5 * ((2.0 * pi / (size as f32 - 1.0)) * j as f32).cos())
                .collect(),
            cos: (0..size)
                .map(|j| ((2.0 * pi / size as f32) * j as f32).cos())
                .collect(),
            sin: (0..size)
                .map(|j| ((2.0 * pi / size as f32) * j as f32).sin())
                .collect(),
        }
    }

    /// Bins `0..nbins` of the windowed block `samples` (one channel,
    /// `window.len()` samples).
    fn power(&self, samples: &[f32], nbins: usize, scale: f32, out: &mut [f32]) {
        let size = self.window.len();
        let block: Vec<f32> = self
            .window
            .iter()
            .zip(samples)
            .map(|(w, v)| w * v)
            .collect();
        for (bin, slot) in out.iter_mut().enumerate().take(nbins) {
            let (mut re, mut im) = (0.0f32, 0.0f32);
            let mut ti = 0usize;
            for &v in &block {
                re += self.cos[ti] * v;
                im -= self.sin[ti] * v;
                ti += bin;
                if ti >= size {
                    ti -= size;
                }
            }
            re *= scale;
            im *= scale;
            *slot = re * re + im * im + 100_000.0;
        }
    }
}

/// One channel of `size` frames of an interleaved signal from `start`.
pub fn channel_block(signal: &[f32], nch: usize, ch: usize, start: usize, size: usize) -> Vec<f32> {
    (0..size).map(|k| signal[(start + k) * nch + ch]).collect()
}

/// The reference side of the measure: per-frame bin powers and
/// per-frame band energies with the masking spread applied, for a
/// 48 kHz reference signal of `nch` channels.
pub struct ReferenceAnalysis {
    pub nch: usize,
    pub nframes: usize,
    /// `[frame][bin][ch]` bin powers (NFREQS bins).
    bins: Vec<f32>,
    /// `[frame][band][ch]` masked band energies.
    masks: Vec<f32>,
}

pub fn analyse_reference(reference_stereo: &[i16], nch: usize) -> ReferenceAnalysis {
    // The reference is always 48 kHz stereo; the mono comparison
    // averages the pair.
    let frames = reference_stereo.len() / 2;
    let x: Vec<f32> = if nch == 1 {
        reference_stereo
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| 0.5 * (f32::from(p[0]) + f32::from(p[1])))
            .collect()
    } else {
        reference_stereo.iter().map(|&s| f32::from(s)).collect()
    };
    assert!(frames >= TEST_WIN_SIZE, "reference too short");
    let nframes = (frames - TEST_WIN_SIZE + TEST_WIN_STEP) / TEST_WIN_STEP;
    let spec = Spectrum::new(TEST_WIN_SIZE);
    let mut bins = vec![0.0f32; nframes * NFREQS * nch];
    let mut masks = vec![0.0f32; nframes * NBANDS * nch];
    let mut row = vec![0.0f32; NFREQS];
    for f in 0..nframes {
        for c in 0..nch {
            let block = channel_block(&x, nch, c, f * TEST_WIN_STEP, TEST_WIN_SIZE);
            spec.power(&block, BANDS[NBANDS], 1.0, &mut row);
            for (k, &p) in row.iter().enumerate().take(BANDS[NBANDS]) {
                bins[(f * NFREQS + k) * nch + c] = p;
            }
            for b in 0..NBANDS {
                let sum: f32 = row[BANDS[b]..BANDS[b + 1]].iter().sum();
                masks[(f * NBANDS + b) * nch + c] = sum / (BANDS[b + 1] - BANDS[b]) as f32;
            }
        }
    }
    for f in 0..nframes {
        // Frequency masking, low to high: 10 dB/Bark slope.
        for b in 1..NBANDS {
            for c in 0..nch {
                masks[(f * NBANDS + b) * nch + c] += 0.1 * masks[(f * NBANDS + b - 1) * nch + c];
            }
        }
        // Frequency masking, high to low: 15 dB/Bark slope.
        for b in (0..NBANDS - 1).rev() {
            for c in 0..nch {
                masks[(f * NBANDS + b) * nch + c] += 0.03 * masks[(f * NBANDS + b + 1) * nch + c];
            }
        }
        // Temporal masking: -3 dB per 2.5 ms.
        if f > 0 {
            for b in 0..NBANDS {
                for c in 0..nch {
                    masks[(f * NBANDS + b) * nch + c] +=
                        0.5 * masks[((f - 1) * NBANDS + b) * nch + c];
                }
            }
        }
        // Some cross-talk between the channels is allowed.
        if nch == 2 {
            for b in 0..NBANDS {
                let l = masks[(f * NBANDS + b) * 2];
                let r = masks[(f * NBANDS + b) * 2 + 1];
                masks[(f * NBANDS + b) * 2] += 0.01 * r;
                masks[(f * NBANDS + b) * 2 + 1] += 0.01 * l;
            }
        }
    }
    ReferenceAnalysis {
        nch,
        nframes,
        bins,
        masks,
    }
}

/// The quality figure of the §6.1 comparison for a decode at `rate`
/// with the analysis' channel count: `Err` when the sample counts do
/// not line up, otherwise `Q` in percent (negative = fails).
pub fn quality(reference: &ReferenceAnalysis, decoded: &[i16], rate: u32) -> Result<f64, String> {
    let nch = reference.nch;
    let nframes = reference.nframes;
    let downsample = (48_000 / rate) as usize;
    let ybands = match rate {
        8_000 => 13,
        12_000 => 15,
        16_000 => 17,
        24_000 => 19,
        _ => NBANDS,
    };
    let ylen = decoded.len() / nch;
    let xlen = (nframes - 1) * TEST_WIN_STEP + TEST_WIN_SIZE;
    if ylen * downsample < xlen {
        return Err(format!(
            "decode too short: {} samples at 48 kHz, reference analysis needs {xlen}",
            ylen * downsample
        ));
    }
    let y: Vec<f32> = decoded.iter().map(|&s| f32::from(s)).collect();
    let spec = Spectrum::new(TEST_WIN_SIZE / downsample);
    let step = TEST_WIN_STEP / downsample;
    let top = BANDS[ybands];

    // Masked bin powers of both sides, `[frame][bin][ch]` over `top` bins.
    let mut xs = vec![0.0f32; nframes * top * nch];
    let mut ys = vec![0.0f32; nframes * top * nch];
    let mut row = vec![0.0f32; top];
    for f in 0..nframes {
        for c in 0..nch {
            let block = channel_block(&y, nch, c, f * step, TEST_WIN_SIZE / downsample);
            spec.power(&block, top, downsample as f32, &mut row);
            for b in 0..ybands {
                let mask = 0.1 * reference.masks[(f * NBANDS + b) * nch + c];
                for k in BANDS[b]..BANDS[b + 1] {
                    xs[(f * top + k) * nch + c] = reference.bins[(f * NFREQS + k) * nch + c] + mask;
                    ys[(f * top + k) * nch + c] = row[k] + mask;
                }
            }
        }
    }
    // Average consecutive frames so the comparison is a little less
    // sensitive to the analysis phase.
    for k in 0..top {
        for c in 0..nch {
            let mut xprev = xs[k * nch + c];
            let mut yprev = ys[k * nch + c];
            for f in 1..nframes {
                let xi = (f * top + k) * nch + c;
                let (xcur, ycur) = (xs[xi], ys[xi]);
                xs[xi] += xprev;
                ys[xi] += yprev;
                xprev = xcur;
                yprev = ycur;
            }
        }
    }
    // At a reduced rate the last 300 Hz are left out (transition-band
    // freedom); at 12 kHz the last band already stops 400 Hz short.
    let max_compare = match rate {
        48_000 => BANDS[NBANDS],
        12_000 => top,
        _ => top - 3,
    };
    let mut err = 0.0f64;
    for f in 0..nframes {
        let mut ef = 0.0f64;
        for b in 0..ybands {
            let mut eb = 0.0f64;
            for k in BANDS[b]..BANDS[b + 1].min(max_compare) {
                for c in 0..nch {
                    let i = (f * top + k) * nch + c;
                    let ratio = ys[i] / xs[i];
                    let mut d = ratio - (f64::from(ratio).ln() as f32) - 1.0;
                    // Less weight around the 8 kHz layer cross-over.
                    if (79..=81).contains(&k) {
                        d *= 0.1;
                    }
                    if k == 80 {
                        d *= 0.1;
                    }
                    eb += f64::from(d);
                }
            }
            eb /= ((BANDS[b + 1] - BANDS[b]) * nch) as f64;
            ef += eb * eb;
        }
        ef /= NBANDS as f64;
        ef *= ef;
        err += ef * ef;
    }
    let err = (err / nframes as f64).powf(1.0 / 16.0);
    Ok(100.0 * (1.0 - 0.5 * (1.0 + err).ln() / 1.13f64.ln()))
}
