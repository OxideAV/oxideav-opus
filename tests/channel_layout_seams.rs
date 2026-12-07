//! Streams that switch between mono and stereo packets, decoded onto a
//! fixed output layout ([`OpusDecoder::set_output_channels`]) and held
//! against the RFC 6716 Appendix A decoder opened for that layout.
//!
//! The reference decoder keeps the synthesis state of each OUTPUT
//! channel: a mono CELT frame in a stereo decoder runs its spectrum
//! through both channels' own overlap, post-filter and de-emphasis
//! memories, the first SILK frame after a stereo → mono switch reaches
//! the right channel through that channel's own resampler, and
//! concealment draws per output channel. Decoding each packet at its
//! own channel count and re-laying it out
//! ([`oxideav_opus::DecodedAudio::into_channels`]) averages the two
//! channels' state at every stereo → mono seam instead. Measured on the
//! committed captures (max |difference| / SNR over the compared
//! windows):
//!
//! | capture, output | per packet + `into_channels` | fixed layout |
//! | --- | --- | --- |
//! | CELT seams, stereo | 898 LSB / 28.4 dB | 1 LSB / 101.7 dB |
//! | Hybrid seams, stereo | 2331 LSB / 27.7 dB | bit-exact |
//! | SILK seams, stereo | 18 LSB / 70.4 dB | 1 LSB / 85.0 dB |
//! | CELT seams, mono | 1 LSB / 82.9 dB | 1 LSB / 103.4 dB |
//! | Hybrid seams, mono | 2 LSB / 77.7 dB | bit-exact |
//! | SILK seams, mono | 1 LSB / 64.9 dB | 1 LSB / 82.5 dB |
//! | `cv01` mono run lost, stereo | 464 LSB / 48.3 dB | 3 LSB / 88.6 dB |
//!
//! With a mono output a stereo packet folds down the way the reference
//! mono decoder folds it (CELT: the averaged spectrum through the one
//! channel's state; SILK: the mid channel, without the stereo
//! unmixing) rather than as the average of the stereo output.

use oxideav_opus::{ChannelMapping, OpusDecoder};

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

/// How to decode: onto a fixed layout, or per packet and re-laid out.
#[derive(Clone, Copy)]
enum Layout {
    Fixed(u8),
    PerPacket(u8),
}

/// Decode every capture entry (concealing the lost ones) with the
/// reference listing's hard clipping, checking every recorded final
/// range; returns each entry's interleaved output.
fn decode(packets: &[(Vec<u8>, u32)], layout: Layout) -> Vec<Vec<i16>> {
    let channels = match layout {
        Layout::Fixed(c) | Layout::PerPacket(c) => c,
    };
    let mut dec = match layout {
        Layout::Fixed(1) => OpusDecoder::with_channels(ChannelMapping::Mono),
        Layout::Fixed(_) => OpusDecoder::with_channels(ChannelMapping::Stereo),
        Layout::PerPacket(_) => OpusDecoder::new(),
    };
    dec.set_soft_clip(false);
    packets
        .iter()
        .enumerate()
        .map(|(i, (p, rng))| {
            let audio = if p.is_empty() {
                dec.conceal_loss()
            } else {
                let audio = dec.decode_packet(p).expect("decodes");
                if *rng != 0 {
                    assert_eq!(dec.final_range(), *rng, "final range, packet {i}");
                }
                audio
            };
            if let Layout::Fixed(c) = layout {
                assert_eq!(audio.channels, c, "fixed layout, packet {i}");
            }
            audio.into_channels(channels).pcm
        })
        .collect()
}

/// The concatenated output of packets `range`.
fn window(out: &[Vec<i16>], range: std::ops::Range<usize>) -> Vec<i16> {
    out[range].concat()
}

const SEAMS: [(&str, &[u8]); 3] = [
    ("CELT", include_bytes!("fixtures/channel-seams-celt.bits")),
    (
        "Hybrid",
        include_bytes!("fixtures/channel-seams-hybrid.bits"),
    ),
    ("SILK", include_bytes!("fixtures/channel-seams-silk.bits")),
];

