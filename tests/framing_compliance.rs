//! RFC 6716 §3 / Appendix B, RFC 8251 §4 and RFC 7845 §4.1
//! packet-framing compliance gates that complement
//! `tests/malformed_input.rs` (which owns the basic R1..R7 cases):
//!
//! * R2 for the implicit lengths of code 2 (second frame) and code 3
//!   (CBR per-frame size, VBR last frame);
//! * R6/R7 `P <= N - 2` boundaries, including 255-continued chains,
//!   and VBR length sequences that would overlap the padding tail;
//! * the §3.2.5 worked padding examples (255 / 256 added bytes), the
//!   decoder accepting non-zero padding bytes, and the encoder
//!   emitting zero padding bytes;
//! * RFC 8251 §4: arbitrarily long padding chains are rejected
//!   without accumulator overflow;
//! * Appendix B: every per-code overrun is rejected, R5 is enforced
//!   for all 32 configs, and Appendix-B lengths are exact;
//! * the composer refuses every invalid input (incl. unrepresentable
//!   padding) and every accepted shape reparses identically;
//! * property sweeps: random byte strings either fail or parse into
//!   frames that account for every byte of the packet.
//!
//! Sources: RFC 6716 §3.1-§3.4 + Appendix B, RFC 8251 §4, RFC 7845
//! §4.1 only.

use oxideav_opus::frames::{MAX_FRAME_BYTES, OpusPacket};
use oxideav_opus::packet_compose::pad_packet_to;
use oxideav_opus::toc::OpusTocByte;
use oxideav_opus::{
    Error, compose_packet, compose_packet_code3, compose_self_delimited, parse_self_delimited,
};

/// Config 16 (CELT NB 2.5 ms) TOC with frame-count code `c` — the
/// frame size allowing the full M = 48 under R5.
fn toc25(c: u8) -> u8 {
    (16 << 3) | c
}

/// Config 1 (SILK NB 20 ms) TOC with frame-count code `c`.
fn toc20(c: u8) -> u8 {
    (1 << 3) | c
}

// ---------------------------------------------------------------- R2

#[test]
fn r2_code2_second_frame_implicit_length_capped() {
    // N1 = 0, second frame takes the rest: 1275 OK, 1276 rejected.
    let mut p = vec![toc20(2), 0];
    p.resize(2 + MAX_FRAME_BYTES, 0);
    let parsed = OpusPacket::parse(&p).expect("1275-byte second frame");
    assert_eq!(parsed.frames()[1].len(), MAX_FRAME_BYTES);
    p.push(0);
    assert_eq!(OpusPacket::parse(&p), Err(Error::MalformedPacket));
}

#[test]
fn r2_code3_cbr_per_frame_implicit_length_capped() {
    // M = 2 CBR: R = 2550 -> 1275 each OK; R = 2552 -> 1276 rejected.
    let mut p = vec![toc20(3), 2];
    p.resize(2 + 2 * MAX_FRAME_BYTES, 0);
    assert!(OpusPacket::parse(&p).is_ok());
    p.resize(2 + 2 * (MAX_FRAME_BYTES + 1), 0);
    assert_eq!(OpusPacket::parse(&p), Err(Error::MalformedPacket));
}

#[test]
fn r2_code3_vbr_last_frame_implicit_length_capped() {
    // M = 2 VBR, N1 = 1: last frame 1275 OK, 1276 rejected.
    let mut p = vec![toc20(3), 0x80 | 2, 1, 0xAA];
    p.resize(4 + MAX_FRAME_BYTES, 0);
    let parsed = OpusPacket::parse(&p).expect("1275-byte last frame");
    assert_eq!(parsed.frames()[1].len(), MAX_FRAME_BYTES);
    p.push(0);
    assert_eq!(OpusPacket::parse(&p), Err(Error::MalformedPacket));
}

// ------------------------------------------------------------- R6/R7

