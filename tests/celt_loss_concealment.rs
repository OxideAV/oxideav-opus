//! CELT loss concealment against the RFC 6716 Appendix A decoder.
//!
//! Concealment is not normative (§4.4), but this decoder follows the
//! CELT concealment of the Appendix A listing, so its output can be
//! held against that decoder's:
//!
//! - **Lost CELT-only frames** — a pitch-periodic LPC extension of the
//!   synthesis history for the first four frames of a run, shaped
//!   noise from the fifth on. `loss-celt-burst.bits` (20 ms mono
//!   speech, one lost packet and a run of six) and the committed
//!   `cv12` capture with packets dropped (5 ms stereo) exercise both
//!   branches and the recovery after them.
//! - **CELT-only → SILK-only switches without §4.5.1 redundancy** —
//!   the §4.5 transition fill is 5 ms of that same CELT concealment
//!   (`celt-to-silk-*.bits`, hard-CBR reference-encoder streams).
//!
//! The float rendering of every concealed stretch tracks the 16-bit
//! one to the rounding.

use oxideav_opus::OpusDecoder;

/// `(payload, recorded final range)` per capture entry; an empty
/// payload is a lost packet.
fn capture(bits: &[u8]) -> Vec<(Vec<u8>, u32)> {
    let mut off = 0usize;
    let mut out = Vec::new();
    while off + 8 <= bits.len() {
        let len = u32::from_be_bytes(bits[off..off + 4].try_into().unwrap()) as usize;
        let rng = u32::from_be_bytes(bits[off + 4..off + 8].try_into().unwrap());
        off += 8;
        out.push((bits[off..off + len].to_vec(), rng));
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

fn snr_db(want: &[i16], got: &[i16]) -> f64 {
    assert_eq!(want.len(), got.len());
    let mut sig = 0.0f64;
    let mut err = 0.0f64;
    for (&w, &g) in want.iter().zip(got) {
        let d = f64::from(w) - f64::from(g);
        sig += f64::from(w) * f64::from(w);
        err += d * d;
    }
    if err == 0.0 {
        return 200.0;
    }
    10.0 * (sig / err).log10()
}

/// Decode `packets` (lost ones through `conceal_loss`) in both the
/// 16-bit and the float rendering, with hard clipping as in the
/// reference decoder. Checks the final range of every coded packet and
/// that the float output stays within the 16-bit rounding of the
/// 16-bit one. Returns the 16-bit output per packet.
fn decode(packets: &[(Vec<u8>, u32)]) -> Vec<Vec<i16>> {
    let mut dec = OpusDecoder::new();
    let mut dec_f = OpusDecoder::new();
    dec.set_soft_clip(false);
    dec_f.set_soft_clip(false);
    let mut out = Vec::new();
    for (k, (p, rng)) in packets.iter().enumerate() {
        let (pcm, flt) = if p.is_empty() {
            (dec.conceal_loss().pcm, dec_f.conceal_loss_f32().pcm)
        } else {
            let pcm = dec.decode_packet(p).expect("decode").pcm;
            assert_eq!(dec.final_range(), *rng, "packet {k}: final range");
            (pcm, dec_f.decode_packet_f32(p).expect("decode").pcm)
        };
        assert_eq!(pcm.len(), flt.len(), "packet {k}");
        for (i, (&s, &f)) in pcm.iter().zip(&flt).enumerate() {
            let f = f64::from(f) * 32768.0;
            if f.abs() < 32767.0 {
                assert!(
                    (f - f64::from(s)).abs() <= 1.0,
                    "packet {k} sample {i}: float {f} vs {s}"
                );
            }
        }
        out.push(pcm);
    }
    out
}

/// SNR of packets `range` (indices into the decode) against the
/// reference window that starts at packet `first`.
fn window_snr(ours: &[Vec<i16>], want: &[i16], first: usize, range: std::ops::Range<usize>) -> f64 {
    let at: usize = ours[first..range.start].iter().map(Vec::len).sum();
    let got: Vec<i16> = ours[range].concat();
    snr_db(&want[at..at + got.len()], &got)
}

#[test]
fn celt_to_silk_switch_fill_matches_the_reference() {
    // Hard-CBR streams that drop from CELT-only (NB, 20 ms) to SILK-only
    // at packet 137 with no redundancy. Before the fill was the CELT
    // concealment the switch frame sat at 22–24 dB (measured now: mono
    // 69.7 dB, stereo 53.4 dB, limited by the 24th-order LPC fit's
    // sensitivity to the two decoders' float differences).
    for (name, bits, expected, last, floor) in [
        (
            "mono",
            include_bytes!("fixtures/celt-to-silk-mono.bits").as_slice(),
            include_bytes!("fixtures/celt-to-silk-mono.expected48.pcm").as_slice(),
            139usize,
            60.0,
        ),
        (
            "stereo",
            include_bytes!("fixtures/celt-to-silk-stereo.bits").as_slice(),
            include_bytes!("fixtures/celt-to-silk-stereo.expected48.pcm").as_slice(),
            138,
            45.0,
        ),
    ] {
        let ours = decode(&capture(bits));
        let want = pcm_i16(expected);
        let first = 135;
        let total: usize = ours[first..=last].iter().map(Vec::len).sum();
        assert_eq!(total, want.len(), "{name}: window length");
        let before = window_snr(&ours, &want, first, first..137);
        let switch = window_snr(&ours, &want, first, 137..138);
        let after = window_snr(&ours, &want, first, 138..last + 1);
        eprintln!("{name}: before {before:.1} dB, switch {switch:.1} dB, after {after:.1} dB");
        assert!(before >= 90.0, "{name}: before the switch {before:.1} dB");
        assert!(switch >= floor, "{name}: switch frame {switch:.1} dB");
        assert!(after >= 90.0, "{name}: after the switch {after:.1} dB");
    }
}

#[test]
fn celt_loss_follows_the_reference_concealment() {
    // 20 ms mono speech: packet 12 lost, then 15..=20 (four
    // pitch-extended frames, then two noise frames). Measured: single
    // 70.7 dB, run 73.9 dB, the frames after them 75.3 / 85.8 dB. The
    // output-history extrapolation this replaced: 2–11 dB.
    let ours = decode(&capture(include_bytes!("fixtures/loss-celt-burst.bits")));
    let want = pcm_i16(include_bytes!("fixtures/loss-celt-burst.expected48.pcm"));
    let first = 11;
    let total: usize = ours[first..].iter().map(Vec::len).sum();
    assert_eq!(total, want.len(), "window length");
    let single = window_snr(&ours, &want, first, 12..13);
    let after_single = window_snr(&ours, &want, first, 13..15);
    let run = window_snr(&ours, &want, first, 15..21);
    let after_run = window_snr(&ours, &want, first, 21..23);
    let whole = window_snr(&ours, &want, first, first..23);
    eprintln!(
        "speech: single {single:.1} dB, after {after_single:.1} dB, \
         run {run:.1} dB, after {after_run:.1} dB, window {whole:.1} dB"
    );
    assert!(single >= 60.0, "single loss {single:.1} dB");
    assert!(
        after_single >= 65.0,
        "after the single loss {after_single:.1} dB"
    );
    assert!(run >= 60.0, "loss run {run:.1} dB");
    assert!(after_run >= 70.0, "after the loss run {after_run:.1} dB");
    assert!(whole >= 60.0, "window {whole:.1} dB");

    // 5 ms stereo low-delay CELT: packet 30 lost, then 34..=39.
    // Measured: single 71.5 dB, run 53.6 dB, after 90.0 dB (previously
    // 22.3 / 0.1 / 7.4 dB).
    let mut packets = capture(include_bytes!(
        "fixtures/conformance/cv12-lowdelay-cvbr.bit"
    ));
    for k in [30usize, 34, 35, 36, 37, 38, 39] {
        packets[k].0.clear();
    }
    let packets = &packets[..43];
    let ours = decode(packets);
    let want = pcm_i16(include_bytes!("fixtures/cv12-loss.expected48.pcm"));
    let first = 29;
    let total: usize = ours[first..].iter().map(Vec::len).sum();
    assert_eq!(total, want.len(), "window length");
    let single = window_snr(&ours, &want, first, 30..31);
    let run = window_snr(&ours, &want, first, 34..40);
    let after_run = window_snr(&ours, &want, first, 40..43);
    let whole = window_snr(&ours, &want, first, first..43);
    eprintln!(
        "5 ms stereo: single {single:.1} dB, run {run:.1} dB, \
         after {after_run:.1} dB, window {whole:.1} dB"
    );
    assert!(single >= 60.0, "5 ms single loss {single:.1} dB");
    assert!(run >= 45.0, "5 ms loss run {run:.1} dB");
    assert!(after_run >= 75.0, "5 ms after the run {after_run:.1} dB");
    assert!(whole >= 50.0, "5 ms window {whole:.1} dB");
}
