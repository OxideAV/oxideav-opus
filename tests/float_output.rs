//! Floating-point decode output ([`OpusDecoder::decode_packet_f32`]).
//!
//! The float path is not a conversion of the 16-bit output: the CELT
//! layer contributes its synthesis before any 16-bit rounding, and
//! nothing is clipped. These tests pin the contract:
//!
//! * the decoder state advances identically whichever output is
//!   requested, so the i16 output of a stream that interleaves both
//!   calls is bit-identical to an i16-only decode;
//! * with hard clipping, the 16-bit output is exactly the float output
//!   converted the reference listing's way (scale by 32768, saturate,
//!   round half up), concealment and FEC included;
//! * SILK-only audio (integer-native, RFC 6716 §4.2) converts exactly;
//! * CELT audio carries sub-LSB detail, and loud material exceeds
//!   ±1.0 instead of being clipped;
//! * every output rate (§4.2.9) and the §4.4 concealment / FEC paths
//!   keep the float twin in step.

use oxideav_opus::{DecodedAudioF32, FrameDecodeStatus, OpusDecoder};
use std::path::PathBuf;

const RATES: [u32; 5] = [48_000, 24_000, 16_000, 12_000, 8_000];

fn capture(name: &str) -> Vec<Vec<u8>> {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("tests/fixtures/conformance");
    p.push(format!("{name}.bit"));
    let raw = std::fs::read(p).expect("conformance capture");
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 8 <= raw.len() {
        let len = u32::from_be_bytes(raw[off..off + 4].try_into().unwrap()) as usize;
        off += 8;
        out.push(raw[off..off + len].to_vec());
        off += len;
    }
    out
}

fn ogg_packets(data: &[u8]) -> Vec<Vec<u8>> {
    let mut off = 0usize;
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    while off + 27 <= data.len() {
        assert_eq!(&data[off..off + 4], b"OggS");
        let nseg = data[off + 26] as usize;
        let segtab = &data[off + 27..off + 27 + nseg];
        let mut p = off + 27 + nseg;
        for &s in segtab {
            cur.extend_from_slice(&data[p..p + s as usize]);
            p += s as usize;
            if s < 255 {
                packets.push(std::mem::take(&mut cur));
            }
        }
        off = p;
    }
    packets
}

/// One step of the shared loss pattern: decode, conceal, or FEC.
#[derive(Clone, Copy, PartialEq)]
enum Step {
    Decode,
    Lose,
    FecThenDecode,
}

fn step(k: usize, lossy: bool) -> Step {
    match (lossy, k % 9) {
        (true, 4) => Step::Lose,
        (true, 5) => Step::FecThenDecode,
        _ => Step::Decode,
    }
}

/// The reference listing's float-to-16-bit conversion: scale, saturate,
/// then round half up.
fn to_i16(v: f32) -> i16 {
    ((v * 32768.0).clamp(-32768.0, 32767.0) + 0.5).floor() as i16
}

/// Decode `packets` twice: an i16-only reference (hard clipping), and a
/// decoder that takes the float path on every other packet (i16 on the
/// rest). Asserts the interleaved decoder's i16 output is bit-identical
/// to the reference and that every float packet, converted to 16 bits
/// the listing's way, IS the reference i16 packet.
/// Returns (largest |float·32768 − i16| over unclipped samples,
/// count of non-integer float samples, total float samples).
fn compare(packets: &[Vec<u8>], rate: u32, lossy: bool) -> (f64, usize, usize) {
    let mut reference = OpusDecoder::with_output_rate(rate).unwrap();
    let mut mixed = OpusDecoder::with_output_rate(rate).unwrap();
    // Compare against plain saturation so "clipped" is exactly the rails.
    reference.set_soft_clip(false);
    mixed.set_soft_clip(false);
    let mut worst = 0.0f64;
    let mut fractional = 0usize;
    let mut total = 0usize;
    let mut check = |f: &DecodedAudioF32, i: &[i16]| {
        assert_eq!(f.pcm.len(), i.len(), "float/i16 length");
        for (&fv, &iv) in f.pcm.iter().zip(i) {
            let scaled = f64::from(fv) * 32768.0;
            total += 1;
            if scaled.fract() != 0.0 {
                fractional += 1;
            }
            if iv != i16::MAX && iv != i16::MIN {
                worst = worst.max((scaled - f64::from(iv)).abs());
            }
            assert_eq!(to_i16(fv), iv, "{fv} does not round to {iv}");
        }
    };
    for (k, p) in packets.iter().enumerate() {
        let float_turn = k % 2 == 0;
        match step(k, lossy) {
            Step::Lose => {
                let r = reference.conceal_loss();
                if float_turn {
                    let f = mixed.conceal_loss_f32();
                    assert_eq!(f.frame_outcomes, r.frame_outcomes);
                    check(&f, &r.pcm);
                } else {
                    assert_eq!(mixed.conceal_loss().pcm, r.pcm, "packet {k} (conceal)");
                }
                continue;
            }
            Step::FecThenDecode => {
                let r = reference.decode_packet_fec(p);
                let m = mixed.decode_packet_fec(p);
                assert_eq!(r.ok(), m.ok(), "packet {k} (fec)");
            }
            Step::Decode => {}
        }
        let r = reference.decode_packet(p);
        if float_turn {
            match (mixed.decode_packet_f32(p), r) {
                (Ok(f), Ok(r)) => {
                    assert_eq!(f.channels, r.channels);
                    assert_eq!(f.sample_rate_hz, r.sample_rate_hz);
                    assert_eq!(f.frame_outcomes, r.frame_outcomes);
                    check(&f, &r.pcm);
                }
                (Err(a), Err(b)) => assert_eq!(a, b),
                (a, b) => panic!("packet {k}: {:?} vs {:?}", a.is_ok(), b.is_ok()),
            }
        } else {
            assert_eq!(mixed.decode_packet(p).ok(), r.ok(), "packet {k}");
        }
        assert_eq!(mixed.final_range(), reference.final_range());
    }
    (worst, fractional, total)
}