#[test]
fn r6_padding_exactly_n_minus_2_accepted_and_one_more_rejected() {
    // N = 3: TOC, fc (p=1, M=1), padding length 0. P = 1 = N - 2.
    let p = [toc20(3), 0x41, 0];
    let parsed = OpusPacket::parse(&p).expect("P = N-2");
    assert_eq!(parsed.frame_count(), 1);
    assert!(parsed.frames()[0].is_empty());
    assert_eq!(parsed.padding, 0);

    // N = 7: padding length 4 + 4 padding bytes. P = 5 = N - 2.
    let p = [toc20(3), 0x41, 4, 9, 9, 9, 9];
    let parsed = OpusPacket::parse(&p).expect("P = N-2 with tail");
    assert!(parsed.frames()[0].is_empty());
    assert_eq!(parsed.padding, 4);

    // Padding length 5 with only 4 bytes after it: P = N - 1.
    let p = [toc20(3), 0x41, 5, 9, 9, 9, 9];
    assert_eq!(OpusPacket::parse(&p), Err(Error::MalformedPacket));
}

#[test]
fn r6_255_chain_boundaries() {
    // [255, 0] = 254 padding bytes, 2 header bytes: P = 256.
    let mut p = vec![toc20(3), 0x41, 255, 0];
    p.resize(4 + 254, 0);
    let parsed = OpusPacket::parse(&p).expect("P = N-2 via 255 chain");
    assert_eq!(parsed.padding, 254);
    assert!(parsed.frames()[0].is_empty());
    // One byte short of the 254 claimed padding bytes.
    p.pop();
    assert_eq!(OpusPacket::parse(&p), Err(Error::MalformedPacket));
    // A continuation byte that lands inside the claimed tail: the
    // chain [255] claims 254 bytes, but only 254 bytes follow it
    // (including the would-be next chain byte), so P = N - 1.
    let mut p = vec![toc20(3), 0x41, 255];
    p.resize(3 + 254, 0);
    assert_eq!(OpusPacket::parse(&p), Err(Error::MalformedPacket));
}

#[test]
fn rfc_3_2_5_padding_examples_add_255_and_256_bytes() {
    let frame = [0x5Au8; 10];
    let base = compose_packet(toc20(3), &[&frame]).unwrap();
    // "to add 255 bytes ... a single byte ... 254, and append 254
    // padding bytes".
    let p255 = compose_packet_code3(toc20(3), &[&frame], false, 254).unwrap();
    assert_eq!(p255.len(), base.len() + 255);
    assert_eq!(&p255[1..3], &[0x41, 254]);
    // "To add 256 bytes ... two bytes ... 255 and 0, respectively, and
    // append 254 padding bytes".
    let p256 = pad_packet_to(&[toc20(0), 0x5A, 0x5A], 4 + 256).unwrap();
    assert_eq!(&p256[1..4], &[0x41, 255, 0]);
    assert_eq!(OpusPacket::parse(&p256).unwrap().padding, 254);
    // Hand-built 256-added form of `base`.
    let mut hand = vec![toc20(3), 0x41, 255, 0];
    hand.extend_from_slice(&frame);
    hand.resize(hand.len() + 254, 0);
    assert_eq!(hand.len(), base.len() + 256);
    let parsed = OpusPacket::parse(&hand).unwrap();
    assert_eq!(parsed.frames(), &[&frame[..]]);
    assert_eq!(parsed.padding, 254);
}

#[test]
fn padding_bytes_any_value_accepted_encoder_writes_zero() {
    // "The decoder MUST accept any value for the padding bytes".
    let p = [toc20(3), 0x41, 3, 0xAB, 0xFF, 0x01, 0x80];
    let parsed = OpusPacket::parse(&p).expect("non-zero padding");
    assert_eq!(parsed.frames()[0], &[0xAB]);
    assert_eq!(parsed.padding, 3);
    // "MUST be set to zero by the encoder".
    let out = compose_packet_code3(toc20(3), &[&[1, 2, 3]], true, 600).unwrap();
    assert!(out[out.len() - 600..].iter().all(|&b| b == 0));
    let out = compose_self_delimited(toc20(3), &[&[1, 2, 3]], false, 300).unwrap();
    assert!(out[out.len() - 300..].iter().all(|&b| b == 0));
    let out = pad_packet_to(&[toc20(0), 7, 7], 900).unwrap();
    let parsed = OpusPacket::parse(&out).unwrap();
    assert!(out[out.len() - parsed.padding..].iter().all(|&b| b == 0));
}