/// Stereo output across stereo → mono seams: packets 6–7 and 16–17 of
/// each capture (the first two mono packets after each switch).
#[test]
fn stereo_output_matches_the_reference_across_mono_packets() {
    let want = pcm_i16(include_bytes!("fixtures/channel-seams.expected48.pcm"));
    let per_capture = want.len() / SEAMS.len();
    for (k, (name, bits)) in SEAMS.iter().enumerate() {
        let packets = capture(bits);
        assert_eq!(packets.len(), 20);
        let flags: Vec<bool> = packets.iter().map(|(p, _)| p[0] & 4 != 0).collect();
        assert!(flags[5] && !flags[6] && !flags[10] && flags[11] && !flags[16]);
        let want = &want[k * per_capture..(k + 1) * per_capture];

        let fixed = decode(&packets, Layout::Fixed(2));
        let got = [window(&fixed, 6..8), window(&fixed, 16..18)].concat();
        let (max, snr) = compare(want, &got);

        let old = decode(&packets, Layout::PerPacket(2));
        let old_got = [window(&old, 6..8), window(&old, 16..18)].concat();
        let (old_max, old_snr) = compare(want, &old_got);
        eprintln!(
            "{name}: fixed stereo {max} LSB / {snr:.1} dB; \
             per packet {old_max} LSB / {old_snr:.1} dB"
        );
        assert!(max <= 1, "{name}: {max} LSB off the reference");
        assert!(snr >= 80.0, "{name}: {snr:.1} dB");

        // Before the first seam the two decodes are the same stream.
        assert_eq!(window(&fixed, 0..6), window(&old, 0..6), "{name}");
    }
}

/// Mono output across mono → stereo seams: packets 11–12 of each
/// capture (the first two stereo packets after a mono run).
#[test]
fn mono_output_matches_the_reference_across_stereo_packets() {
    let want = pcm_i16(include_bytes!("fixtures/channel-seams-mono.expected48.pcm"));
    let per_capture = want.len() / SEAMS.len();
    for (k, (name, bits)) in SEAMS.iter().enumerate() {
        let packets = capture(bits);
        let want = &want[k * per_capture..(k + 1) * per_capture];
        let fixed = decode(&packets, Layout::Fixed(1));
        let (max, snr) = compare(want, &window(&fixed, 11..13));
        let old = decode(&packets, Layout::PerPacket(1));
        let (old_max, old_snr) = compare(want, &window(&old, 11..13));
        eprintln!(
            "{name}: fixed mono {max} LSB / {snr:.1} dB; \
             per packet averaged {old_max} LSB / {old_snr:.1} dB"
        );
        assert!(max <= 1, "{name}: {max} LSB off the reference");
        assert!(snr >= 75.0, "{name}: {snr:.1} dB");
    }
}

/// Loss concealment in a mono run of a stereo decode: the reference
/// conceals on both output channels (the noise branch draws noise per
/// channel). `cv01` cut to 180 packets, 2.5 ms mono FB CELT packets
/// 160–165 (four pitch-extended frames, two noise frames) and 170
/// lost, compared over packets 155–179.
#[test]
fn stereo_output_conceals_mono_runs_like_the_reference() {
    let mut packets = capture(include_bytes!("fixtures/conformance/cv01-celt-modes.bit"));
    packets.truncate(180);
    for k in [160usize, 161, 162, 163, 164, 165, 170] {
        assert_eq!(packets[k].0[0] & 4, 0, "packet {k} is mono");
        packets[k].0.clear();
    }
    let want = pcm_i16(include_bytes!("fixtures/cv01-loss.expected48.pcm"));
    let fixed = decode(&packets, Layout::Fixed(2));
    let (max, snr) = compare(&want, &window(&fixed, 155..180));
    let (run_max, run_snr) = compare(&want[5 * 240..11 * 240], &window(&fixed, 160..166));
    let old = decode(&packets, Layout::PerPacket(2));
    let (old_max, old_snr) = compare(&want, &window(&old, 155..180));
    eprintln!(
        "cv01 loss: fixed stereo {max} LSB / {snr:.1} dB (lost run {run_max} LSB / \
         {run_snr:.1} dB); per packet {old_max} LSB / {old_snr:.1} dB"
    );
    assert!(snr >= 80.0, "window {snr:.1} dB");
    assert!(max <= 4, "window {max} LSB");
    // The concealment fades out, hence the lower SNR at the same error.
    assert!(run_snr >= 60.0, "lost run {run_snr:.1} dB");
}

