//! Stereo SILK rate split: how the mid and side channels of a stereo
//! SILK layer (SILK-only and Hybrid) share the bits.
//!
//! * The side channel is quantised in proportion to its level, so a
//!   weak side costs few bits and the mid keeps most of the packet.
//!   On panned stereo music this lifts the waveform SNR by 5–6 dB at
//!   32–48 kb/s against the old one-target-for-both split.
//! * Each channel shapes its coding noise (§5.2.3.3) for its own share
//!   of the bits. A near-mono pair codes like a mono stream at the
//!   full rate, where it used to shape as if it had half of it and
//!   stopped near the ~20 dB waveform-SNR ceiling of the low-rate
//!   chirp pair.

use oxideav_opus::{Application, Bandwidth, Mode, OpusDecoder, OpusEncoder};

#[path = "support/quality_metrics.rs"]
mod quality_metrics;
#[path = "support/test_signals.rs"]
mod test_signals;

/// 1.5 s, 48 kHz exponential sine sweep 200 Hz → 3 kHz at −12 dBFS,
/// interleaved over `channels` identical channels.
fn sweep(channels: usize) -> Vec<f64> {
    let n = 72_000usize;
    let amp = 10f64.powf(-12.0 / 20.0);
    let k = (3_000.0f64 / 200.0).ln() / n as f64;
    let mut ph = 0.0f64;
    let mut out = Vec::with_capacity(n * channels);
    for i in 0..n {
        ph += std::f64::consts::TAU * 200.0 * (k * i as f64).exp() / 48_000.0;
        for _ in 0..channels {
            out.push(amp * ph.sin());
        }
    }
    out
}

/// Hard-CBR encode at `kbps` in `mode` (SILK-only at WB, Hybrid at
/// FB), decode, and return the segmental SNR against the source.
fn seg_snr(x: &[f64], channels: usize, mode: Mode, kbps: u32) -> f64 {
    let mut enc = OpusEncoder::new(channels, Application::Audio, kbps * 1000).unwrap();
    enc.set_mode(Some(mode)).unwrap();
    enc.set_bandwidth(Some(if mode == Mode::SilkOnly {
        Bandwidth::Wb
    } else {
        Bandwidth::Fb
    }));
    enc.set_vbr(false);
    let mut dec = OpusDecoder::new();
    let pcm: Vec<i16> = x
        .iter()
        .map(|&v| (v * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16)
        .collect();
    let src: Vec<f64> = pcm.iter().map(|&v| f64::from(v) / 32_768.0).collect();
    let mut out = Vec::with_capacity(x.len());
    for f in pcm.chunks_exact(enc.frame_samples() * channels) {
        let p = enc.encode_frame(f).unwrap();
        out.extend(
            dec.decode_packet(&p)
                .unwrap()
                .pcm
                .iter()
                .map(|&v| f64::from(v) / 32_768.0),
        );
    }
    let n = out.len().min(src.len());
    quality_metrics::measure(&src[..n], &out[..n], channels).seg_snr_db
}

/// A stereo pair with identical channels codes as well as the mono
/// signal at the same total rate (it codes mid-only, and the mid gets
/// the whole rate's noise shaping). The even split this replaces left
/// the stereo sweep at 23.0 / 23.1 dB (SILK-only / Hybrid) against the
/// mono's 41.1 / 41.2 dB; it now measures 40.7 / 40.4 dB.
#[test]
fn near_mono_stereo_matches_mono() {
    for mode in [Mode::SilkOnly, Mode::Hybrid] {
        let mono = seg_snr(&sweep(1), 1, mode, 64);
        let stereo = seg_snr(&sweep(2), 2, mode, 64);
        eprintln!("{mode:?} 64 kb/s sweep: mono {mono:.2} dB, stereo {stereo:.2} dB");
        assert!(
            stereo >= mono - 2.0,
            "{mode:?}: stereo seg-SNR {stereo:.2} dB, mono {mono:.2} dB"
        );
    }
}

/// Panned stereo music: the side channel no longer takes half the
/// SILK bits. With the even split these clips measured 5.0 / 4.8 dB
/// (SILK-only / Hybrid, 32 kb/s) and 10.0 / 9.0 dB (48 kb/s); they now
/// measure 11.3 / 11.0 and 15.1 / 14.0 dB.
#[test]
fn stereo_music_keeps_bits_in_the_mid() {
    let x = test_signals::music(1.5, 2);
    // (mode, kb/s, seg-SNR floor)
    let cases = [
        (Mode::SilkOnly, 32, 7.0),
        (Mode::Hybrid, 32, 7.0),
        (Mode::SilkOnly, 48, 13.0),
        (Mode::Hybrid, 48, 13.0),
    ];
    for (mode, kbps, floor) in cases {
        let got = seg_snr(&x, 2, mode, kbps);
        eprintln!("{mode:?} {kbps} kb/s stereo music: seg-SNR {got:.2} dB");
        assert!(
            got >= floor,
            "{mode:?} {kbps} kb/s: seg-SNR {got:.2} dB under {floor} dB"
        );
    }
}