#[test]
fn r7_vbr_lengths_may_not_overlap_padding() {
    // M = 2 VBR + padding 2: header TOC, fc, pad-len, N1 (3 bytes) then
    // 3 + last + 2 padding. Total body after N1 = 5 -> last frame 0.
    let p = [toc20(3), 0xC2, 2, 3, 1, 2, 3, 0, 0];
    let parsed = OpusPacket::parse(&p).expect("exact fit");
    assert_eq!(parsed.frames()[0], &[1, 2, 3]);
    assert!(parsed.frames()[1].is_empty());
    // N1 = 4 now runs into the padding tail.
    let p = [toc20(3), 0xC2, 2, 4, 1, 2, 3, 0, 0];
    assert_eq!(OpusPacket::parse(&p), Err(Error::MalformedPacket));
    // The 2-byte N1 sequence itself lies inside the padding tail.
    let p = [toc20(3), 0xC2, 2, 252, 0];
    assert_eq!(OpusPacket::parse(&p), Err(Error::MalformedPacket));
}

// --------------------------------------------------------- RFC 8251 §4

#[test]
fn rfc8251_long_padding_chain_rejected_without_overflow() {
    // 1 MiB of 255 continuation bytes: claims ~254 MiB of padding.
    let mut p = vec![toc20(3), 0x41];
    p.resize(2 + (1 << 20), 255);
    assert_eq!(OpusPacket::parse(&p), Err(Error::MalformedPacket));
    assert_eq!(parse_self_delimited(&p), Err(Error::MalformedPacket));
    // And a terminated chain whose claim is one byte too many.
    p.push(0);
    assert_eq!(OpusPacket::parse(&p), Err(Error::MalformedPacket));
}

// --------------------------------------------------------- Appendix B

#[test]
fn self_delimited_r5_for_every_config() {
    for config in 0u8..32 {
        let toc = (config << 3) | 3;
        let max = (1200 / OpusTocByte::from_byte(toc).frame_size_tenths_ms) as u8;
        // CBR, shared Appendix-B length 0: [TOC, fc, 0].
        assert!(parse_self_delimited(&[toc, 0, 0]).is_err(), "M=0");
        for m in 1u8..=63 {
            let bytes = [toc, m, 0];
            let r = parse_self_delimited(&bytes);
            if m <= max {
                let r = r.unwrap_or_else(|e| panic!("config {config} M={m}: {e}"));
                assert_eq!(r.consumed, 3);
                assert_eq!(r.packet.frame_count(), m as usize);
            } else {
                assert!(r.is_err(), "config {config} M={m} exceeds 120 ms");
            }
        }
    }
}

#[test]
fn self_delimited_overruns_rejected_per_code() {
    // Code 1: N1 = 2 needs 4 bytes of frame data.
    assert!(parse_self_delimited(&[toc20(1), 2, 1, 2, 3]).is_err());
    assert_eq!(
        parse_self_delimited(&[toc20(1), 2, 1, 2, 3, 4])
            .unwrap()
            .consumed,
        6
    );
    // Code 2: missing N2, then N2 overrun.
    assert!(parse_self_delimited(&[toc20(2), 1]).is_err());
    assert!(parse_self_delimited(&[toc20(2), 1, 253]).is_err());
    assert!(parse_self_delimited(&[toc20(2), 1, 2, 9, 8]).is_err());
    assert_eq!(
        parse_self_delimited(&[toc20(2), 1, 2, 9, 8, 7])
            .unwrap()
            .consumed,
        6
    );
    // Code 3 CBR: M frames of the shared length must all fit.
    assert!(parse_self_delimited(&[toc20(3), 3, 1, 1, 2]).is_err());
    // Code 3 VBR: missing last (Appendix-B) length; last frame overrun.
    assert!(parse_self_delimited(&[toc20(3), 0x82, 1]).is_err());
    assert!(parse_self_delimited(&[toc20(3), 0x82, 1, 2, 9, 8]).is_err());
    assert_eq!(
        parse_self_delimited(&[toc20(3), 0x82, 1, 2, 9, 8, 7, 0xEE])
            .unwrap()
            .consumed,
        7
    );
    // Padding chain must fit in the buffer, and the padding tail too.
    assert!(parse_self_delimited(&[toc20(3), 0x41, 5, 0, 0, 0]).is_err());
    assert!(parse_self_delimited(&[toc20(3), 0x41, 255, 0, 0]).is_err());
}

