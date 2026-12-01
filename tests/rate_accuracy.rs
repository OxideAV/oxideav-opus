//! Delivered bitrate against the target: hard CBR is exact on every
//! packet, VBR lands on the target on average, constrained VBR never
//! exceeds its reservoir.

use oxideav_opus::{Application, OpusEncoder};

#[path = "support/test_signals.rs"]
mod test_signals;

fn pcm16(signal: &str, seconds: f64, channels: usize) -> Vec<i16> {
    test_signals::by_name(signal, seconds, channels)
        .expect("known signal")
        .iter()
        .map(|&v| (v * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16)
        .collect()
}

fn packet_sizes(enc: &mut OpusEncoder, pcm: &[i16]) -> Vec<usize> {
    let frame = enc.frame_samples() * enc.channels();
    pcm.chunks_exact(frame)
        .map(|c| enc.encode_frame(c).expect("encode").len())
        .collect()
}

/// Hard CBR: every packet has exactly the configured size, whatever
/// the mode, across the stream's mode transitions (whose redundant
/// frame comes out of the packet's own budget) and through rate-
/// starved frames (which fall back to a pulse-less encoding).
#[test]
fn hard_cbr_packets_have_exactly_the_target_size() {
    let mut checked = 0usize;
    for signal in ["speech", "transients", "quiet"] {
        for channels in [1usize, 2] {
            let pcm = pcm16(signal, 3.0, channels);
            for (bitrate, tenths) in [
                (8_000u32, 200u16),
                (12_000, 200),
                (16_000, 200),
                (24_000, 200),
                (32_000, 200),
                (64_000, 200),
                (16_000, 100),
                (24_000, 600),
            ] {
                let mut enc = OpusEncoder::new(channels, Application::Audio, bitrate).unwrap();
                enc.set_frame_tenths_ms(tenths).unwrap();
                enc.set_vbr(false);
                let want = bitrate as usize * usize::from(tenths) / 80_000;
                let sizes = packet_sizes(&mut enc, &pcm);
                let off: Vec<(usize, usize)> = sizes
                    .iter()
                    .copied()
                    .enumerate()
                    .filter(|&(_, s)| s != want)
                    .collect();
                assert!(
                    off.is_empty(),
                    "{signal} ch{channels} {bitrate} b/s {tenths}: {} of {} packets are not {want} bytes: {:?}",
                    off.len(),
                    sizes.len(),
                    &off[..off.len().min(8)]
                );
                checked += sizes.len();
            }
        }
    }
    assert!(checked > 5_000);
}

/// Unconstrained VBR averages to the target, pauses included: what a
/// pause leaves unspent is handed back to the following packets.
#[test]
fn vbr_average_lands_on_the_target() {
    for signal in ["speech", "music"] {
        for channels in [1usize, 2] {
            let pcm = pcm16(signal, 6.0, channels);
            for bitrate in [16_000u32, 32_000, 64_000] {
                let mut enc = OpusEncoder::new(channels, Application::Audio, bitrate).unwrap();
                let sizes = packet_sizes(&mut enc, &pcm);
                let kbps = sizes.iter().sum::<usize>() as f64 * 8.0 / 6.0;
                let ratio = kbps / f64::from(bitrate);
                assert!(
                    (0.93..=1.03).contains(&ratio),
                    "{signal} ch{channels} {bitrate} b/s: delivered {:.0} b/s ({:.1} %)",
                    kbps,
                    100.0 * ratio
                );
            }
        }
    }
}

/// Constrained VBR: no window of consecutive packets exceeds the
/// target by more than the 100 ms reservoir (plus one packet of
/// rounding).
#[test]
fn constrained_vbr_stays_inside_its_reservoir() {
    for signal in ["speech", "music", "transients"] {
        let pcm = pcm16(signal, 5.0, 2);
        for bitrate in [24_000u32, 48_000, 96_000] {
            let mut enc = OpusEncoder::new(2, Application::Audio, bitrate).unwrap();
            enc.set_constrained_vbr(true).unwrap();
            let sizes = packet_sizes(&mut enc, &pcm);
            let per_packet = f64::from(bitrate) * 0.02 / 8.0;
            let reservoir = f64::from(bitrate) * 0.1 / 8.0;
            let mut worst = 0.0f64;
            for start in 0..sizes.len() {
                let mut excess = 0.0f64;
                for &s in &sizes[start..] {
                    excess += s as f64 - per_packet;
                    worst = worst.max(excess);
                }
            }
            assert!(
                worst <= reservoir + per_packet + 1.0,
                "{signal} {bitrate} b/s: {worst:.0} bytes over the target in one run (reservoir {reservoir:.0})"
            );
            let kbps = sizes.iter().sum::<usize>() as f64 * 8.0 / 5.0;
            assert!(
                kbps <= f64::from(bitrate) * 1.02,
                "{signal} {bitrate} b/s: delivered {kbps:.0} b/s"
            );
        }
    }
}
