//! Waveform-level decode validation for the §3.2 frame-packing and
//! mono/stereo-pair fixtures (RFC 6716 §3.2.2–§3.2.5, §4.3, §4.4).
//!
//! Each fixture stream is decoded packet-by-packet through one stateful
//! [`oxideav_opus::OpusDecoder`] with hard clipping, the RFC 7845 §4.2
//! pre-skip is trimmed, and the 48 kHz PCM must match the shipped
//! reference decode (the RFC 6716 Appendix A listing with the RFC 8251
//! updates, see `tests/fixtures/README.md`) **bit for bit**:
//!
//! * `code-0-single-frame` — Hybrid + CELT mix, one frame per packet
//!   (the baseline §3.2.2 shape).
//! * `code-2-two-different-frames` — CELT FB, two unequal frames with
//!   the §3.2.4 length prefix.
//! * `code-3-arbitrary-frames-with-padding` — Hybrid FB, a §3.2.5
//!   code-3 packet (VBR, padding, 4 frames; the frames were repacked
//!   from a separate encode, so the carried inter-frame SILK state is
//!   out of context).
//! * `pair-mono-48k-64kbps` / `pair-stereo-48k-64kbps` — the
//!   mono/stereo CELT FB pair (the corpus's only *mono* CELT-only
//!   stream).
//! * `code-1-two-equal-frames` — a **degenerate** §3.2.3 stream: its
//!   two frames were cut from the middle of a separate CBR encode, so
//!   frame 0's SILK layer legally overreads its budget into §4.1.2.1
//!   zero-fill ("if no more input bytes remain, it uses zero bits
//!   instead") and the CELT layer takes the exhausted-budget silence
//!   path. Other decoders disagree on this stream (a black-box
//!   validator's decode is ~7 dB from the listing's); every frame must
//!   also decode to a real-audio status (this crate once discarded the
//!   whole frame as a budget-overrun error).
//!
//! The Ogg walker mirrors `silk_fixture_decode.rs` — test-only fixture
//! scaffolding.

use oxideav_opus::{FrameDecodeStatus, OpusDecoder};

/// Recover the raw Opus packets from an Ogg-Opus byte stream (RFC 3533
/// page walk; packets end at every lacing value < 255).
fn ogg_packets(data: &[u8]) -> Vec<Vec<u8>> {
    let mut off = 0usize;
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    while off + 27 <= data.len() {
        assert_eq!(&data[off..off + 4], b"OggS", "lost Ogg page sync at {off}");
        let nseg = data[off + 26] as usize;
        let seg_table_end = off + 27 + nseg;
        assert!(seg_table_end <= data.len(), "truncated Ogg lacing table");
        let segtab = &data[off + 27..seg_table_end];
        let mut p = seg_table_end;
        for &s in segtab {
            let seg_end = p + s as usize;
            assert!(seg_end <= data.len(), "truncated Ogg page body");
            cur.extend_from_slice(&data[p..seg_end]);
            p = seg_end;
            if s < 255 {
                packets.push(std::mem::take(&mut cur));
            }
        }
        off = p;
    }
    packets
}

/// The s16le PCM payload of a RIFF/WAVE file (the `data` chunk body).
fn wav_pcm_payload(wav: &[u8]) -> Vec<i16> {
    assert_eq!(&wav[..4], b"RIFF");
    let mut off = 12usize;
    while off + 8 <= wav.len() {
        let id = &wav[off..off + 4];
        let len =
            u32::from_le_bytes([wav[off + 4], wav[off + 5], wav[off + 6], wav[off + 7]]) as usize;
        if id == b"data" {
            let body = &wav[off + 8..off + 8 + len];
            return body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect();
        }
        off += 8 + len + (len & 1);
    }
    panic!("no data chunk in wav");
}

/// Signal-to-noise ratio (dB) of `got` against `want` over the
/// overlapping prefix.
fn snr_db(want: &[i16], got: &[i16]) -> f64 {
    let n = want.len().min(got.len());
    assert!(n > 0);
    let mut sig = 0.0f64;
    let mut err = 0.0f64;
    for i in 0..n {
        let w = f64::from(want[i]);
        let g = f64::from(got[i]);
        sig += w * w;
        err += (w - g) * (w - g);
    }
    if err == 0.0 {
        return f64::INFINITY;
    }
    10.0 * (sig / err).log10()
}

