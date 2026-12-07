#![no_main]

//! Coverage-guided fuzz harness for the RFC 6716 §3 packet-framing
//! layer on its own (no SILK / CELT decode underneath), so the corpus
//! concentrates on the §3.2 / Appendix B parsers and the §3.2 composer:
//!
//! * `OpusPacket::parse` (regular framing, R1..R7) and
//!   `parse_self_delimited` (Appendix B) on the raw input;
//! * `split_multistream_packet` (RFC 7845 §3) with a stream count taken
//!   from the first byte;
//! * every accepted parse is re-composed with `compose_packet*` /
//!   `compose_self_delimited` and must reparse to identical frames and
//!   padding;
//! * `pad_packet_to` on the input with a fuzzed (small) target size.
//!
//! Contract: every byte sequence yields `Ok` or `Err`; a panic, an
//! overflow, an out-of-bounds slice, or the composer refusing to
//! re-emit a shape the parser accepted is a bug.

use libfuzzer_sys::fuzz_target;
use oxideav_opus::frames::{MAX_FRAME_BYTES, OpusPacket};
use oxideav_opus::multistream::split_multistream_packet;
use oxideav_opus::packet_compose::pad_packet_to;
use oxideav_opus::{
    compose_packet, compose_packet_code3, compose_self_delimited, parse_self_delimited,
};

fuzz_target!(|data: &[u8]| {
    if let Ok(parsed) = OpusPacket::parse(data) {
        let frames = parsed.frames().to_vec();
        assert!(frames.iter().all(|f| f.len() <= MAX_FRAME_BYTES));
        let framed: usize = frames.iter().map(|f| f.len()).sum();
        assert!(framed + parsed.padding < data.len());
        let re = if parsed.padding > 0 {
            let vbr = frames.iter().any(|f| f.len() != frames[0].len());
            compose_packet_code3(data[0], &frames, vbr, parsed.padding)
        } else {
            compose_packet(data[0], &frames)
        }
        .expect("composer accepts every parsed shape");
        let again = OpusPacket::parse(&re).expect("recomposed packet parses");
        assert_eq!(again.frames(), parsed.frames());
        assert_eq!(again.padding, parsed.padding);
    }

    if let Ok(sd) = parse_self_delimited(data) {
        assert!(sd.consumed >= 2 && sd.consumed <= data.len());
        let frames = sd.packet.frames().to_vec();
        let code3 = data[0] & 3 == 3;
        let vbr = code3 && (data[1] & 0x80 != 0);
        let padding = if code3 { sd.packet.padding } else { 0 };
        let re = compose_self_delimited(data[0], &frames, vbr, padding)
            .expect("composer accepts every parsed self-delimited shape");
        let again = parse_self_delimited(&re).expect("recomposed sd parses");
        assert_eq!(again.consumed, re.len());
        assert_eq!(again.packet.frames(), sd.packet.frames());
    }

    if let Some((&n, rest)) = data.split_first() {
        if let Ok(streams) = split_multistream_packet(rest, n) {
            assert_eq!(streams.len(), usize::from(n));
        }
        // Target sizes stay small so the harness never allocates much.
        let target = usize::from(n) * 8;
        if let Ok(padded) = pad_packet_to(rest, target) {
            assert_eq!(padded.len(), target);
            let p = OpusPacket::parse(&padded).expect("padded packet parses");
            assert_eq!(p.frame_count(), 1);
            assert_eq!(p.frames()[0], &rest[1..]);
        }
    }
});
