//! §2.1.9 DTX decode gates against reference material: the shipped
//! `dtx-refenc-voice-silence.bits` capture was produced by the
//! RFC 6716 §A reference listing's demo program (opaque invocation,
//! `-dtx`, voip 16 kHz mono 16 kb/s) over 1 s voice | 3 s digital
//! silence | 1 s voice | 3 s low-level noise, and the two `.pcm`
//! windows are that program's own decoder output (48 kHz s16le) for
//! the pre-DTX voice region and the steady post-resume region.
//!
//! Capture framing: per packet, a big-endian u32 payload length, a
//! big-endian u32 range-coder word (ignored here), then the payload —
//! the §A demo program's capture format.
//!
//! Gates: the stream's shape (markers only inside the DTX runs, one
//! §2.1.9 refresh cadence), exact per-packet sample counts, BIT-EXACT
//! agreement with the reference decode up to the first suppression,
//! near-silence across the DTX run (the §4.4 hold decays where the
//! reference generates its own comfort floor — both at the noise
//! floor), and steady re-convergence after resume.

use oxideav_opus::decoder::{FrameDecodeStatus, OpusDecoder};

const CAPTURE: &[u8] = include_bytes!("fixtures/dtx-refenc-voice-silence.bits");
const PRE_EXPECTED: &[u8] = include_bytes!("fixtures/dtx-refenc.pre.expected48.pcm");
const TAIL_EXPECTED: &[u8] = include_bytes!("fixtures/dtx-refenc.tail.expected48.pcm");

/// Reference-decode window pinned by `dtx-refenc.tail.expected48.pcm`
/// (packets 215..250 — one §2.1.9 refresh period into the second
/// voice segment, past the resume transient).
const TAIL_START_PACKET: usize = 215;

