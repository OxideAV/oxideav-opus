//! SILK packet loss next to an internal-rate (bandwidth) change, and
//! the loss-path details that show up there, held against the RFC 6716
//! Appendix A decoder (RFC 8251 corrections applied).
//!
//! SILK concealment is not normative (§4.4), but this decoder runs the
//! listing's own procedure so that SILK output across a gap is the
//! listing's, bit for bit. Each capture below has packets dropped
//! (zero-length entries) where the listing's loss handling differs
//! from a plain "conceal, then decode" at a seam:
//!
//! | capture | lost | what the listing does |
//! | --- | --- | --- |
//! | `switch-silkwb-to-silknb` | last WB / last WB + first NB | the rate change (`silk_decoder_set_fs`) restarts the prediction memories but keeps the loss count, the fade-in energy, the concealment and comfort-noise states (each re-arms itself at the new rate) |
//! | `switch-silknb-to-silkwb` | first WB | the gap is concealed at the old rate, the first WB frame is bandwidth-expanded and faded in |
//! | `silk-loss-seam-interp` | first packet at a new rate | the first decoded frame after the rate change never interpolates its LSFs, whatever its `w_Q2` says |
//! | `silk-loss-voiced-unvoiced` | one voiced frame | an unvoiced frame after a concealed voiced one runs its first two subframes through a 0.25 single-tap long-term predictor |
//! | `silk-loss-gain-clamp` | three frames | a lost frame releases the §4.2.7.4 gain clamp for the next independently coded gain |
//! | `silk-loss-to-celt` | the first CELT packet after SILK | a concealed frame carries no redundancy, so the switch takes the full §4.5 transition |
//! | `silk-fec-seam` | the last NB packet, FEC from the first WB one | without LBRR in the carrier the listing conceals at the carrier's rate, keeping the gain clamp |
//!
//! All but the CELT case are bit-exact; the CELT case sits at the
//! CELT agreement floor (the reference decoder is the float build).
//! Before these were handled the windows scored 18-24 dB (rate change),
//! -2 dB (interpolation), 87 dB (voiced → unvoiced), 59 dB (gain clamp),
//! 5 dB (CELT switch) and 6 dB (FEC).

use oxideav_opus::{ChannelMapping, FecDecodeStatus, OpusDecoder};

/// `(payload, recorded final range)` per capture entry; an empty
/// payload is a lost packet.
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

/// Max |difference| and SNR (dB) of `got` against `want`.
fn compare(want: &[i16], got: &[i16]) -> (i32, f64) {
    assert_eq!(want.len(), got.len(), "window length");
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
    (max, snr)
}

/// A mono decoder at `rate` with the reference decoder's hard clipping.
fn decoder(rate: u32) -> OpusDecoder {
    let mut dec = OpusDecoder::with_output_rate(rate).unwrap();
    dec.set_soft_clip(false);
    dec.set_output_channels(Some(ChannelMapping::Mono));
    dec
}

/// Decode a capture (dropping `drops` on top of its own empty entries)
/// and return the output of packets `first..=last`.
fn decode_window(bits: &[u8], drops: &[usize], rate: u32, first: usize, last: usize) -> Vec<i16> {
    let mut dec = decoder(rate);
    let per = rate as usize / 50;
    let mut pcm = Vec::new();
    for (k, p) in capture(bits).iter().enumerate() {
        let out = if p.is_empty() || drops.contains(&k) {
            dec.conceal_loss()
        } else {
            dec.decode_packet(p)
                .unwrap_or_else(|e| panic!("packet {k}: {e:?}"))
        };
        assert_eq!(out.pcm.len(), per, "packet {k}");
        pcm.extend_from_slice(&out.pcm);
    }
    pcm[first * per..(last + 1) * per].to_vec()
}

fn assert_exact(name: &str, want: &[u8], got: &[i16]) {
    let (max, snr) = compare(&pcm_i16(want), got);
    eprintln!("{name}: max |d| {max}, {snr:.1} dB");
    assert_eq!(max, 0, "{name}: not reference-exact ({snr:.1} dB)");
}

#[test]
fn loss_before_wb_to_nb_switch_is_reference_exact() {
    let bits = include_bytes!("fixtures/switch-silkwb-to-silknb.bits");
    let got = decode_window(bits, &[14], 16_000, 12, 21);
    assert_exact(
        "WB -> NB, last WB lost",
        include_bytes!("fixtures/silk-loss-wb-to-nb.expected16.pcm"),
        &got,
    );
}

