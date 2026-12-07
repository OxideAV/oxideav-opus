//! CELT concealment details that follow the RFC 6716 Appendix A
//! listing's floating-point build, held against that decoder (RFC 8251
//! corrections applied).
//!
//! | capture | what it exercises | before |
//! | --- | --- | --- |
//! | `celt-plc-lpc-order` | one lost CELT WB packet in music: the 24th-order LPC fit stops at its 30 dB prediction-gain test, which the listing evaluates in single precision | 73.8 dB / 12 LSB |
//! | `celt-plc-burst` | four lost CELT SWB packets in a row in music (the last before a switch to FB), 8 kHz output: the pitch extension in single precision | 24.2 dB |
//! | `hybrid-to-celt-fill` | a loss-free Hybrid SWB → CELT WB switch without redundancy (the listing conceals the Hybrid frame for the 5 ms transition fill): the fill's CELT layer codes the NEW packet's bands | 55.5 dB / 94 LSB |
//!
//! The remaining differences are the CELT float floor: the listing's
//! synthesis history is itself single precision, ours double, so a
//! prediction gain landing within rounding of the threshold can still
//! pick another order.

use oxideav_opus::{ChannelMapping, OpusDecoder};

/// Payload per capture entry; an empty payload is a lost packet.
fn capture(bits: &[u8]) -> Vec<Vec<u8>> {
    let mut off = 0usize;
    let mut out = Vec::new();
    while off + 8 <= bits.len() {
        let len = u32::from_be_bytes(bits[off..off + 4].try_into().unwrap()) as usize;
        off += 8;
        out.push(bits[off..off + len].to_vec());
        off += len;
    }
    assert_eq!(off, bits.len(), "trailing bytes in the capture");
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

/// Mono decode of a capture as the listing's demo program runs it
/// (fixed output layout, hard clipping, lost packets concealed).
fn decode(bits: &[u8], rate: u32) -> Vec<i16> {
    let mut dec = OpusDecoder::with_output_rate(rate).unwrap();
    dec.set_soft_clip(false);
    dec.set_output_channels(Some(ChannelMapping::Mono));
    let mut pcm = Vec::new();
    for p in capture(bits) {
        let out = if p.is_empty() {
            dec.conceal_loss()
        } else {
            dec.decode_packet(&p).unwrap()
        };
        pcm.extend_from_slice(&out.pcm);
    }
    pcm
}

/// SNR (dB) and max |difference| of `got` against `want`.
fn check(name: &str, want: &[u8], got: &[i16], min_snr: f64, max_diff: i32) {
    let want = pcm_i16(want);
    assert_eq!(want.len(), got.len(), "{name}: output length");
    let (mut sig, mut err, mut max) = (0.0f64, 0.0f64, 0i32);
    for (&w, &g) in want.iter().zip(got) {
        let d = i32::from(w) - i32::from(g);
        max = max.max(d.abs());
        sig += f64::from(w) * f64::from(w);
        err += f64::from(d) * f64::from(d);
    }
    let snr = if err == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (sig / err).log10()
    };
    eprintln!("{name}: max |d| {max}, {snr:.1} dB");
    assert!(
        snr >= min_snr && max <= max_diff,
        "{name}: {snr:.1} dB, max |d| {max}"
    );
}

#[test]
fn lpc_fit_stops_where_the_listing_does() {
    let got = decode(include_bytes!("fixtures/celt-plc-lpc-order.bits"), 16_000);
    // Measured 88.1 dB / 1 LSB.
    check(
        "CELT loss, LPC order",
        include_bytes!("fixtures/celt-plc-lpc-order.expected16.pcm"),
        &got,
        84.0,
        2,
    );
}

#[test]
fn burst_extension_in_single_precision() {
    let got = decode(include_bytes!("fixtures/celt-plc-burst.bits"), 8_000);
    // Measured 39.2 dB / 773 LSB: a four-packet run in music, where
    // the extension's decay and the resynthesis amplify any history
    // difference.
    check(
        "CELT burst loss",
        include_bytes!("fixtures/celt-plc-burst.expected8.pcm"),
        &got,
        35.0,
        1200,
    );
}

#[test]
fn hybrid_to_celt_fill_codes_the_new_bands() {
    let got = decode(include_bytes!("fixtures/hybrid-to-celt-fill.bits"), 48_000);
    // Measured 87.1 dB / 1 LSB.
    check(
        "Hybrid SWB -> CELT fill",
        include_bytes!("fixtures/hybrid-to-celt-fill.expected48.pcm"),
        &got,
        82.0,
        2,
    );
}