/// A stream whose packets all match the fixed layout decodes exactly as
/// without it, on every path (i16, float, concealment).
#[test]
fn matching_layout_is_bit_identical_to_per_packet_output() {
    let cases: [(&[u8], ChannelMapping); 3] = [
        (
            include_bytes!("fixtures/conformance/cv12-lowdelay-cvbr.bit"),
            ChannelMapping::Stereo,
        ),
        (
            include_bytes!("fixtures/conformance/cv11-audio-cbr-lowrate.bit"),
            ChannelMapping::Mono,
        ),
        (
            include_bytes!("fixtures/loss-hybrid.bits"),
            ChannelMapping::Mono,
        ),
    ];
    for (bits, layout) in cases {
        let packets = capture(bits);
        let mut plain = OpusDecoder::new();
        let mut fixed = OpusDecoder::new();
        fixed.set_output_channels(Some(layout));
        assert_eq!(fixed.output_channels(), Some(layout));
        for (i, (p, _)) in packets.iter().enumerate() {
            if p.is_empty() || i % 7 == 3 {
                // Every seventh packet (and the lost ones) concealed.
                assert_eq!(plain.conceal_loss(), fixed.conceal_loss(), "packet {i}");
                continue;
            }
            if i % 2 == 0 {
                let a = plain.decode_packet(p).unwrap();
                let b = fixed.decode_packet(p).unwrap();
                assert_eq!(a, b, "packet {i}");
            } else {
                let a = plain.decode_packet_f32(p).unwrap();
                let b = fixed.decode_packet_f32(p).unwrap();
                assert_eq!(a, b, "packet {i}");
            }
        }
    }
}

/// Every output of a fixed-layout decoder carries its channel count:
/// decoded, float, concealed and FEC-recovered audio alike; `None`
/// restores per-packet output and the setting survives `reset`.
#[test]
fn every_output_carries_the_fixed_channel_count() {
    let packets = capture(include_bytes!("fixtures/channel-seams-hybrid.bits"));
    for (layout, n) in [(ChannelMapping::Stereo, 2u8), (ChannelMapping::Mono, 1)] {
        let mut dec = OpusDecoder::with_channels(layout);
        assert_eq!(dec.output_channels(), Some(layout));
        for (i, (p, _)) in packets.iter().enumerate() {
            let a = dec.decode_packet(p).unwrap();
            assert_eq!(a.channels, n);
            assert_eq!(a.pcm.len(), 480 * usize::from(n), "packet {i}");
            let f = dec.conceal_loss_f32();
            assert_eq!((f.channels, f.pcm.len()), (n, 480 * usize::from(n)));
            let r = dec.decode_packet_fec(p).unwrap();
            assert_eq!((r.channels, r.pcm.len()), (n, 480 * usize::from(n)));
        }
        dec.reset();
        assert_eq!(dec.output_channels(), Some(layout));
        dec.set_output_channels(None);
        assert_eq!(dec.output_channels(), None);
        let a = dec.decode_packet(&packets[7].0).unwrap();
        assert_eq!(a.channels, 1, "per-packet output of a mono packet");
    }
}

/// The registry decoder knows the stream's channel count and decodes
/// onto it: a mixed stream through it is the fixed-layout decode.
#[cfg(feature = "registry")]
#[test]
fn registry_decoder_uses_the_stream_layout() {
    use oxideav_core::{CodecId, CodecParameters, Frame, Packet, SampleFormat, TimeBase};
    let packets = capture(include_bytes!("fixtures/channel-seams-celt.bits"));
    for channels in [2u16, 1] {
        let mut p = CodecParameters::audio(CodecId::new("opus"));
        p.channels = Some(channels);
        p.sample_rate = Some(48_000);
        p.sample_format = Some(SampleFormat::S16);
        let mut dec = oxideav_opus::registry::make_decoder(&p).expect("decoder");
        let mut got = Vec::new();
        for (payload, _) in &packets {
            dec.send_packet(&Packet::new(0, TimeBase::new(1, 48_000), payload.clone()))
                .expect("decode");
            while let Ok(Frame::Audio(f)) = dec.receive_frame() {
                got.extend(pcm_i16(&f.data[0]));
            }
        }
        let mut want = OpusDecoder::with_channels(if channels == 2 {
            ChannelMapping::Stereo
        } else {
            ChannelMapping::Mono
        });
        let want: Vec<i16> = packets
            .iter()
            .flat_map(|(p, _)| want.decode_packet(p).unwrap().pcm)
            .collect();
        assert_eq!(got, want, "{channels} channels");
    }
}