#[test]
fn float_tracks_i16_and_never_disturbs_it_across_the_corpus() {
    for name in [
        "cv01-celt-modes",
        "cv03-silk-nb-modes",
        "cv06-hybrid-swb-modes",
        "cv07-hybrid-fb-modes",
        "cv08-voip-sweep",
        "cv09-audio-sweep",
        "cv10-voip-mono-fec-dtx",
        "cv12-lowdelay-cvbr",
    ] {
        let packets = capture(name);
        for rate in RATES {
            for lossy in [false, true] {
                // The i16 output is the float output's final rounding,
                // through the §4.5 cross-laps and the §4.4 concealment
                // and FEC paths too (checked sample by sample in
                // `compare`).
                let (worst, _, _) = compare(&packets, rate, lossy);
                assert!(worst <= 0.5, "{name} @ {rate} lossy={lossy}: {worst}");
            }
        }
    }
}

#[test]
fn silk_only_float_is_the_exact_i16_conversion() {
    let packets = capture("cv03-silk-nb-modes");
    for rate in RATES {
        let (worst, fractional, total) = compare(&packets, rate, false);
        assert!(total > 0);
        assert_eq!(fractional, 0, "SILK output is integer-native @ {rate}");
        assert_eq!(worst, 0.0, "@ {rate}");
    }
}

#[test]
fn celt_float_keeps_sub_lsb_detail() {
    let packets = capture("cv02-celt-hq");
    for rate in RATES {
        let (worst, fractional, total) = compare(&packets, rate, false);
        assert!(worst <= 0.5, "@ {rate}: {worst}");
        assert!(
            fractional * 2 > total,
            "@ {rate}: only {fractional}/{total} samples carry a fraction"
        );
    }
}

/// The Hybrid fixture that drives the output far past full scale: the
/// float output keeps the overs (beyond ±1.0) where the 16-bit output
/// is clipped, and the soft-clip setting does not touch it.
#[test]
fn loud_float_output_is_not_clipped() {
    let stream: &[u8] = include_bytes!("fixtures/hybrid-fb-mono-28kbps.opus");
    let packets = ogg_packets(stream);
    let decode = |soft: bool| {
        let mut dec = OpusDecoder::new();
        dec.set_soft_clip(soft);
        let mut pcm: Vec<f32> = Vec::new();
        let mut hybrid = 0usize;
        for pk in &packets[2..] {
            let out = dec.decode_packet_f32(pk).expect("decode");
            hybrid += out
                .frame_outcomes
                .iter()
                .filter(|o| o.status == FrameDecodeStatus::HybridDecoded)
                .count();
            pcm.extend_from_slice(&out.pcm);
        }
        assert!(hybrid > 0);
        pcm
    };
    let soft = decode(true);
    let hard = decode(false);
    assert_eq!(soft, hard, "the soft clipper only shapes the 16-bit output");
    let peak = soft.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
    assert!(peak > 1.2, "overs survive in float: peak {peak}");
    assert!(soft.iter().all(|v| v.is_finite()));
}

#[test]
fn into_channels_and_shape() {
    let packets = capture("cv01-celt-modes");
    let mut dec = OpusDecoder::new();
    let out = dec.decode_packet_f32(&packets[0]).unwrap();
    let ch = out.channels;
    let per = out.samples_per_channel();
    assert_eq!(out.pcm.len(), per * usize::from(ch));
    let st = out.clone().into_channels(2);
    assert_eq!(st.channels, 2);
    assert_eq!(st.samples_per_channel(), per);
    let mono = st.into_channels(1);
    assert_eq!(mono.channels, 1);
    assert_eq!(mono.samples_per_channel(), per);
    // A float decode of a malformed packet fails like the i16 one.
    assert!(dec.decode_packet_f32(&[]).is_err());
    let built = DecodedAudioF32::new(vec![0.25, -0.25], 2, 48_000, Vec::new());
    assert_eq!(built.into_channels(1).pcm, vec![0.0]);
}
