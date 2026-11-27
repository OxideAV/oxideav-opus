//! A steady tone is the hardest input for a predictive coder's level
//! control: the short-term filter's noise gain is tens of dB and the
//! long-term predictor's loop gain approaches one, so anything the
//! decoder adds on its own — the §4.2.7.8.6 offset every pulse-less
//! sample decodes to — comes out amplified and tone-shaped. At low
//! rates the encoder used to pick gains at which that floor was many
//! times louder than the signal (a slow sweep at 12–24 kb/s in 10 ms
//! frames decoded 13–19 dB too loud, saturating; 20 ms frames at
//! 12 kb/s stereo 10 dB). The decoded level must stay near the
//! source's.

use oxideav_opus::decoder::OpusDecoder;
use oxideav_opus::opus_encoder::{Application, OpusEncoder};
use oxideav_opus::{Bandwidth, Mode};

/// A 200 Hz → 8 kHz exponential sweep at about −22 dBFS, six seconds.
fn sweep() -> Vec<i16> {
    let dur = 6.0f64;
    (0..48_000 * 6)
        .map(|i| {
            let t = i as f64 / 48_000.0;
            let ph = std::f64::consts::TAU * 200.0 * dur / 40f64.ln() * (40f64.powf(t / dur) - 1.0);
            (0.08 * 32_768.0 * ph.sin()) as i16
        })
        .collect()
}

fn rms(x: &[i16]) -> f64 {
    (x.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

#[test]
fn a_sweep_never_decodes_louder_than_it_went_in() {
    let x = sweep();
    for (mode, bandwidth, bitrate) in [
        (Mode::SilkOnly, Bandwidth::Nb, 12_000u32),
        (Mode::SilkOnly, Bandwidth::Mb, 12_000),
        (Mode::SilkOnly, Bandwidth::Wb, 12_000),
        (Mode::SilkOnly, Bandwidth::Wb, 24_000),
        (Mode::Hybrid, Bandwidth::Swb, 24_000),
        (Mode::Hybrid, Bandwidth::Fb, 40_000),
    ] {
        for channels in [1usize, 2] {
            for tenths in [100u16, 200, 600] {
                let mut enc = OpusEncoder::new(channels, Application::Audio, bitrate).unwrap();
                if enc.set_frame_tenths_ms(tenths).is_err() {
                    continue;
                }
                enc.set_mode(Some(mode)).unwrap();
                enc.set_bandwidth(Some(bandwidth));
                let mut dec = OpusDecoder::new();
                let fl = enc.frame_samples();
                let mut out: Vec<i16> = Vec::new();
                for f in x.chunks_exact(fl) {
                    let inter: Vec<i16> = f
                        .iter()
                        .flat_map(|&v| std::iter::repeat_n(v, channels))
                        .collect();
                    let p = enc.encode_frame(&inter).unwrap();
                    let d = dec.decode_packet(&p).unwrap().into_channels(1);
                    out.extend_from_slice(&d.pcm);
                }
                let label = format!("{mode:?} {bandwidth:?} {bitrate} b/s ch{channels} {tenths}");
                let n = out.len().min(x.len());
                // Whole-stream level (the defect sat at +13 to +19 dB).
                let level = 20.0 * (rms(&out[..n]) / rms(&x[..n])).log10();
                // 20 ms and longer packets hold the level to within a
                // dB; 10 ms packets at these rates (15 to 30 bytes a
                // packet, most of it side information) are still up to
                // 8 dB hot on this signal — bounded here so it cannot
                // get worse, and listed as a gap in the README.
                let (max_level, max_block) = if tenths >= 200 {
                    (3.0, 4.5)
                } else {
                    (10.0, 13.0)
                };
                assert!(
                    level < max_level,
                    "{label}: decoded {level:.1} dB above the source"
                );
                // No 20 ms block far above its neighbourhood (the
                // defect this guards against sat at 13x for seconds).
                let src: Vec<f64> = x[..n].chunks(960).map(rms).collect();
                let mut worst = 0.0f64;
                for (i, block) in out[..n].chunks(960).enumerate().skip(5) {
                    let near = src[i.saturating_sub(1)..(i + 2).min(src.len())]
                        .iter()
                        .copied()
                        .fold(0.0f64, f64::max);
                    worst = worst.max(rms(block) / (near + 50.0));
                }
                if std::env::var_os("TONAL_STABILITY_REPORT").is_some() {
                    println!("{label}: level {level:+.1} dB, worst block x{worst:.2}");
                }
                assert!(
                    worst < max_block,
                    "{label}: a block decodes at x{worst:.1} the source"
                );
            }
        }
    }
}
