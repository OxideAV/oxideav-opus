//! In-band FEC decoding when the packet after a loss (the FEC carrier)
//! is of another mode, bandwidth or channel count than the last decoded
//! frame, held against the RFC 6716 Appendix A decoder (RFC 8251
//! corrections applied) run with `-inbandfec`.
//!
//! That decoder recovers a loss by decoding the carrier with its FEC
//! flag set: the lost frame becomes a frame of the CARRIER's mode,
//! channel count, bandwidth and duration, with the §4.5 transition
//! handling of a coded frame of that mode, the SILK layer from the
//! LBRR data (or concealed at the carrier's internal rate without it)
//! and the CELT layer concealed. `decode_packet_fec` and the
//! `conceal_loss` that stands in for a recovery without LBRR follow it:
//!
//! | capture | last decoded → carrier | what the FEC decode does |
//! | --- | --- | --- |
//! | `fec-celt-to-silk-stereo` | CELT → SILK stereo, no LBRR | transition fill from the CELT concealment; SILK concealment on a fresh stereo state, whose loss bookkeeping the carrier's decode continues from |
//! | `fec-hybrid-to-celt` | Hybrid → CELT-only | transition fill from the Hybrid concealment, CELT reset, CELT concealment |
//! | `fec-celt-to-hybrid` | CELT → Hybrid, no LBRR | CELT fill, SILK reset, Hybrid concealment on the reset CELT state, which the carrier's decode continues |
//! | `fec-silk-to-hybrid-stereo` | SILK NB → Hybrid FB, no LBRR | SILK concealment at the Hybrid rate, CELT layer concealed from its reset state |
//! | `fec-hybrid-bandwidth` | Hybrid FB → Hybrid SWB, no LBRR | the CELT layer conceals the carrier's bands |
//! | `fec-lbrr-hybrid` | Hybrid → Hybrid with LBRR | the recovered SILK layer gets the CELT layer's concealment on top |
//! | `fec-lbrr-celt-to-silk` | CELT → SILK with LBRR | the recovery takes the SILK reset and the transition fill |
//! | `fec-lbrr-stereo-side` | Hybrid stereo → SILK stereo, mid-only LBRR, stereo output | the side channel the previous frame coded is concealed, not muted |
//!
//! Before, all but `fec-hybrid-bandwidth` (50 dB) and `fec-lbrr-hybrid`
//! (47 dB) scored 3-12 dB over these windows. The SILK-only parts are
//! bit-exact; what is left is the CELT agreement floor (the reference
//! decoder is the float build).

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

/// The `opus_demo -inbandfec` decode loop (fixed output layout, hard
/// clipping): one packet of delay; a lost packet is recovered from the
/// next packet's LBRR data, or concealed. Returns the output of packets
/// `first..=last` (`per` samples per channel each) and the FEC statuses.
fn decode_fec(
    bits: &[u8],
    rate: u32,
    channels: u8,
    per: usize,
    first: usize,
    last: usize,
) -> (Vec<i16>, Vec<FecDecodeStatus>) {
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
        let before = pcm.len();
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
        assert_eq!(
            pcm.len() - before,
            per * channels as usize,
            "packet {}",
            i - 1
        );
    }
    let ch = channels as usize;
    (
        pcm[first * per * ch..(last + 1) * per * ch].to_vec(),
        statuses,
    )
}

/// Check a window against the reference: `min_snr` / `max_diff` bound
/// the CELT float floor (`f64::INFINITY` / 0: bit-exact).
fn check(name: &str, want: &[u8], got: &[i16], min_snr: f64, max_diff: i32) {
    let (max, snr) = compare(&pcm_i16(want), got);
    eprintln!("{name}: max |d| {max}, {snr:.1} dB");
    assert!(
        snr >= min_snr && max <= max_diff,
        "{name}: {snr:.1} dB, max |d| {max}"
    );
}

#[test]
fn celt_to_stereo_silk_carrier_without_lbrr() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-celt-to-silk-stereo.bits"),
        24_000,
        2,
        480,
        4,
        7,
    );
    assert_eq!(st, [FecDecodeStatus::NoLbrr]);
    // Measured 87.2 dB / 1 LSB (2.9 dB before: the gap was concealed as
    // CELT, and the SILK decode started without the loss bookkeeping).
    check(
        "CELT -> SILK stereo, no LBRR",
        include_bytes!("fixtures/fec-celt-to-silk-stereo.expected24.pcm"),
        &got,
        80.0,
        2,
    );
}

