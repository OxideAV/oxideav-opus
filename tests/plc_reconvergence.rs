//! §4.4 packet-loss gates against the reference listing decoder, at
//! 48 kHz and on the reduced-rate timeline.
//!
//! The `loss-*.bits` captures are reference-encoder streams with one
//! or two packets replaced by zero-length entries (the demo capture
//! format's "lost packet" convention, which the reference decoder
//! conceals with its own PLC). Concealment is non-normative, but the
//! decoder's SILK, CELT and Hybrid concealment follow the listing's,
//! so the WHOLE stream — the pre-loss region, the concealed frames and
//! the re-convergence after the hole (the §4.2.7.9 LTP and §4.3.7
//! overlap state pulled back by the coded stream) — must match the
//! reference decode bit for bit, at every output rate. The decodes run
//! with hard clipping, as the reference program does.
//! (`celt_loss_concealment.rs` gates the concealed frames themselves.)

use oxideav_opus::OpusDecoder;

fn capture_packets(bits: &[u8]) -> Vec<Vec<u8>> {
    let mut off = 0usize;
    let mut out = Vec::new();
    while off + 8 <= bits.len() {
        let len = u32::from_be_bytes(bits[off..off + 4].try_into().unwrap()) as usize;
        off += 8;
        out.push(bits[off..off + len].to_vec());
        off += len;
    }
    out
}

fn pcm_i16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect()
}

/// Decode a loss capture at `rate` (a zero-length entry is a LOST
/// packet — no bytes on the wire, not even a TOC — and the §4.4
/// `conceal_loss` entry point stands in, exactly as the reference
/// decoder conceals it) and require the reference decode bit for bit.
fn gate(name: &str, bits: &[u8], expected: &[u8], rate: u32) {
    let packets = capture_packets(bits);
    let mut dec = OpusDecoder::with_output_rate(rate).expect("rate");
    dec.set_soft_clip(false);
    let mut pcm: Vec<i16> = Vec::new();
    let mut lost = 0usize;
    for p in &packets {
        let out = if p.is_empty() {
            lost += 1;
            dec.conceal_loss()
        } else {
            dec.decode_packet(p).expect("decode")
        };
        assert_eq!(out.sample_rate_hz, rate);
        pcm.extend_from_slice(&out.pcm);
    }
    assert!(lost > 0, "{name}: the capture must lose packets");
    let want = pcm_i16(expected);
    assert_eq!(
        pcm.len(),
        want.len(),
        "{name}: sample accounting at {rate} Hz"
    );
    let f = rate as usize / 50; // 20 ms frames
    if let Some(i) = pcm.iter().zip(&want).position(|(a, b)| a != b) {
        panic!(
            "{name} @ {rate} Hz: first difference in packet {} (sample {i})",
            i / f
        );
    }
}

#[test]
fn silk_loss_matches_the_reference_at_48k_and_16k() {
    let bits = include_bytes!("fixtures/loss-silkwb.bits");
    gate(
        "loss-silkwb",
        bits,
        include_bytes!("fixtures/loss-silkwb.expected48000.pcm"),
        48_000,
    );
    gate(
        "loss-silkwb",
        bits,
        include_bytes!("fixtures/loss-silkwb.expected16000.pcm"),
        16_000,
    );
}

#[test]
fn celt_loss_matches_the_reference_on_the_reduced_timeline() {
    gate(
        "loss-celt",
        include_bytes!("fixtures/loss-celt.bits"),
        include_bytes!("fixtures/loss-celt.expected16000.pcm"),
        16_000,
    );
}

#[test]
fn hybrid_loss_matches_the_reference_on_the_reduced_timeline() {
    gate(
        "loss-hybrid",
        include_bytes!("fixtures/loss-hybrid.bits"),
        include_bytes!("fixtures/loss-hybrid.expected16000.pcm"),
        16_000,
    );
}
