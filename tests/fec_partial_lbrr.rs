//! In-band FEC decoding of carriers whose redundancy covers only part
//! of the lost packet, held against the RFC 6716 Appendix A decoder
//! (RFC 8251 corrections applied) run with `-inbandfec`.
//!
//! That decoder recovers a loss by decoding the packet after it (the
//! carrier) with its FEC flag set. Every Opus frame of the carrier
//! becomes one recovered frame, and inside a 40 / 60 ms SILK frame each
//! 20 ms interval is decoded from its LBRR frame when its LBRR flag is
//! set and concealed in place otherwise; the LBRR frames continue the
//! channel's own gain clamp and LSF interpolation bases.
//!
//! | capture | carriers | before |
//! | --- | --- | --- |
//! | `fec-lbrr-partial-mono` | SILK MB 60 ms mono, LBRR flags `010`, `100`, `011` | 3.3 dB: only the LBRR intervals were output, at the head of the frame |
//! | `fec-lbrr-partial-stereo` | SILK WB 60 ms stereo, mid LBRR flags `001` on both carriers (the second with a side LBRR frame too) | 3.0 dB |
//! | `fec-silk40-stereo-no-lbrr` | SILK MB 40 ms stereo without LBRR, lost after a mid-only interval | 29.8 dB: the FEC decode records each interval's mid-only flag as clear, so the side channel conceals from the second interval on; it stayed muted |
//! | `fec-hybrid-two-frame-carrier` | Hybrid SWB, two 20 ms frames per packet, LBRR in the second frame (twice) or the first | 20 ms of a 40 ms loss recovered (the output fell out of step) |
//!
//! All of them are now bit-exact at the rates below (the CELT layer of
//! the Hybrid capture lies above 8 kHz).

use oxideav_opus::{ChannelMapping, FecDecodeStatus, OpusDecoder};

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

/// The `opus_demo -inbandfec` decode loop (fixed output layout, hard
/// clipping): one packet of delay; a lost packet is recovered from the
/// next packet's LBRR data, or concealed. Returns the whole output and
/// the FEC statuses.
fn decode_fec(bits: &[u8], rate: u32, channels: u8) -> (Vec<i16>, Vec<FecDecodeStatus>) {
    let mut dec = OpusDecoder::with_output_rate(rate).unwrap();
    dec.set_soft_clip(false);
    dec.set_output_channels(Some(if channels == 2 {
        ChannelMapping::Stereo
    } else {
        ChannelMapping::Mono
    }));
    let packets = capture(bits);
    let mut pcm = Vec::new();
    let mut statuses = Vec::new();
    for i in 1..packets.len() {
        let (prev, cur) = (&packets[i - 1], &packets[i]);
        if !prev.is_empty() {
            pcm.extend_from_slice(&dec.decode_packet(prev).unwrap().pcm);
        } else {
            let rec = (!cur.is_empty()).then(|| dec.decode_packet_fec(cur).unwrap());
            if let Some(r) = &rec {
                statuses.push(r.status);
            }
            match rec {
                Some(r) if r.status == FecDecodeStatus::Recovered => pcm.extend_from_slice(&r.pcm),
                _ => pcm.extend_from_slice(&dec.conceal_loss().pcm),
            }
        }
    }
    (pcm, statuses)
}

fn assert_exact(name: &str, want: &[u8], got: &[i16]) {
    let want = pcm_i16(want);
    assert_eq!(want.len(), got.len(), "{name}: output length");
    let diff = want.iter().zip(got).filter(|(w, g)| w != g).count();
    assert_eq!(diff, 0, "{name}: {diff} samples differ");
}

#[test]
fn partial_lbrr_mono_60ms() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-lbrr-partial-mono.bits"),
        8_000,
        1,
    );
    assert_eq!(st, [FecDecodeStatus::Recovered; 3]);
    assert_exact(
        "SILK MB 60 ms mono, partial LBRR",
        include_bytes!("fixtures/fec-lbrr-partial-mono.expected8.pcm"),
        &got,
    );
}

#[test]
fn partial_lbrr_stereo_60ms() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-lbrr-partial-stereo.bits"),
        8_000,
        2,
    );
    assert_eq!(st, [FecDecodeStatus::Recovered; 2]);
    assert_exact(
        "SILK WB 60 ms stereo, partial LBRR",
        include_bytes!("fixtures/fec-lbrr-partial-stereo.expected8.pcm"),
        &got,
    );
}

#[test]
fn stereo_40ms_carrier_without_lbrr_conceals_the_side_after_mid_only() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-silk40-stereo-no-lbrr.bits"),
        8_000,
        2,
    );
    assert_eq!(st, [FecDecodeStatus::NoLbrr]);
    assert_exact(
        "SILK MB 40 ms stereo, no LBRR",
        include_bytes!("fixtures/fec-silk40-stereo-no-lbrr.expected8.pcm"),
        &got,
    );
}

#[test]
fn two_frame_hybrid_carrier_recovers_both_frames() {
    let bits = include_bytes!("fixtures/fec-hybrid-two-frame-carrier.bits");
    let (got, st) = decode_fec(bits, 16_000, 1);
    assert_eq!(st, [FecDecodeStatus::Recovered; 3]);
    assert_exact(
        "Hybrid 2 x 20 ms, LBRR in one frame",
        include_bytes!("fixtures/fec-hybrid-two-frame-carrier.expected16.pcm"),
        &got,
    );

    // The recovery spans the whole 40 ms packet at every rate.
    let packets = capture(bits);
    let lost = packets.iter().position(Vec::is_empty).unwrap();
    let mut dec = OpusDecoder::new();
    for p in &packets[..lost] {
        dec.decode_packet(p).unwrap();
    }
    let rec = dec.decode_packet_fec(&packets[lost + 1]).unwrap();
    assert_eq!(rec.status, FecDecodeStatus::Recovered);
    assert_eq!(rec.pcm.len(), 2 * 960);
}
