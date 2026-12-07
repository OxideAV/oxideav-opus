//! The decoded level tracks the input level, for every packet duration
//! × mode × bandwidth × channel count the encoder offers, on tones,
//! noise and a speech-like signal.
//!
//! A waveform comparison between two decoders cannot see an encoder
//! that writes a valid stream of the wrong loudness; this matrix
//! compares the decode with the SOURCE. Every test signal keeps its
//! energy below 3.2 kHz, so the narrowest coded bandwidth still
//! carries all of it and one tolerance serves every bandwidth.
//!
//! An optimised build runs the full matrix (704 cells: four signals,
//! two bitrates per bandwidth, 0.84 s clips). An unoptimised build —
//! where the predictive layers encode at about real time — drops the
//! sweep and shortens the clips to 0.48 s (528 cells).
//! `LEVEL_MATRIX_FULL=1` / `=0` overrides the choice;
//! `LEVEL_MATRIX_REPORT=1` prints one line per cell.

use oxideav_opus::decoder::OpusDecoder;
use oxideav_opus::opus_encoder::{Application, OpusEncoder};
use oxideav_opus::{Bandwidth, Mode};

const RATE: usize = 48_000;
/// Whether the full matrix runs (see the file header).
fn full_matrix() -> bool {
    match std::env::var("LEVEL_MATRIX_FULL").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => !cfg!(debug_assertions),
    }
}

/// Clip length in samples (0.84 s or 0.48 s — multiples of every
/// packet size).
fn clip_len() -> usize {
    if full_matrix() {
        RATE * 21 / 25
    } else {
        RATE * 12 / 25
    }
}