// ----------------------------------------------------------- composer

#[test]
fn composer_rejects_unrepresentable_padding_instead_of_aborting() {
    let f: &[u8] = &[1, 2];
    for padding in [usize::MAX, usize::MAX / 2, isize::MAX as usize] {
        assert!(compose_packet_code3(toc20(3), &[f], false, padding).is_err());
        assert!(compose_self_delimited(toc20(3), &[f], true, padding).is_err());
    }
    assert!(pad_packet_to(&[toc20(0), 1], usize::MAX).is_err());
}

#[test]
fn composer_rejects_oversize_frames_for_every_code() {
    let big = vec![0u8; MAX_FRAME_BYTES + 1];
    let ok = vec![0u8; MAX_FRAME_BYTES];
    assert!(compose_packet(toc20(0), &[&ok]).is_ok());
    assert!(compose_packet(toc20(1), &[&big, &big]).is_err());
    assert!(compose_packet(toc20(2), &[&ok, &big]).is_err());
    assert!(compose_packet(toc20(2), &[&big, &ok]).is_err());
    assert!(compose_packet(toc20(3), &[&ok, &big]).is_err());
    assert!(compose_packet_code3(toc20(3), &[&big], false, 0).is_err());
    for c in 0..4u8 {
        let frames: Vec<&[u8]> = if c == 0 { vec![&big] } else { vec![&big, &big] };
        assert!(compose_self_delimited(toc20(c), &frames, false, 0).is_err());
    }
    assert!(pad_packet_to(&[[toc20(0)].as_slice(), &big].concat(), 2000).is_err());
}

#[test]
fn composer_wrong_code_and_frame_counts_rejected() {
    let f: &[u8] = &[1];
    // R5 at 2.5 ms: 48 OK, 49 not.
    let many: Vec<&[u8]> = vec![f; 49];
    assert!(compose_packet(toc25(3), &many[..48]).is_ok());
    assert!(compose_packet(toc25(3), &many).is_err());
    assert!(compose_self_delimited(toc25(3), &many, true, 0).is_err());
    // Code 2 with 1 or 3 frames, code 3 with 0 frames.
    assert!(compose_packet(toc20(2), &[f]).is_err());
    assert!(compose_packet(toc20(2), &[f, f, f]).is_err());
    assert!(compose_packet_code3(toc20(3), &[], true, 0).is_err());
    assert!(compose_self_delimited(toc20(3), &[], false, 0).is_err());
    // compose_packet_code3 with a non-code-3 TOC.
    for c in 0..3u8 {
        assert!(compose_packet_code3(toc20(c), &[f, f], true, 0).is_err());
    }
    // pad_packet_to: empty, non-code-0, and below-minimum targets.
    assert!(pad_packet_to(&[], 10).is_err());
    assert!(pad_packet_to(&[toc20(1), 1, 1], 10).is_err());
    assert!(pad_packet_to(&[toc20(0), 1], 2).is_err());
}