#[test]
fn hybrid_to_celt_carrier() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-hybrid-to-celt.bits"),
        24_000,
        1,
        480,
        4,
        7,
    );
    assert_eq!(st, [FecDecodeStatus::NotSilk]);
    // Measured 72.2 dB / 4 LSB (4.6 dB before; 83.8 dB with the CELT
    // concealment's LPC fit in double precision). The listing fits the
    // full 24th order in single precision here, an ill-conditioned
    // solve whose rounding follows the (double precision) history
    // differences rather than the listing's own rounding.
    check(
        "Hybrid -> CELT",
        include_bytes!("fixtures/fec-hybrid-to-celt.expected24.pcm"),
        &got,
        68.0,
        6,
    );
}

#[test]
fn celt_to_hybrid_carrier_without_lbrr() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-celt-to-hybrid.bits"),
        48_000,
        1,
        960,
        4,
        7,
    );
    assert_eq!(st, [FecDecodeStatus::NoLbrr]);
    // Measured 87.1 dB / 1 LSB (4.8 dB before).
    check(
        "CELT -> Hybrid, no LBRR",
        include_bytes!("fixtures/fec-celt-to-hybrid.expected48.pcm"),
        &got,
        80.0,
        2,
    );
}

#[test]
fn silk_to_stereo_hybrid_carrier_without_lbrr() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-silk-to-hybrid-stereo.bits"),
        16_000,
        2,
        320,
        4,
        7,
    );
    assert_eq!(st, [FecDecodeStatus::NoLbrr]);
    // 6.5 dB before.
    check(
        "SILK NB -> Hybrid FB stereo, no LBRR",
        include_bytes!("fixtures/fec-silk-to-hybrid-stereo.expected16.pcm"),
        &got,
        f64::INFINITY,
        0,
    );
}

#[test]
fn hybrid_carrier_of_another_bandwidth_without_lbrr() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-hybrid-bandwidth.bits"),
        48_000,
        1,
        960,
        4,
        7,
    );
    assert_eq!(st, [FecDecodeStatus::NoLbrr]);
    // Measured 102.1 dB / 1 LSB (49.6 dB before: the CELT layer
    // concealed the last decoded frame's bands).
    check(
        "Hybrid FB -> SWB, no LBRR",
        include_bytes!("fixtures/fec-hybrid-bandwidth.expected48.pcm"),
        &got,
        95.0,
        2,
    );
}

#[test]
fn recovered_hybrid_frame_carries_the_celt_concealment() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-lbrr-hybrid.bits"),
        48_000,
        1,
        960,
        4,
        7,
    );
    assert_eq!(st, [FecDecodeStatus::Recovered]);
    // Measured 105.2 dB / 1 LSB (47.3 dB before).
    check(
        "Hybrid with LBRR",
        include_bytes!("fixtures/fec-lbrr-hybrid.expected48.pcm"),
        &got,
        95.0,
        2,
    );
}

#[test]
fn recovery_after_celt_takes_the_transition() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-lbrr-celt-to-silk.bits"),
        16_000,
        1,
        160,
        6,
        11,
    );
    assert_eq!(st, [FecDecodeStatus::Recovered]);
    // Measured 68.7 dB / 5 LSB, all of it in the 5 ms CELT transition
    // fill; the SILK part is exact (11.9 dB before: no SILK reset, no
    // fill).
    check(
        "CELT -> SILK with LBRR",
        include_bytes!("fixtures/fec-lbrr-celt-to-silk.expected16.pcm"),
        &got,
        62.0,
        8,
    );
}

#[test]
fn mid_only_lbrr_conceals_the_side_channel() {
    let (got, st) = decode_fec(
        include_bytes!("fixtures/fec-lbrr-stereo-side.bits"),
        16_000,
        2,
        320,
        5,
        8,
    );
    assert_eq!(st, [FecDecodeStatus::Recovered]);
    // 10.1 dB before: the side channel was muted for the recovered
    // interval, and the next one decoded it from a stale state.
    check(
        "Hybrid stereo -> SILK stereo, mid-only LBRR",
        include_bytes!("fixtures/fec-lbrr-stereo-side.expected16.pcm"),
        &got,
        f64::INFINITY,
        0,
    );
}