struct Lcg(u32);
impl Lcg {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(self.0 >> 8) / f64::from(1u32 << 24)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Signal {
    /// Steady 440 Hz sine, −22 dBFS.
    Tone,
    /// 250 Hz → 3 kHz exponential sweep.
    Sweep,
    /// Noise confined to 150 Hz – 3.1 kHz (a dense bank of sinusoids
    /// with random phases and a slow random drift).
    Noise,
    /// Harmonics of a gliding 120–160 Hz fundamental under a syllabic
    /// envelope, with noise bursts between the syllables.
    Speech,
}

fn signal(kind: Signal) -> Vec<f64> {
    let len = clip_len();
    let tau = std::f64::consts::TAU;
    let mut rng = Lcg(0x1234_5678);
    let t = |i: usize| i as f64 / RATE as f64;
    match kind {
        Signal::Tone => (0..len)
            .map(|i| 0.08 * (tau * 440.0 * t(i)).sin())
            .collect(),
        Signal::Sweep => {
            let dur = len as f64 / RATE as f64;
            (0..len)
                .map(|i| {
                    let ph = tau * 250.0 * dur / 12f64.ln() * (12f64.powf(t(i) / dur) - 1.0);
                    0.08 * ph.sin()
                })
                .collect()
        }
        Signal::Noise => {
            let partials: Vec<(f64, f64)> = (0..160)
                .map(|_| (150.0 + 2950.0 * rng.unit(), tau * rng.unit()))
                .collect();
            (0..len)
                .map(|i| {
                    let mut v = 0.0;
                    for &(f, p) in &partials {
                        v += (tau * f * t(i) + p).sin();
                    }
                    0.008 * v
                })
                .collect()
        }
        Signal::Speech => (0..len)
            .map(|i| {
                let ti = t(i);
                let syll = (tau * 3.0 * ti).sin();
                let env = syll.max(0.0).powi(2);
                // Phase of a fundamental gliding 140 ± 20 Hz.
                let ph = tau * (140.0 * ti - 20.0 / (tau * 0.7) * (tau * 0.7 * ti).cos());
                let mut voiced = 0.0;
                for h in 1..=18 {
                    let hf = f64::from(h);
                    // Two broad formant humps near 600 Hz and 1.8 kHz.
                    let f = hf * 140.0;
                    let w = 1.0 / (1.0 + ((f - 600.0) / 300.0).powi(2))
                        + 0.5 / (1.0 + ((f - 1800.0) / 400.0).powi(2));
                    voiced += w * (ph * hf).sin();
                }
                let burst = if syll < -0.6 { rng.unit() - 0.5 } else { 0.0 };
                0.05 * env * voiced + 0.03 * burst
            })
            .collect(),
    }
}

fn rms(x: &[f64]) -> f64 {
    (x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

struct Cell {
    level_db: f64,
    worst_block: f64,
    kbps: f64,
}

/// Encode `x` (duplicated to `channels`, the second channel 3 dB
/// down so the stereo path has a real side signal) and measure the
/// decode (its downmix, rescaled to channel 0, for stereo) against the
/// source.
fn run(
    x: &[f64],
    mode: Mode,
    bandwidth: Bandwidth,
    tenths: u16,
    channels: usize,
    bitrate: u32,
) -> Option<Cell> {
    let mut enc = OpusEncoder::new(channels, Application::Audio, bitrate).ok()?;
    enc.set_frame_tenths_ms(tenths).ok()?;
    enc.set_mode(Some(mode)).ok()?;
    enc.set_bandwidth(Some(bandwidth));
    let mut dec = OpusDecoder::new();
    let fl = enc.frame_samples();
    let pcm: Vec<i16> = x.iter().map(|&v| (v * 32_768.0).round() as i16).collect();
    let mut out: Vec<f64> = Vec::with_capacity(x.len());
    let mut bytes = 0usize;
    for f in pcm.chunks_exact(fl) {
        let inter: Vec<i16> = if channels == 1 {
            f.to_vec()
        } else {
            f.iter()
                .flat_map(|&v| [v, (f64::from(v) * 0.708) as i16])
                .collect()
        };
        let p = enc.encode_frame(&inter).unwrap();
        bytes += p.len();
        // Below 11 kb/s stereo input travels as mono packets (the
        // `(L+R)/2` downmix, RFC 6716 §2.1.2): measure the decode's
        // downmix against the source's, scaled back to channel 0.
        let d = dec.decode_packet(&p).unwrap().into_channels(channels as u8);
        assert_eq!(d.pcm.len(), fl * channels);
        out.extend(d.pcm.chunks_exact(channels).map(|c| {
            if channels == 1 {
                f64::from(c[0]) / 32_768.0
            } else {
                (f64::from(c[0]) + f64::from(c[1])) / 1.708 / 32_768.0
            }
        }));
    }
    let n = out.len().min(x.len());
    // Skip the first 120 ms (encoder start-up, codec delay).
    let skip = RATE * 12 / 100;
    let level_db = 20.0 * (rms(&out[skip..n]) / rms(&x[skip..n])).log10();
    // No 40 ms block far above the loudest source block around it.
    let blk = RATE / 25;
    let src: Vec<f64> = x[..n].chunks(blk).map(rms).collect();
    let floor = rms(&x[..n]) * 0.1;
    let mut worst = 0.0f64;
    for (i, b) in out[..n].chunks(blk).enumerate().skip(4) {
        let near = src[i.saturating_sub(2)..(i + 2).min(src.len())]
            .iter()
            .copied()
            .fold(0.0f64, f64::max);
        worst = worst.max(rms(b) / (near + floor));
    }
    Some(Cell {
        level_db,
        worst_block: worst,
        kbps: bytes as f64 * 8.0 / (n as f64 / RATE as f64) / 1000.0,
    })
}

/// Whole-stream level bounds in dB relative to the source, and the
/// largest admissible single-block ratio.
struct Tolerance {
    low_db: f64,
    high_db: f64,
    block: f64,
}

/// The stated tolerance: the whole-stream level is within −3 dB /
/// +2 dB of the source for tones, −4 dB / +2 dB for noise and the
/// speech-like signal, and no 40 ms block (past the first 160 ms) exceeds 1.6x / 1.8x the
/// loudest source block around it.
///
/// Two starved corners keep the upper bound but may fall further
/// below the source, because the packet has room for little more than
/// its side information: 10 ms SILK / Hybrid packets below 17 kb/s
/// and SILK below 4.5 kb/s per channel (down to −4.5 dB), and 2.5 ms
/// MDCT packets under 12 bytes per
/// channel on the speech-like signal (down to −8 dB; its syllable
/// onsets outrun what the coarse energy budget can follow).
fn tolerance(kind: Signal, mode: Mode, tenths: u16, channels: usize, bitrate: u32) -> Tolerance {
    let mut tol = match kind {
        Signal::Tone | Signal::Sweep => Tolerance {
            low_db: -3.0,
            high_db: 2.0,
            block: 1.6,
        },
        Signal::Noise | Signal::Speech => Tolerance {
            low_db: -4.0,
            high_db: 2.0,
            block: 1.8,
        },
    };
    let bytes_per_channel = f64::from(bitrate) * f64::from(tenths) / 80_000.0 / channels as f64;
    if mode != Mode::CeltOnly
        && ((tenths == 100 && bitrate < 17_000) || bitrate / (channels as u32) < 4_500)
    {
        tol.low_db = -4.5;
    }
    if mode == Mode::CeltOnly && tenths == 25 && bytes_per_channel < 12.0 && kind == Signal::Speech
    {
        tol.low_db = -8.0;
    }
    tol
}

fn sweep_mode(mode: Mode, cells: &[(Bandwidth, &[u16], &[u32])]) {
    let report = std::env::var_os("LEVEL_MATRIX_REPORT").is_some();
    let mut failures = Vec::new();
    let mut count = 0usize;
    let full = full_matrix();
    let kinds: &[Signal] = if full {
        &[Signal::Tone, Signal::Sweep, Signal::Noise, Signal::Speech]
    } else {
        &[Signal::Tone, Signal::Noise, Signal::Speech]
    };
    for &kind in kinds {
        let x = signal(kind);
        for &(bandwidth, durations, rates) in cells {
            for &tenths in durations {
                for channels in [1usize, 2] {
                    for &bitrate in rates {
                        let Some(cell) = run(&x, mode, bandwidth, tenths, channels, bitrate) else {
                            panic!("{mode:?} {bandwidth:?} {tenths} not offered");
                        };
                        count += 1;
                        let tol = tolerance(kind, mode, tenths, channels, bitrate);
                        let label = format!(
                            "{kind:?} {mode:?} {bandwidth:?} {:.1} ms ch{channels} {bitrate} b/s: level {:+.1} dB, worst block x{:.2}, {:.1} kb/s",
                            f64::from(tenths) / 10.0,
                            cell.level_db,
                            cell.worst_block,
                            cell.kbps
                        );
                        let ok = cell.level_db >= tol.low_db
                            && cell.level_db <= tol.high_db
                            && cell.worst_block <= tol.block;
                        if report {
                            println!("{}{label}", if ok { "" } else { "FAIL " });
                        }
                        if !ok {
                            failures.push(label);
                        }
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {count} cells off level:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn silk_only_decodes_at_the_input_level() {
    let d: &[u16] = &[100, 200, 400, 600];
    sweep_mode(
        Mode::SilkOnly,
        &[
            (Bandwidth::Nb, d, &[8_000, 16_000]),
            (Bandwidth::Mb, d, &[12_000, 24_000]),
            (Bandwidth::Wb, d, &[12_000, 24_000]),
        ],
    );
}

#[test]
fn hybrid_decodes_at_the_input_level() {
    let d: &[u16] = &[100, 200, 400, 600];
    sweep_mode(
        Mode::Hybrid,
        &[
            (Bandwidth::Swb, d, &[16_000, 32_000]),
            (Bandwidth::Fb, d, &[24_000, 48_000]),
        ],
    );
}

#[test]
fn celt_only_decodes_at_the_input_level() {
    let d: &[u16] = &[25, 50, 100, 200, 400, 600];
    sweep_mode(
        Mode::CeltOnly,
        &[
            (Bandwidth::Nb, d, &[24_000, 48_000]),
            (Bandwidth::Wb, d, &[24_000, 48_000]),
            (Bandwidth::Swb, d, &[32_000, 64_000]),
            (Bandwidth::Fb, d, &[32_000, 64_000]),
        ],
    );
}
