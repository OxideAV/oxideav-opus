//! RFC 8251 §10: a decoder MAY skip the CELT intensity-stereo 180°
//! phase shift ([`OpusDecoder::set_phase_inversion_disabled`]), which
//! keeps intensity-coded bands from cancelling in a mono downmix.
//!
//! * default (inversion applied) is unchanged;
//! * with inversion disabled, the range coder still reads every symbol
//!   (identical §6 final range per packet), mono packets decode
//!   identically, and stereo packets whose intensity bands carried an
//!   inversion flag come out more in phase (more mono-downmix energy);
//! * the setting survives `reset()` and reaches every multistream
//!   stream.

use oxideav_opus::{MultistreamDecoder, OpusDecoder, OpusHead};
use std::path::PathBuf;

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

fn downmix_energy(pcm: &[i16]) -> f64 {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .map(|p| (f64::from(p[0]) + f64::from(p[1])).powi(2))
        .sum()
}

#[test]
fn disabled_inversion_keeps_bands_in_phase() {
    let mut changed_packets = 0usize;
    let (mut e_inv, mut e_flat) = (0.0f64, 0.0f64);
    for name in [
        "cv01-celt-modes",
        "cv02-celt-hq",
        "cv09-audio-sweep",
        "cv11-audio-cbr-lowrate",
        "cv12-lowdelay-cvbr",
    ] {
        let mut normal = OpusDecoder::new();
        let mut flat = OpusDecoder::new();
        assert!(!normal.phase_inversion_disabled());
        flat.set_phase_inversion_disabled(true);
        assert!(flat.phase_inversion_disabled());
        for (k, p) in capture(name).iter().enumerate() {
            let a = normal.decode_packet(p).expect("decode");
            let b = flat.decode_packet(p).expect("decode");
            assert_eq!(normal.final_range(), flat.final_range(), "{name} #{k}");
            assert_eq!(a.channels, b.channels);
            if a.channels == 1 {
                assert_eq!(a.pcm, b.pcm, "{name} #{k}: mono is unaffected");
            } else if a.pcm != b.pcm {
                changed_packets += 1;
                e_inv += downmix_energy(&a.pcm);
                e_flat += downmix_energy(&b.pcm);
            }
        }
    }
    assert!(changed_packets > 0, "the corpus must exercise an inversion");
    assert!(
        e_flat > e_inv,
        "in-phase bands survive the mono downmix: {e_flat:.3e} vs {e_inv:.3e}"
    );
}

#[test]
fn setting_survives_reset_and_reaches_multistream() {
    let mut dec = OpusDecoder::with_output_rate(16_000).unwrap();
    dec.set_phase_inversion_disabled(true);
    dec.reset();
    assert!(dec.phase_inversion_disabled());
    assert_eq!(dec.output_rate_hz(), 16_000);

    // A one-stream stereo multistream decoder behaves like the plain one.
    let packets = capture("cv02-celt-hq");
    let head = OpusHead::parse(&[
        b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', 1, 2, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0,
    ])
    .expect("head");
    let mut ms = MultistreamDecoder::from_head(&head);
    ms.set_phase_inversion_disabled(true);
    let mut plain = OpusDecoder::new();
    plain.set_phase_inversion_disabled(true);
    for p in packets.iter().filter(|p| p[0] & 0x04 != 0).take(20) {
        let a = plain.decode_packet(p).unwrap();
        let b = ms.decode_packet(p).unwrap();
        assert_eq!(a.pcm, b.pcm);
    }
}
