//! Stereo input at very low rates travels as mono packets (RFC 6716
//! §2.1.2: "it is desirable to encode a stereo input stream in mono
//! (e.g., because the bitrate is too low to encode stereo with
//! sufficient quality)").
//!
//! * Below 11 kb/s the encoder sends the `(L+R)/2` downmix as mono
//!   packets; from 12 kb/s it sends stereo ones; in between, the
//!   channel count in use stays (hysteresis).
//! * A decoder outputs each packet's own channel count (or, like the
//!   registry adapter, the stream's): the direct API's
//!   [`DecodedAudio::into_channels`] lays the mono packets out as
//!   stereo again.
//! * At 6–8 kb/s mono packets beat stereo ones (forced with
//!   [`OpusEncoder::set_force_channels`]) on music (MDCT layer: 3.1 /
//!   3.4 dB of segmental SNR, 1.5 / 2.2 dB of noise-to-mask ratio; LP
//!   layer: 0.7 / 0.8 dB and 1.0 / 0.5 dB), and on a tone sweep the
//!   noise-to-mask ratio drops 6–10 dB on the MDCT layer, with 4–7×
//!   fewer samples past 1.5× the input peak (the folded noise the
//!   starved stereo frame replaces the tone with).
//! * Rate walks across the threshold switch the channel count (with
//!   the §4.5 stereo-width fade) on every operating mode, without
//!   level jumps, and every packet's §6 final range matches the
//!   decoder's.

use oxideav_opus::{Application, DecodedAudio, Mode, OpusDecoder, OpusEncoder};

#[path = "support/quality_metrics.rs"]
mod quality_metrics;
#[path = "support/test_signals.rs"]
mod test_signals;

/// −12 dBFS exponential sweep 100 Hz → 8 kHz, panned (right 3 dB down).
fn sweep(seconds: f64) -> Vec<f64> {
    let n = (seconds * 48_000.0) as usize;
    let amp = 10f64.powf(-12.0 / 20.0);
    let k = (8_000.0f64 / 100.0).ln() / n as f64;
    let mut ph = 0.0f64;
    let mut out = Vec::with_capacity(2 * n);
    for i in 0..n {
        ph += std::f64::consts::TAU * 100.0 * (k * i as f64).exp() / 48_000.0;
        out.push(amp * ph.sin());
        out.push(0.7 * amp * ph.sin());
    }
    out
}

