//! Top-level decoder MUSTs not pinned elsewhere (RFC 6716 §3.1 / §4.2.9
//! / §4.5.2):
//!
//! * every packet, in every mode, yields exactly its §3.1 Table 2
//!   duration at each §4.2.9 output rate (8 / 12 / 16 / 24 / 48 kHz),
//!   with the TOC's channel count;
//! * `reset()` is the §4.5.2 decoder reset: whatever was decoded
//!   before, the following decode equals a fresh decoder's, bit for
//!   bit, and the configured rate / soft clip / phase-inversion
//!   settings stay;
//! * a stream that switches between mono and stereo packets mid-stream
//!   (every mode) decodes every packet at its own channel count.

use oxideav_opus::{OpusDecoder, OpusFrameRouting, OpusPacket};
use std::path::PathBuf;

const RATES: [u32; 5] = [48_000, 24_000, 16_000, 12_000, 8_000];
const VECTORS: [&str; 12] = [
    "cv01-celt-modes",
    "cv02-celt-hq",
    "cv03-silk-nb-modes",
    "cv04-silk-mb-modes",
    "cv05-silk-wb-modes",
    "cv06-hybrid-swb-modes",
    "cv07-hybrid-fb-modes",
    "cv08-voip-sweep",
    "cv09-audio-sweep",
    "cv10-voip-mono-fec-dtx",
    "cv11-audio-cbr-lowrate",
    "cv12-lowdelay-cvbr",
];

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

#[test]
fn every_packet_yields_its_duration_at_every_rate() {
    for name in VECTORS {
        let packets = capture(name);
        for rate in RATES {
            let mut dec = OpusDecoder::with_output_rate(rate).unwrap();
            for (k, p) in packets.iter().enumerate() {
                let parsed = OpusPacket::parse(p).expect("parse");
                let routing = OpusFrameRouting::from_toc(parsed.toc);
                let tenths = u64::from(routing.frame_size_tenths_ms) * parsed.frames().len() as u64;
                let want = (tenths * u64::from(rate) / 10_000) as usize;
                let out = dec.decode_packet(p).expect("decode");
                assert_eq!(out.sample_rate_hz, rate);
                assert_eq!(out.channels, routing.channel_count(), "{name} #{k}");
                assert_eq!(out.samples_per_channel(), want, "{name} #{k} @ {rate}");
                assert_eq!(out.pcm.len(), want * usize::from(out.channels));
                assert_eq!(out.frame_outcomes.len(), parsed.frames().len());
            }
        }
    }
}

#[test]
fn reset_equals_a_fresh_decoder() {
    let warm = capture("cv09-audio-sweep");
    for name in [
        "cv01-celt-modes",
        "cv05-silk-wb-modes",
        "cv07-hybrid-fb-modes",
    ] {
        let packets = capture(name);
        for rate in RATES {
            let mut used = OpusDecoder::with_output_rate(rate).unwrap();
            used.set_soft_clip(false);
            used.set_phase_inversion_disabled(true);
            for p in warm.iter().take(warm.len() / 2) {
                used.decode_packet(p).expect("warm-up");
            }
            used.conceal_loss();
            used.reset();
            assert_eq!(used.output_rate_hz(), rate);
            assert!(!used.soft_clip());
            assert!(used.phase_inversion_disabled());
            assert_eq!(used.final_range(), 0);

            let mut fresh = OpusDecoder::with_output_rate(rate).unwrap();
            fresh.set_soft_clip(false);
            fresh.set_phase_inversion_disabled(true);
            for (k, p) in packets.iter().enumerate() {
                let a = used.decode_packet(p).expect("decode");
                let b = fresh.decode_packet(p).expect("decode");
                assert_eq!(a, b, "{name} #{k} @ {rate}");
            }
        }
    }
}

/// Interleave mono and stereo packets of the same mode: every packet
/// decodes at its own channel count with no error, and the decoder
/// stays deterministic (a second decoder fed the same sequence agrees).
#[test]
fn mono_stereo_switching_mid_stream() {
    for name in [
        "cv01-celt-modes",
        "cv06-hybrid-swb-modes",
        "cv08-voip-sweep",
    ] {
        let packets = capture(name);
        let (mono, stereo): (Vec<_>, Vec<_>) = packets.iter().partition(|p| p[0] & 0x04 == 0);
        if mono.is_empty() || stereo.is_empty() {
            continue;
        }
        let mixed: Vec<&Vec<u8>> = mono
            .iter()
            .zip(stereo.iter())
            .flat_map(|(a, b)| [*a, *b])
            .collect();
        for rate in [48_000, 16_000] {
            let mut a = OpusDecoder::with_output_rate(rate).unwrap();
            let mut b = OpusDecoder::with_output_rate(rate).unwrap();
            for p in &mixed {
                let want = OpusFrameRouting::from_toc(OpusPacket::parse(p).unwrap().toc);
                let x = a.decode_packet(p).expect("decode");
                assert_eq!(x.channels, want.channel_count());
                assert_eq!(x, b.decode_packet(p).expect("decode"));
            }
        }
    }
}
