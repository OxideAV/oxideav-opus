//! Low-rate CELT on pure tones keeps the waveform's peak near the
//! source's.
//!
//! At 6–16 kb/s the §4.3.3 static allocation funds the bottom of the
//! spectrum and band skipping drops the top, whatever the envelope.
//! A tone above the funded range then lands in a band coded with no
//! pulses: the decoder folds noise into it at the tone's full energy,
//! the band energy stays right and the waveform turns noise-like, with
//! sample peaks of 4–6x the tone's (a −12 dBFS sweep decoded past full
//! scale). The encoder's peak-band boost (`celt_frame_encode`) funds
//! the dominant band of such a frame instead, so its shape is coded
//! with pulses.
//!
//! Each stream is decoded with the hard clip (soft clipping off) and
//! in float, so an overshoot shows as it is. Stereo below 12 kb/s is
//! not covered: there the per-channel coarse energies alone take
//! about 90% of a 20 ms frame and no band gets pulses at all.

use oxideav_opus::Mode;
use oxideav_opus::decoder::OpusDecoder;
use oxideav_opus::opus_encoder::{Application, OpusEncoder};

const RATE: usize = 48_000;
/// −12 dBFS.
const AMP: f64 = 0.251_188_643_150_958;

/// `seconds` of a −12 dBFS exponential sweep from 50 Hz to 16 kHz.
fn sweep(seconds: f64) -> Vec<f64> {
    let len = (RATE as f64 * seconds) as usize;
    let k = (16_000.0f64 / 50.0).ln();
    (0..len)
        .map(|i| {
            let t = i as f64 / RATE as f64;
            let phase =
                std::f64::consts::TAU * 50.0 * seconds / k * ((t / seconds * k).exp() - 1.0);
            AMP * phase.sin()
        })
        .collect()
}

/// `seconds` of a −12 dBFS steady tone.
fn tone(hz: f64, seconds: f64) -> Vec<f64> {
    let len = (RATE as f64 * seconds) as usize;
    (0..len)
        .map(|i| AMP * (std::f64::consts::TAU * hz * i as f64 / RATE as f64).sin())
        .collect()
}

struct Peaks {
    /// Largest |decoded| over the source peak (float decode).
    ratio: f64,
    /// 16-bit decoded samples sitting on a rail.
    railed: usize,
}

/// CELT-only encode of `x` (duplicated to every channel), decoded
/// both as 16-bit with the hard clip and as float.
fn run(x: &[f64], channels: usize, bitrate: u32) -> Peaks {
    let mut enc = OpusEncoder::new(channels, Application::Audio, bitrate).unwrap();
    enc.set_mode(Some(Mode::CeltOnly)).unwrap();
    let mut dec = OpusDecoder::new();
    dec.set_soft_clip(false);
    let mut dec_f = OpusDecoder::new();
    let fl = enc.frame_samples();
    let pcm: Vec<i16> = x.iter().map(|&v| (v * 32_768.0).round() as i16).collect();
    let (mut peak, mut railed) = (0.0f64, 0usize);
    for f in pcm.chunks_exact(fl) {
        let inter: Vec<i16> = f
            .iter()
            .flat_map(|&v| std::iter::repeat_n(v, channels))
            .collect();
        let packet = enc.encode_frame(&inter).unwrap();
        let d = dec.decode_packet(&packet).unwrap();
        railed += d
            .pcm
            .iter()
            .filter(|&&v| v == i16::MAX || v == i16::MIN)
            .count();
        let d = dec_f.decode_packet_f32(&packet).unwrap();
        peak = d.pcm.iter().fold(peak, |m, &v| m.max(f64::from(v).abs()));
    }
    let source_peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    Peaks {
        ratio: peak / source_peak,
        railed,
    }
}

#[test]
fn low_rate_celt_sweep_stays_below_full_scale() {
    let x = sweep(4.0);
    let mut failures = Vec::new();
    for (channels, rates) in [
        (1usize, &[8_000u32, 12_000, 16_000][..]),
        (2, &[12_000, 16_000]),
    ] {
        for &bitrate in rates {
            let p = run(&x, channels, bitrate);
            let label = format!(
                "sweep ch{channels} {bitrate} b/s: peak x{:.2}, {} railed samples",
                p.ratio, p.railed
            );
            println!("{label}");
            // Before the peak-band boost: x5.6–6.1, 19–40 railed
            // samples (mono), x4.9–5.4, 23–31 (stereo).
            if p.ratio > 3.5 || p.railed > 0 {
                failures.push(label);
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn low_rate_celt_tones_keep_their_peak() {
    let mut failures = Vec::new();
    for hz in [440.0, 1_000.0, 3_000.0] {
        let x = tone(hz, 2.0);
        for bitrate in [8_000u32, 12_000, 16_000] {
            let p = run(&x, 1, bitrate);
            let label = format!("{hz} Hz mono {bitrate} b/s: peak x{:.2}", p.ratio);
            println!("{label}");
            if p.ratio > 2.5 || p.railed > 0 {
                failures.push(label);
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
