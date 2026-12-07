//! RFC 6716 §4.5 configuration-switch seams WITHOUT redundancy,
//! gated against the §A reference listing decoder on synthetic
//! switch streams (`tests/fixtures/switch-*.bits`, see the fixtures
//! README):
//!
//! * **Hybrid → WB SILK** — normative: "requires adding in the final
//!   contents of the CELT overlap buffer to the first SILK-only
//!   packet … by decoding a 2.5 ms silence frame with the CELT
//!   decoder" (Figure 18 `H -> c + S`). Gate: the seam is at the
//!   reference floor (the flush reproduces the listing's overlap
//!   tail sample-for-sample).
//! * **SILK NB ↔ WB** — a SILK bandwidth change without redundancy:
//!   the synthesis and resampler states re-create at the new rate
//!   while the §4.2.8 output-buffering delay sample carries. Gate:
//!   **bit-exact** whole-stream.
//! * **CELT ↔ SILK / Hybrid** — non-normative; §4.5 "RECOMMENDED that
//!   the decoder use a concealment technique (e.g., make use of a PLC
//!   algorithm) to fill in the gap". The decoder extrapolates 5 ms
//!   from the previous mode and crossfades it into the new-mode
//!   frame's head (Figure 19 `P & …`).
//!   - Into CELT-only the fill is the previous SILK-only / Hybrid
//!     mode's own concealment, run on that mode's decoder states as
//!     the listing does (SILK concealed over its 10 ms minimum, plus
//!     the Hybrid CELT layer's concealment), so the seam sits at the
//!     reference floor. Gated on the synthetic switches and on
//!     hard-CBR libopus streams that switch mid-stream
//!     (`cbr-*-to-celt-*.bits`).
//!   - Out of CELT-only the fill extrapolates the output history, a
//!     different concealment from the listing's; the gate is a
//!     whole-stream floor that a hard switch fails (measured: hard
//!     switch ≈ 27 dB; with the fill ≈ 40 dB).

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
    let n = want.len().min(got.len());
    let mut sig = 0.0f64;
    let mut err = 0.0f64;
    for i in 0..n {
        let w = f64::from(want[i]);
        let d = w - f64::from(got[i]);
        sig += w * w;
        err += d * d;
    }
    if err == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (sig / err).log10()
    }
}

/// Decode a switch capture at 48 kHz and return `(ours, reference)`.
fn decode_switch(bits: &[u8], expected: &[u8]) -> (Vec<i16>, Vec<i16>) {
    let packets = capture_packets(bits);
    assert_eq!(packets.len(), 30, "fixture shape: 15 + 15 packets");
    let mut dec = OpusDecoder::new();
    let mut pcm = Vec::new();
    for (k, p) in packets.iter().enumerate() {
        let out = dec
            .decode_packet(p)
            .unwrap_or_else(|e| panic!("packet {k}: {e:?}"));
        assert_eq!(out.samples_per_channel(), 960, "packet {k}");
        assert_eq!(out.channels, 1, "packet {k}");
        pcm.extend_from_slice(&out.pcm);
    }
    let want = pcm_i16(expected);
    assert_eq!(pcm.len(), want.len());
    (pcm, want)
}

/// SNR over the ±10 ms window around the seam (packet 15's start).
fn seam_snr(ours: &[i16], want: &[i16]) -> f64 {
    let seam = 15 * 960;
    snr_db(&want[seam - 480..seam + 480], &ours[seam - 480..seam + 480])
}

#[test]
fn hybrid_to_wb_silk_flushes_the_celt_overlap() {
    let (ours, want) = decode_switch(
        include_bytes!("fixtures/switch-hybrid-to-silkwb.bits"),
        include_bytes!("fixtures/switch-hybrid-to-silkwb.expected48.pcm"),
    );
    let whole = snr_db(&want, &ours);
    let seam = seam_snr(&ours, &want);
    eprintln!("hybrid->silkwb: whole {whole:.1} dB, seam {seam:.1} dB");
    assert!(whole >= 100.0, "whole-stream {whole:.1} dB");
    assert!(
        seam >= 100.0,
        "seam {seam:.1} dB — the §4.5 overlap flush is missing"
    );
    // The SILK-only tail after the seam is bit-exact.
    assert_eq!(&ours[16 * 960..], &want[16 * 960..]);
}

#[test]
fn silk_bandwidth_changes_are_bit_exact() {
    for (bits, expected) in [
        (
            include_bytes!("fixtures/switch-silknb-to-silkwb.bits").as_slice(),
            include_bytes!("fixtures/switch-silknb-to-silkwb.expected48.pcm").as_slice(),
        ),
        (
            include_bytes!("fixtures/switch-silkwb-to-silknb.bits").as_slice(),
            include_bytes!("fixtures/switch-silkwb-to-silknb.expected48.pcm").as_slice(),
        ),
    ] {
        let (ours, want) = decode_switch(bits, expected);
        assert_eq!(ours, want, "SILK bandwidth switch must be bit-exact");
    }
}