#[test]
fn pad_packet_to_accepts_toc_only_dtx_packet() {
    // R1 allows a 1-byte packet: a code-0 zero-length (DTX / lost)
    // frame. Padding it keeps the single empty frame.
    for target in 2..700usize {
        let out = pad_packet_to(&[toc20(0)], target)
            .unwrap_or_else(|e| panic!("pad TOC-only to {target}: {e:?}"));
        assert_eq!(out.len(), target);
        let parsed = OpusPacket::parse(&out).unwrap();
        assert_eq!(parsed.frame_count(), 1);
        assert!(parsed.frames()[0].is_empty());
        assert_eq!(parsed.toc.config, 1);
    }
}

// ----------------------------------------------------- property sweeps

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
}

/// Byte-accounting identity for a regular packet: TOC + framing
/// header + frames + padding == N, frames are disjoint, in order, and
/// inside the packet; and re-composing the frames yields a packet
/// that reparses to the same frames.
fn check_regular(p: &[u8], parsed: &OpusPacket<'_>) {
    let base = p.as_ptr() as usize;
    let mut prev_end = 1usize;
    for f in parsed.frames() {
        assert!(f.len() <= MAX_FRAME_BYTES);
        let start = f.as_ptr() as usize - base;
        assert!(start >= prev_end || f.is_empty());
        prev_end = start + f.len();
        assert!(prev_end <= p.len());
    }
    // Last frame ends exactly where the padding tail begins.
    assert_eq!(prev_end + parsed.padding, p.len());
    let toc = OpusTocByte::from_byte(p[0]);
    let m = parsed.frame_count();
    assert!(m >= 1 && m as u32 * u32::from(toc.frame_size_tenths_ms) <= 1200);
    let frames = parsed.frames().to_vec();
    let re = if parsed.padding > 0 {
        let vbr = frames.iter().any(|f| f.len() != frames[0].len());
        compose_packet_code3(p[0], &frames, vbr, parsed.padding)
    } else {
        compose_packet(p[0], &frames)
    }
    .expect("recompose a valid parse");
    let reparsed = OpusPacket::parse(&re).unwrap();
    assert_eq!(reparsed.frames(), parsed.frames());
    assert_eq!(reparsed.padding, parsed.padding);
}

#[test]
fn random_packets_parse_or_reject_consistently() {
    let mut rng = Lcg(0xF4A3_1A6E);
    let mut accepted = [0usize; 2];
    for _ in 0..200_000 {
        let len = 1 + (rng.next() % 40) as usize;
        let mut p: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        // Bias the code-3 header towards small, legal counts.
        if p[0] & 3 == 3 && len > 1 && rng.next().is_multiple_of(2) {
            p[1] = (p[1] & 0xC0) | (1 + (rng.next() % 4) as u8);
        }
        if let Ok(parsed) = OpusPacket::parse(&p) {
            accepted[0] += 1;
            check_regular(&p, &parsed);
        }
        if let Ok(sd) = parse_self_delimited(&p) {
            accepted[1] += 1;
            assert!(sd.consumed >= 2 && sd.consumed <= p.len());
            let frames = sd.packet.frames().to_vec();
            let vbr = frames.iter().any(|f| f.len() != frames[0].len());
            let (vbr, pad) = if p[0] & 3 == 3 {
                (vbr || p[1] & 0x80 != 0, sd.packet.padding)
            } else {
                (false, 0)
            };
            let re = compose_self_delimited(p[0], &frames, vbr, pad).unwrap();
            let reparsed = parse_self_delimited(&re).unwrap();
            assert_eq!(reparsed.consumed, re.len());
            assert_eq!(reparsed.packet.frames(), sd.packet.frames());
            // Exact re-encoding (headers + frames; the padding tail may
            // hold any value) when the original padding chain was
            // minimal (same byte count as consumed).
            if re.len() == sd.consumed {
                let body = re.len() - pad;
                assert_eq!(&re[..body], &p[..body]);
                assert!(re[body..].iter().all(|&b| b == 0));
            }
        }
    }
    // The sweep must actually exercise the accept paths.
    assert!(accepted[0] > 10_000 && accepted[1] > 1_000, "{accepted:?}");
}