/// Decode a whole fixture stream, asserting every frame reports a
/// real-audio status, and require the pre-skip-trimmed decode to match
/// the reference bit for bit.
fn assert_fixture_exact(name: &str, stream: &[u8], expected_wav: &[u8]) {
    let mut packets = ogg_packets(stream);
    assert!(packets.len() > 2);
    assert_eq!(&packets[0][..8], b"OpusHead");
    let pre_skip = u16::from_le_bytes([packets[0][10], packets[0][11]]) as usize;
    packets.drain(..2);
    let mut dec = OpusDecoder::new();
    // Reference decodes hard-saturate, and some of these streams drive
    // the output past full scale: compare with the soft clipper off.
    dec.set_soft_clip(false);
    let mut pcm: Vec<i16> = Vec::new();
    let mut channels = 0usize;
    for (i, pk) in packets.iter().enumerate() {
        let out = dec
            .decode_packet(pk)
            .unwrap_or_else(|e| panic!("packet {i} failed: {e:?}"));
        channels = out.channels as usize;
        for fo in &out.frame_outcomes {
            assert!(
                matches!(
                    fo.status,
                    FrameDecodeStatus::SilkParamsDecoded
                        | FrameDecodeStatus::SilkStereoDecoded
                        | FrameDecodeStatus::HybridDecoded
                        | FrameDecodeStatus::CeltDecoded
                        | FrameDecodeStatus::CeltSilence
                ),
                "packet {i}: unexpected status {:?}",
                fo.status
            );
        }
        pcm.extend_from_slice(&out.pcm);
    }
    let expected = wav_pcm_payload(expected_wav);
    let got = &pcm[pre_skip * channels..];
    assert!(got.len() >= expected.len(), "{name}: decode too short");
    let got = &got[..expected.len()];
    assert!(
        got == expected.as_slice(),
        "{name}: not bit-exact ({:.2} dB)",
        snr_db(&expected, got)
    )
}

/// §3.2.2 code-0 Hybrid/CELT mix.
#[test]
fn code0_single_frame_matches_reference() {
    assert_fixture_exact(
        "code-0",
        include_bytes!("fixtures/code-0-single-frame.opus"),
        include_bytes!("fixtures/code-0-single-frame.expected.wav"),
    );
}

/// §3.2.4 code-2 CELT FB with an explicit first-frame length.
#[test]
fn code2_two_different_frames_matches_reference() {
    assert_fixture_exact(
        "code-2",
        include_bytes!("fixtures/code-2-two-different-frames.opus"),
        include_bytes!("fixtures/code-2-two-different-frames.expected.wav"),
    );
}

/// §3.2.5 code-3 Hybrid packet (VBR + padding + 4 frames).
#[test]
fn code3_padded_vbr_packet_matches_reference() {
    assert_fixture_exact(
        "code-3",
        include_bytes!("fixtures/code-3-arbitrary-frames-with-padding.opus"),
        include_bytes!("fixtures/code-3-arbitrary-frames-with-padding.expected.wav"),
    );
}

/// Mono CELT FB 64 kb/s (the corpus's only mono CELT-only stream).
#[test]
fn pair_mono_celt_matches_reference() {
    assert_fixture_exact(
        "pair-mono",
        include_bytes!("fixtures/pair-mono-48k-64kbps.opus"),
        include_bytes!("fixtures/pair-mono-48k-64kbps.expected.wav"),
    );
}

/// Stereo CELT FB 64 kb/s (same source as the mono pair).
#[test]
fn pair_stereo_celt_matches_reference() {
    assert_fixture_exact(
        "pair-stereo",
        include_bytes!("fixtures/pair-stereo-48k-64kbps.opus"),
        include_bytes!("fixtures/pair-stereo-48k-64kbps.expected.wav"),
    );
}

/// §3.2.3 code-1 degenerate repacked stream: both Hybrid frames must
/// decode to real audio — frame 0's SILK layer legally overreads into
/// §4.1.2.1 zero-fill and its CELT layer yields silence, but the frame
/// must NOT be discarded as an error — and match the listing's decode.
#[test]
fn code1_degenerate_overread_keeps_silk_audio() {
    assert_fixture_exact(
        "code-1",
        include_bytes!("fixtures/code-1-two-equal-frames.opus"),
        include_bytes!("fixtures/code-1-two-equal-frames.expected.wav"),
    );
}