fn to_i16(x: &[f64]) -> Vec<i16> {
    x.iter()
        .map(|&v| (v * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16)
        .collect()
}

struct Run {
    /// TOC stereo flag per packet.
    stereo: Vec<bool>,
    /// Decode, re-laid out as stereo, full scale ±1.0.
    out: Vec<f64>,
}

/// Encode stereo `pcm` at `bps` packet by packet (`rate_at` may move
/// the bitrate per packet), decode it with the direct API and check
/// the final range of every packet.
fn run(
    pcm: &[i16],
    adaptive: bool,
    mode: Option<Mode>,
    force: Option<usize>,
    rate_at: impl Fn(usize) -> u32,
) -> Run {
    let mut enc = OpusEncoder::new(2, Application::Audio, rate_at(0)).unwrap();
    enc.set_signal_adaptive(adaptive);
    enc.set_mode(mode).unwrap();
    enc.set_force_channels(force).unwrap();
    let mut dec = OpusDecoder::new();
    let mut stereo = Vec::new();
    let mut out = Vec::with_capacity(pcm.len());
    for (k, f) in pcm.chunks_exact(enc.frame_samples() * 2).enumerate() {
        enc.set_bitrate(rate_at(k)).unwrap();
        let p = enc.encode_frame(f).unwrap();
        let is_stereo = p[0] & 0x04 != 0;
        assert_eq!(enc.coded_channels(), 1 + usize::from(is_stereo));
        stereo.push(is_stereo);
        let d: DecodedAudio = dec.decode_packet(&p).unwrap();
        assert_eq!(dec.final_range(), enc.final_range(), "packet {k}");
        assert_eq!(usize::from(d.channels), enc.coded_channels());
        let d = d.into_channels(2);
        assert_eq!(d.channels, 2);
        out.extend(d.pcm.iter().map(|&v| f64::from(v) / 32_768.0));
    }
    Run { stereo, out }
}

fn peak(x: &[f64]) -> f64 {
    x.iter().fold(0.0f64, |m, v| m.max(v.abs()))
}

#[test]
fn stereo_input_at_6_and_8_kbps_sends_mono_packets() {
    let music = test_signals::music(3.0, 2);
    let tone = sweep(3.0);
    for kbps in [6u32, 8] {
        for adaptive in [false, true] {
            let pcm = to_i16(&music);
            let src: Vec<f64> = pcm.iter().map(|&v| f64::from(v) / 32_768.0).collect();
            let mono = run(&pcm, adaptive, None, None, |_| kbps * 1000);
            assert!(
                mono.stereo.iter().all(|&s| !s),
                "{kbps} kb/s: stereo packets"
            );
            let stereo = run(&pcm, adaptive, None, Some(2), |_| kbps * 1000);
            assert!(stereo.stereo.iter().all(|&s| s));
            let m = quality_metrics::measure(&src, &mono.out, 2);
            let s = quality_metrics::measure(&src, &stereo.out, 2);
            eprintln!(
                "music {kbps} kb/s adaptive={adaptive}: mono packets seg {:.2} nmr {:.2} lsd {:.2}; \
                 stereo packets seg {:.2} nmr {:.2} lsd {:.2}",
                m.seg_snr_db, m.nmr_db, m.lsd_db, s.seg_snr_db, s.nmr_db, s.lsd_db
            );
            assert!(m.seg_snr_db > s.seg_snr_db + 0.2, "{kbps} kb/s seg-SNR");
            // (The 2-state §5.2.3.8 trellis of the default complexity
            // rung narrowed the 8 kb/s NMR lead from 0.39 to 0.12 dB:
            // it lowers the stereo packets' NMR, not the mono ones'.)
            assert!(m.nmr_db < s.nmr_db - 0.1, "{kbps} kb/s NMR");
            assert!(m.lsd_db < s.lsd_db + 0.5, "{kbps} kb/s LSD");
            assert!(m.level_db.abs() < 3.0, "{kbps} kb/s level");

            // Tones: the stereo MDCT frame at these rates has bits for
            // little but the band energies, and the folded noise that
            // replaces the tone peaks far above the input.
            let pcm = to_i16(&tone);
            let src: Vec<f64> = pcm.iter().map(|&v| f64::from(v) / 32_768.0).collect();
            let mono = run(&pcm, adaptive, None, None, |_| kbps * 1000);
            let stereo = run(&pcm, adaptive, None, Some(2), |_| kbps * 1000);
            let (pm, ps) = (peak(&mono.out) / peak(&src), peak(&stereo.out) / peak(&src));
            let limit = 1.5 * peak(&src);
            let over = |x: &[f64]| x.iter().filter(|v| v.abs() > limit).count();
            let (om, os) = (over(&mono.out), over(&stereo.out));
            let m = quality_metrics::measure(&src, &mono.out, 2);
            let s = quality_metrics::measure(&src, &stereo.out, 2);
            eprintln!(
                "sweep {kbps} kb/s adaptive={adaptive}: peak x{pm:.2} / x{ps:.2}, \
                 {om} / {os} samples over 1.5x, nmr {:.2} / {:.2} (mono / stereo packets)",
                m.nmr_db, s.nmr_db
            );
            assert!(pm <= ps + 0.05, "{kbps} kb/s: peak x{pm:.2} vs x{ps:.2}");
            assert!(om * 3 <= os, "{kbps} kb/s: {om} vs {os} samples over 1.5x");
            assert!(m.nmr_db < s.nmr_db, "{kbps} kb/s sweep NMR");
        }
    }
}

#[test]
fn stereo_input_from_12_kbps_keeps_stereo_packets() {
    let pcm = to_i16(&test_signals::speech(1.0, 2));
    for kbps in [12u32, 16, 24, 64] {
        for adaptive in [false, true] {
            let r = run(&pcm, adaptive, None, None, |_| kbps * 1000);
            assert!(
                r.stereo.iter().all(|&s| s),
                "{kbps} kb/s adaptive={adaptive}: mono packets"
            );
        }
    }
}

/// 11–12 kb/s keeps the channel count in use.
#[test]
fn channel_count_has_hysteresis() {
    let pcm = to_i16(&test_signals::music(1.6, 2));
    // 20 ms packets: 16 → 11.5 → 10 → 11.5 → 12 kb/s, 16 packets each.
    let rates = [16_000u32, 11_500, 10_000, 11_500, 12_000];
    let r = run(&pcm, false, None, None, |k| rates[(k / 16).min(4)]);
    let leg = |i: usize| &r.stereo[i * 16 + 1..(i + 1) * 16];
    assert!(leg(0).iter().all(|&s| s), "16 kb/s");
    assert!(leg(1).iter().all(|&s| s), "11.5 kb/s from stereo");
    assert!(leg(2).iter().all(|&s| !s), "10 kb/s");
    assert!(leg(3).iter().all(|&s| !s), "11.5 kb/s from mono");
    assert!(leg(4).iter().all(|&s| s), "12 kb/s");
    // The change lands one packet after the knob (the transition
    // carrier is coded in the old configuration).
    assert!(r.stereo[32]);
    assert!(!r.stereo[33]);
}

#[test]
fn forced_channel_count_wins() {
    let pcm = to_i16(&test_signals::music(0.4, 2));
    assert!(
        run(&pcm, false, None, Some(2), |_| 6_000)
            .stereo
            .iter()
            .all(|&s| s)
    );
    assert!(
        run(&pcm, false, None, Some(1), |_| 64_000)
            .stereo
            .iter()
            .all(|&s| !s)
    );
    let mut mono = OpusEncoder::new(1, Application::Audio, 6_000).unwrap();
    assert!(mono.set_force_channels(Some(2)).is_err());
    assert!(mono.set_force_channels(Some(1)).is_ok());
    let mut stereo = OpusEncoder::new(2, Application::Audio, 6_000).unwrap();
    assert!(stereo.set_force_channels(Some(3)).is_err());
    assert!(stereo.set_force_channels(Some(0)).is_err());
    assert_eq!(stereo.coded_channels(), 1);
    stereo.set_force_channels(Some(2)).unwrap();
    assert_eq!(stereo.force_channels(), Some(2));
    assert_eq!(stereo.coded_channels(), 2);
}

/// Rate walks across the threshold, on every operating mode: the
/// channel count switches both ways, the decode stays at the source
/// level, and no 40 ms block jumps above the loudest source block
/// around it.
#[test]
fn rate_walks_switch_channel_count_cleanly() {
    let src_f = test_signals::music(4.0, 2);
    let pcm = to_i16(&src_f);
    let src: Vec<f64> = pcm.iter().map(|&v| f64::from(v) / 32_768.0).collect();
    let walk = [
        24_000u32, 8_000, 16_000, 6_000, 32_000, 9_000, 20_000, 7_000,
    ];
    for (mode, adaptive) in [
        (None, false),
        (None, true),
        (Some(Mode::SilkOnly), false),
        (Some(Mode::Hybrid), false),
        (Some(Mode::CeltOnly), false),
    ] {
        let r = run(&pcm, adaptive, mode, None, |k| walk[(k / 10) % walk.len()]);
        let switches = r.stereo.windows(2).filter(|w| w[0] != w[1]).count();
        assert!(switches >= 6, "{mode:?}: {switches} channel switches");
        let m = quality_metrics::measure(&src, &r.out, 2);
        assert!(m.level_db.abs() < 3.0, "{mode:?}: level {:.2}", m.level_db);
        // Downmix block levels, decode against source.
        let mix = |x: &[f64]| -> Vec<f64> {
            x.as_chunks::<2>()
                .0
                .iter()
                .map(|p| 0.5 * (p[0] + p[1]))
                .collect()
        };
        let (s, d) = (mix(&src), mix(&r.out));
        let delay = m.delay.max(0) as usize;
        let blk = 1920;
        let rms = |x: &[f64]| (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt();
        let src_blocks: Vec<f64> = s.chunks(blk).map(rms).collect();
        let floor = rms(&s) * 0.1;
        let mut worst = 0.0f64;
        for (i, b) in d[delay..].chunks(blk).enumerate().skip(4) {
            let near = src_blocks[i.saturating_sub(2)..(i + 2).min(src_blocks.len())]
                .iter()
                .copied()
                .fold(0.0f64, f64::max);
            worst = worst.max(rms(b) / (near + floor));
        }
        eprintln!(
            "{mode:?} adaptive={adaptive}: {switches} switches, level {:+.2} dB, worst block x{worst:.2}",
            m.level_db
        );
        assert!(worst < 1.6, "{mode:?}: worst block x{worst:.2}");
    }
}
