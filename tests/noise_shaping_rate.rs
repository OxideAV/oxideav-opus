//! Rate-dependent SILK noise shaping (the §5.2.3.3 chirp spread
//! narrowed as the per-channel SILK rate rises).
//!
//! * At low rates the encoder keeps the §5.2.3.3 chirps exactly: the
//!   pinned streams below are the encoder's output from before the
//!   rate-dependent spread existed, packet for packet. A deliberate
//!   change of the low-rate SILK / Hybrid encoder re-pins them; an
//!   accidental one (the spread leaking below its knee) fails here.
//! * At high rates the coded signal path turns flat and the waveform
//!   SNR rises well past the ~22 dB ceiling the fixed chirp pair left
//!   on the SILK-only and Hybrid SILK layers.

use oxideav_opus::{Application, Bandwidth, Mode, OpusDecoder, OpusEncoder};

#[path = "support/quality_metrics.rs"]
mod quality_metrics;
#[path = "support/test_signals.rs"]
mod test_signals;

/// FNV-1a over every packet's length and bytes.
fn fnv1a(packets: &[Vec<u8>]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut eat = |b: u8| {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for p in packets {
        for b in (p.len() as u32).to_le_bytes() {
            eat(b);
        }
        for &b in p {
            eat(b);
        }
    }
    h
}

struct Run {
    packets: Vec<Vec<u8>>,
    seg_snr_db: f64,
    lsd_db: f64,
}

fn run(signal: &str, seconds: f64, channels: usize, mode: Mode, kbps: u32, vbr: bool) -> Run {
    let x = test_signals::by_name(signal, seconds, channels).expect("known signal");
    let mut enc = OpusEncoder::new(channels, Application::Audio, kbps * 1000).unwrap();
    enc.set_mode(Some(mode)).unwrap();
    enc.set_bandwidth(Some(if mode == Mode::SilkOnly {
        Bandwidth::Wb
    } else {
        Bandwidth::Fb
    }));
    enc.set_vbr(vbr);
    let mut dec = OpusDecoder::new();
    let pcm: Vec<i16> = x
        .iter()
        .map(|&v| (v * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16)
        .collect();
    let mut packets = Vec::new();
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
        packets.push(p);
    }
    let n = out.len().min(x.len());
    let m = quality_metrics::measure(&x[..n], &out[..n], channels);
    Run {
        packets,
        seg_snr_db: m.seg_snr_db,
        lsd_db: m.lsd_db,
    }
}

/// Low-rate SILK-only and Hybrid streams, mono and stereo, VBR and
/// CBR: byte-identical to the encoder with the fixed §5.2.3.3 chirps.
/// The two stereo pins were re-taken when the side channel's pulse
/// target and mid-only bar started following its level (see
/// `tests/stereo_rate_split.rs`), checked equal to the same encoder
/// with the chirp spread forced on; the mono pins are unchanged. The
/// stereo Hybrid case moved from 48 to 32 kb/s: each channel now
/// shapes for its own share of the bits, and at 48 kb/s the mid of
/// this clip carries enough of them to pass the knee. All six were
/// re-taken when the default complexity rung moved to the 2-state
/// §5.2.3.8 trellis, and again when the 48 kHz → SILK decimator's
/// pass band widened, each time checked equal to the same encoder
/// with the chirp spread forced to the §5.2.3.3 pair at every rate.
#[test]
fn low_rate_streams_keep_the_rfc_chirps() {
    let cases: [(&str, usize, Mode, u32, bool, u64); 6] = [
        ("speech", 1, Mode::SilkOnly, 16, true, 0xe5ee_7161_7295_d9d7),
        ("music", 1, Mode::SilkOnly, 12, false, 0xa715_4dfc_1eb0_9c58),
        ("speech", 2, Mode::SilkOnly, 32, true, 0x8084_087e_89a8_2d2a),
        ("speech", 1, Mode::Hybrid, 24, true, 0x2b5b_1507_3371_053f),
        ("music", 1, Mode::Hybrid, 16, false, 0x9608_9b98_a222_58bb),
        ("music", 2, Mode::Hybrid, 32, true, 0x7759_b225_5545_5dd7),
    ];
    let mut bad = Vec::new();
    for (signal, ch, mode, kbps, vbr, want) in cases {
        let r = run(signal, 1.0, ch, mode, kbps, vbr);
        let got = fnv1a(&r.packets);
        eprintln!("{signal} {ch}ch {mode:?} {kbps} kb/s vbr={vbr}: {got:#018x}");
        if got != want {
            bad.push(format!(
                "{signal} {ch}ch {mode:?} {kbps} kb/s vbr={vbr}: {got:#018x}"
            ));
        }
    }
    assert!(bad.is_empty(), "low-rate streams changed: {bad:?}");
}

/// High rates: the flat coded signal path lifts the waveform SNR far
/// past the fixed chirp pair's, without a log-spectral regression.
/// With the fixed pair these clips measured seg-SNR 22.4 / 15.4 /
/// 23.3 dB and LSD 4.68 / 1.60 / 1.96 dB (the LSD ceilings); with the
/// rate-dependent spread 29.3 / 23.5 / 35.6 dB and 4.63 / 1.16 /
/// 1.86 dB.
#[test]
fn high_rate_streams_gain_snr() {
    // (signal, channels, mode, kb/s, seg-SNR floor, LSD ceiling)
    let cases: [(&str, usize, Mode, u32, f64, f64); 3] = [
        ("music", 1, Mode::SilkOnly, 64, 26.0, 4.68),
        ("speech", 1, Mode::Hybrid, 96, 20.0, 1.60),
        ("music", 1, Mode::Hybrid, 96, 31.0, 1.96),
    ];
    for (signal, ch, mode, kbps, floor, ceil) in cases {
        let r = run(signal, 1.5, ch, mode, kbps, true);
        eprintln!(
            "{signal} {ch}ch {mode:?} {kbps} kb/s: seg-SNR {:.2} dB, LSD {:.2} dB",
            r.seg_snr_db, r.lsd_db
        );
        assert!(
            r.seg_snr_db >= floor,
            "{signal} {mode:?} {kbps} kb/s: seg-SNR {:.2} dB under {floor} dB",
            r.seg_snr_db
        );
        assert!(
            r.lsd_db <= ceil,
            "{signal} {mode:?} {kbps} kb/s: LSD {:.2} dB over {ceil} dB",
            r.lsd_db
        );
    }
}