fn capture_packets() -> Vec<Vec<u8>> {
    let mut off = 0usize;
    let mut out = Vec::new();
    while off + 8 <= CAPTURE.len() {
        let len = u32::from_be_bytes(CAPTURE[off..off + 4].try_into().unwrap()) as usize;
        off += 8;
        out.push(CAPTURE[off..off + len].to_vec());
        off += len;
    }
    assert_eq!(off, CAPTURE.len(), "trailing bytes in the capture");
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

#[test]
fn reference_dtx_stream_decodes_with_pinned_agreement() {
    let packets = capture_packets();
    assert_eq!(packets.len(), 401, "fixture shape drifted");

    // Stream shape: a long marker population, all 1-byte with the
    // WB 20 ms SILK TOC, none before the first suppression.
    let markers: Vec<usize> = (0..packets.len())
        .filter(|&k| packets[k].len() == 1)
        .collect();
    assert!(markers.len() > 250, "marker count {}", markers.len());
    for &k in &markers {
        assert_eq!(packets[k], vec![0x48u8], "marker TOC at {k}");
    }
    let first_marker = markers[0];
    assert_eq!(first_marker, 56, "fixture shape drifted");

    // Decode the whole capture.
    let mut dec = OpusDecoder::new();
    let mut pcm: Vec<i16> = Vec::new();
    for (k, p) in packets.iter().enumerate() {
        let out = dec.decode_packet(p).expect("decode");
        assert_eq!(out.channels, 1, "packet {k}");
        assert_eq!(out.samples_per_channel(), 960, "packet {k}");
        let status = out.frame_outcomes[0].status;
        if p.len() == 1 {
            assert_eq!(status, FrameDecodeStatus::DtxOrLost, "packet {k}");
        } else {
            assert_eq!(status, FrameDecodeStatus::SilkParamsDecoded, "packet {k}");
        }
        pcm.extend_from_slice(&out.pcm);
    }

    // Gate 1: BIT-EXACT against the reference decode up to the first
    // suppression (coded SILK decode is exact; nothing non-normative
    // has happened yet).
    let pre = pcm_i16(PRE_EXPECTED);
    assert_eq!(pre.len(), first_marker * 960);
    assert_eq!(&pcm[..pre.len()], &pre[..], "pre-DTX region not bit-exact");

    // Gate 2: the DTX run sits at the silence floor (the §4.4 hold
    // decays to silence; the reference decoder's own comfort floor is
    // a few LSB — both are perceptual silence).
    let deep = 80 * 960..120 * 960;
    let peak = pcm[deep].iter().map(|&s| i32::from(s).abs()).max().unwrap();
    assert!(peak <= 64, "DTX region not at the silence floor: {peak}");

    // Gate 3: steady re-convergence after the resume — the residual
    // gap is only the reference decoder's non-normative
    // post-concealment smoothing propagated through LTP, and it has
    // died down by one refresh period into the second voice segment.
    let tail = pcm_i16(TAIL_EXPECTED);
    let ours = &pcm[TAIL_START_PACKET * 960..TAIL_START_PACKET * 960 + tail.len()];
    let mut sig = 0.0f64;
    let mut err = 0.0f64;
    let mut maxdiff = 0i32;
    for (&a, &b) in ours.iter().zip(&tail) {
        sig += f64::from(b) * f64::from(b);
        let d = i32::from(a) - i32::from(b);
        err += f64::from(d) * f64::from(d);
        maxdiff = maxdiff.max(d.abs());
    }
    let snr = 10.0 * (sig / err.max(1e-9)).log10();
    assert!(snr >= 45.0, "post-resume SNR {snr:.1} dB below the gate");
    assert!(maxdiff <= 256, "post-resume max |diff| {maxdiff}");
}

#[test]
fn reference_dtx_stream_at_16k_is_bit_exact_before_suppression() {
    // The same capture decoded at a 16 kHz output rate: WB SILK is the
    // §4.2.9 pass-through path, so the decode must be BIT-EXACT
    // against the reference listing decoder's own 16 kHz decode up to
    // the first suppression, with every packet (markers included)
    // holding its exact place on the reduced timeline (320 samples per
    // 20 ms), and the DTX run still at the silence floor.
    let packets = capture_packets();
    let mut dec = OpusDecoder::with_output_rate(16_000).expect("supported rate");
    let mut pcm: Vec<i16> = Vec::new();
    for (k, p) in packets.iter().enumerate() {
        let out = dec.decode_packet(p).expect("decode");
        assert_eq!(out.sample_rate_hz, 16_000, "packet {k}");
        assert_eq!(out.samples_per_channel(), 320, "packet {k}");
        pcm.extend_from_slice(&out.pcm);
    }
    let pre = pcm_i16(include_bytes!("fixtures/dtx-refenc.pre.expected16.pcm"));
    assert_eq!(pre.len(), 56 * 320, "pre-window shape");
    assert_eq!(
        &pcm[..pre.len()],
        &pre[..],
        "16 kHz pre-DTX region not bit-exact"
    );

    let deep = 80 * 320..120 * 320;
    let peak = pcm[deep].iter().map(|&s| i32::from(s).abs()).max().unwrap();
    assert!(
        peak <= 64,
        "16 kHz DTX region not at the silence floor: {peak}"
    );
}

/// FNV-1a (64-bit) of a PCM buffer's little-endian bytes.
fn fnv1a(pcm: &[i16]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for v in pcm {
        for b in v.to_le_bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// The WHOLE stream — voice, every suppressed frame, every refresh
/// and both resumes — decodes bit-identically to the RFC 6716
/// Appendix A listing's decoder at 48, 16 and 8 kHz. Concealment in
/// the SILK modes is the listing's own procedure run at the internal
/// rate (`silk_loss`), so nothing in a DTX stream is left to a
/// different extrapolator. The digests are of that decoder's output
/// for this capture (its demo program, `-d <rate> 1`).
#[test]
fn reference_dtx_stream_is_bit_exact_through_every_suppression() {
    let packets = capture_packets();
    for (rate, samples, digest) in [
        (48_000u32, 384_960usize, 0xba1a_7f3b_17c6_b786u64),
        (16_000, 128_320, 0xf895_e3c2_6365_e363),
        (8_000, 64_160, 0x0eea_4a3e_4602_2a3f),
    ] {
        let mut dec = OpusDecoder::with_output_rate(rate).expect("rate");
        let mut pcm: Vec<i16> = Vec::new();
        let mut concealed = 0usize;
        for p in &packets {
            let out = dec.decode_packet(p).expect("decode");
            concealed += usize::from(out.frame_outcomes[0].status == FrameDecodeStatus::DtxOrLost);
            pcm.extend_from_slice(&out.pcm);
        }
        assert!(concealed > 200, "the capture is mostly suppressed frames");
        assert_eq!(pcm.len(), samples, "{rate} Hz");
        assert_eq!(fnv1a(&pcm), digest, "{rate} Hz decode differs");
    }
}