#[test]
fn loss_across_wb_to_nb_switch_is_reference_exact() {
    let bits = include_bytes!("fixtures/switch-silkwb-to-silknb.bits");
    let got = decode_window(bits, &[14, 15], 16_000, 12, 21);
    assert_exact(
        "WB -> NB, last WB and first NB lost",
        include_bytes!("fixtures/silk-loss-wb-to-nb-burst.expected16.pcm"),
        &got,
    );
}

#[test]
fn loss_after_nb_to_wb_switch_is_reference_exact() {
    let bits = include_bytes!("fixtures/switch-silknb-to-silkwb.bits");
    let got = decode_window(bits, &[15], 16_000, 12, 21);
    assert_exact(
        "NB -> WB, first WB lost",
        include_bytes!("fixtures/silk-loss-nb-to-wb.expected16.pcm"),
        &got,
    );
}

#[test]
fn first_frame_after_rate_change_never_interpolates() {
    let got = decode_window(
        include_bytes!("fixtures/silk-loss-seam-interp.bits"),
        &[],
        16_000,
        8,
        15,
    );
    assert_exact(
        "NB -> MB, first MB lost",
        include_bytes!("fixtures/silk-loss-seam-interp.expected16.pcm"),
        &got,
    );
}

#[test]
fn unvoiced_frame_after_voiced_concealment_is_reference_exact() {
    let got = decode_window(
        include_bytes!("fixtures/silk-loss-voiced-unvoiced.bits"),
        &[],
        16_000,
        8,
        15,
    );
    assert_exact(
        "voiced loss, unvoiced next",
        include_bytes!("fixtures/silk-loss-voiced-unvoiced.expected16.pcm"),
        &got,
    );
}

#[test]
fn loss_releases_the_gain_clamp() {
    let got = decode_window(
        include_bytes!("fixtures/silk-loss-gain-clamp.bits"),
        &[],
        16_000,
        8,
        17,
    );
    assert_exact(
        "three lost, gain falling",
        include_bytes!("fixtures/silk-loss-gain-clamp.expected16.pcm"),
        &got,
    );
}

#[test]
fn loss_right_before_celt_switch_takes_the_transition() {
    let got = decode_window(
        include_bytes!("fixtures/silk-loss-to-celt.bits"),
        &[],
        48_000,
        8,
        15,
    );
    let (max, snr) = compare(
        &pcm_i16(include_bytes!("fixtures/silk-loss-to-celt.expected48.pcm")),
        &got,
    );
    eprintln!("SILK -> CELT, first CELT lost: max |d| {max}, {snr:.1} dB");
    // Measured 83.0 dB / 1 LSB (5 dB before: the concealed frame kept
    // the last decoded frame's end-position redundancy, so the switch
    // skipped the transition fill and the CELT reset).
    assert!(snr >= 75.0 && max <= 4, "{snr:.1} dB, max |d| {max}");
}

/// The `opus_demo -inbandfec` decode loop: one packet of delay; a lost
/// packet is recovered from the next packet's LBRR data, or concealed.
#[test]
fn fec_without_lbrr_across_a_rate_change_is_reference_exact() {
    let packets = capture(include_bytes!("fixtures/silk-fec-seam.bits"));
    let mut dec = decoder(16_000);
    let mut pcm = Vec::new();
    let mut statuses = Vec::new();
    for i in 1..packets.len() {
        let (prev, cur) = (&packets[i - 1], &packets[i]);
        if !prev.is_empty() {
            pcm.extend_from_slice(&dec.decode_packet(prev).unwrap().pcm);
            continue;
        }
        let rec = (!cur.is_empty()).then(|| dec.decode_packet_fec(cur).unwrap());
        statuses.push(rec.as_ref().map(|r| r.status));
        match rec {
            Some(r) if r.status == FecDecodeStatus::Recovered => pcm.extend_from_slice(&r.pcm),
            _ => pcm.extend_from_slice(&dec.conceal_loss().pcm),
        }
    }
    // The first WB packet carries no LBRR data.
    assert_eq!(statuses, [Some(FecDecodeStatus::NoLbrr)]);
    let per = 320;
    assert_exact(
        "FEC from a WB carrier without LBRR, NB lost",
        include_bytes!("fixtures/silk-fec-seam.expected16.pcm"),
        &pcm[6 * per..14 * per],
    );
}