#[test]
fn non_normative_switches_get_the_recommended_plc_fill() {
    // CELT → SILK: a floor a hard switch fails (≈ 27 dB whole-stream);
    // the fill removes the worst of the seam discontinuity even though
    // the concealment algorithms differ between decoders. SILK / Hybrid
    // → CELT: the fill is the previous mode's own concealment, as in
    // the listing (measured: whole ≈ 99–100 dB, seam ≈ 84–87 dB; the
    // output-history extrapolation it replaced gave ≈ 30 dB).
    for (name, bits, expected, floor, seam_floor) in [
        (
            "celt->silkwb",
            include_bytes!("fixtures/switch-celt-to-silkwb.bits").as_slice(),
            include_bytes!("fixtures/switch-celt-to-silkwb.expected48.pcm").as_slice(),
            32.0,
            12.0,
        ),
        (
            "silkwb->celt",
            include_bytes!("fixtures/switch-silkwb-to-celt.bits").as_slice(),
            include_bytes!("fixtures/switch-silkwb-to-celt.expected48.pcm").as_slice(),
            90.0,
            75.0,
        ),
        (
            "hybrid->celt",
            include_bytes!("fixtures/switch-hybrid-to-celt.bits").as_slice(),
            include_bytes!("fixtures/switch-hybrid-to-celt.expected48.pcm").as_slice(),
            90.0,
            75.0,
        ),
    ] {
        let (ours, want) = decode_switch(bits, expected);
        let whole = snr_db(&want, &ours);
        let seam = seam_snr(&ours, &want);
        // Away from the seam both halves sit at the reference floor.
        let pre = snr_db(&want[..14 * 960], &ours[..14 * 960]);
        let post = snr_db(&want[16 * 960..], &ours[16 * 960..]);
        eprintln!("{name}: whole {whole:.1} dB, seam {seam:.1} dB, pre {pre:.1}, post {post:.1}");
        assert!(
            whole >= floor,
            "{name}: whole-stream {whole:.1} dB < {floor}"
        );
        assert!(pre >= 90.0, "{name}: pre-seam {pre:.1} dB");
        assert!(post >= 90.0, "{name}: post-seam {post:.1} dB");
        assert!(seam >= seam_floor, "{name}: seam {seam:.1} dB");
    }
}

/// Decode the first `packets` packets of a hard-CBR capture with their
/// final ranges checked, and return the output from packet `first` on
/// (interleaved, 48 kHz).
fn decode_capture_tail(bits: &[u8], channels: u8, first: usize) -> Vec<i16> {
    let mut off = 0usize;
    let mut dec = OpusDecoder::new();
    let mut pcm = Vec::new();
    let mut k = 0usize;
    while off + 8 <= bits.len() {
        let len = u32::from_be_bytes(bits[off..off + 4].try_into().unwrap()) as usize;
        let rng = u32::from_be_bytes(bits[off + 4..off + 8].try_into().unwrap());
        off += 8;
        let out = dec
            .decode_packet(&bits[off..off + len])
            .unwrap_or_else(|e| panic!("packet {k}: {e:?}"));
        off += len;
        assert_eq!(out.channels, channels, "packet {k}");
        assert_eq!(dec.final_range(), rng, "packet {k}: final range");
        if k >= first {
            pcm.extend_from_slice(&out.pcm);
        }
        k += 1;
    }
    assert_eq!(off, bits.len(), "trailing bytes in the capture");
    pcm
}

#[test]
fn cbr_switches_into_celt_match_the_reference_fill() {
    // Hard-CBR libopus streams (16–24 kb/s) that drop from Hybrid or
    // SILK-only to CELT-only with no §4.5.1 redundancy. The expected
    // output is the reference listing decoder's from packet `first`
    // on, covering a few frames each side of the switch. Before the
    // fill used the previous mode's concealment the switch frame sat
    // at 5–15 dB.
    for (name, bits, expected, channels, first, switch) in [
        (
            "hybrid->celt mono",
            include_bytes!("fixtures/cbr-hybrid-to-celt-mono.bits").as_slice(),
            include_bytes!("fixtures/cbr-hybrid-to-celt-mono.expected48.pcm").as_slice(),
            1u8,
            19usize,
            23usize,
        ),
        (
            "hybrid->celt stereo",
            include_bytes!("fixtures/cbr-hybrid-to-celt-stereo.bits").as_slice(),
            include_bytes!("fixtures/cbr-hybrid-to-celt-stereo.expected48.pcm").as_slice(),
            2,
            17,
            20,
        ),
        (
            "silkwb->celt stereo",
            include_bytes!("fixtures/cbr-silkwb-to-celt-stereo.bits").as_slice(),
            include_bytes!("fixtures/cbr-silkwb-to-celt-stereo.expected48.pcm").as_slice(),
            2,
            17,
            20,
        ),
    ] {
        let ours = decode_capture_tail(bits, channels, first);
        let want = pcm_i16(expected);
        assert_eq!(ours.len(), want.len(), "{name}");
        let ch = channels as usize;
        let frame = 960 * ch;
        let at = (switch - first) * frame;
        let whole = snr_db(&want, &ours);
        let seam = snr_db(&want[at..at + frame], &ours[at..at + frame]);
        eprintln!("{name}: window {whole:.1} dB, switch frame {seam:.1} dB");
        assert!(whole >= 80.0, "{name}: window {whole:.1} dB");
        assert!(seam >= 80.0, "{name}: switch frame {seam:.1} dB");
    }
}
