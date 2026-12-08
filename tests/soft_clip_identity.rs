//! The output soft clipper's promise: 16-bit output that stays within
//! full scale is bit-identical with soft clipping on or off, and only
//! the samples within a gain dip's half-width (2 ms) of an over change.
//!
//! The hard-clipped output is the RFC 6716 Appendix A listing's
//! rounding of its single-precision signal (layer sums and §4.5
//! cross-fades on the unrounded signal, one `floor(x + 0.5)`), so on a
//! stream that never clips the soft-clipped output is bit-exact against
//! the reference too.
//!
//! Every committed fixture is decoded both ways at 48 and 16 kHz, onto
//! a fixed mono and a fixed stereo output, through the plain decode
//! loop, the `opus_demo -inbandfec` loop (a lost packet recovered from
//! the next packet's LBRR data, or concealed) and, on top of the
//! captures' own losses, a synthetic loss pattern. On a fixture whose
//! hard-clipped output never touches the rails the two outputs must be
//! equal; otherwise every sample farther than the half-width from a
//! sample on the rails must be.

use oxideav_opus::{ChannelMapping, FecDecodeStatus, MultistreamDecoder, OpusDecoder, OpusHead};

/// Payload per demo-capture entry; an empty payload is a lost packet.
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

/// The packets of an Ogg stream (header packets included).
fn ogg_packets(data: &[u8]) -> Vec<Vec<u8>> {
    let mut off = 0usize;
    let mut packets = Vec::new();
    let mut cur = Vec::new();
    while off + 27 <= data.len() {
        assert_eq!(&data[off..off + 4], b"OggS");
        let nseg = data[off + 26] as usize;
        let mut p = off + 27 + nseg;
        for &s in &data[off + 27..off + 27 + nseg] {
            cur.extend_from_slice(&data[p..p + s as usize]);
            p += s as usize;
            if s < 255 {
                packets.push(std::mem::take(&mut cur));
            }
        }
        off = p;
    }
    packets
}

/// How lost packets are handled.
#[derive(Clone, Copy, Debug)]
enum Loop {
    /// Lost packets concealed.
    Plain,
    /// The `opus_demo -inbandfec` loop.
    Fec,
}

/// Decode `packets` (empty = lost) with soft clipping `soft`.
fn decode(packets: &[Vec<u8>], rate: u32, channels: u8, how: Loop, soft: bool) -> Vec<i16> {
    let mut dec = OpusDecoder::with_output_rate(rate).unwrap();
    dec.set_output_channels(Some(if channels == 2 {
        ChannelMapping::Stereo
    } else {
        ChannelMapping::Mono
    }));
    dec.set_soft_clip(soft);
    let mut pcm = Vec::new();
    for (i, p) in packets.iter().enumerate() {
        if !p.is_empty() {
            match dec.decode_packet(p) {
                Ok(a) => pcm.extend_from_slice(&a.pcm),
                Err(_) => pcm.extend_from_slice(&dec.conceal_loss().pcm),
            }
            continue;
        }
        let next = packets.get(i + 1).filter(|n| !n.is_empty());
        let rec = match (how, next) {
            (Loop::Fec, Some(n)) => dec.decode_packet_fec(n).ok(),
            _ => None,
        };
        match rec {
            Some(r) if r.status == FecDecodeStatus::Recovered => pcm.extend_from_slice(&r.pcm),
            _ => pcm.extend_from_slice(&dec.conceal_loss().pcm),
        }
    }
    pcm
}

/// Compare a soft-clipped decode against the hard-clipped one; returns
/// whether the stream touched the rails.
fn check(name: &str, hard: &[i16], soft: &[i16], channels: usize, rate: u32) -> bool {
    assert_eq!(hard.len(), soft.len(), "{name}: length");
    let frames = hard.len() / channels;
    let rail = |s: i16| s == i16::MAX || s == i16::MIN;
    let overs: Vec<usize> = (0..frames)
        .filter(|&i| {
            hard[i * channels..(i + 1) * channels]
                .iter()
                .any(|&s| rail(s))
        })
        .collect();
    if overs.is_empty() {
        if let Some(k) = (0..hard.len()).find(|&k| hard[k] != soft[k]) {
            panic!(
                "{name}: in-range output differs at {k} ({} hard, {} soft)",
                hard[k], soft[k]
            );
        }
        return false;
    }
    // Samples farther than the dip half-width from any sample on the
    // rails are untouched.
    let half = (rate as usize * 2 / 1000).max(1);
    let mut near = vec![false; frames];
    for &i in &overs {
        for n in &mut near[i.saturating_sub(half)..(i + half + 1).min(frames)] {
            *n = true;
        }
    }
    for i in (0..frames).filter(|&i| !near[i]) {
        for c in 0..channels {
            let k = i * channels + c;
            assert_eq!(hard[k], soft[k], "{name}: sample {k} far from any over");
        }
    }
    true
}

/// Drop every `n`-th packet (from the second) on top of the stream's
/// own losses.
fn with_losses(packets: &[Vec<u8>], n: usize) -> Vec<Vec<u8>> {
    packets
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if i % n == n - 1 {
                Vec::new()
            } else {
                p.clone()
            }
        })
        .collect()
}

fn run(name: &str, packets: &[Vec<u8>]) -> usize {
    let mut clipping = 0;
    for rate in [48_000, 16_000] {
        for channels in [1u8, 2] {
            for (lossy, stream) in [(false, packets.to_vec()), (true, with_losses(packets, 7))] {
                for how in [Loop::Plain, Loop::Fec] {
                    let hard = decode(&stream, rate, channels, how, false);
                    let soft = decode(&stream, rate, channels, how, true);
                    let tag = format!("{name} {rate} Hz {channels} ch lossy={lossy} {how:?}");
                    clipping += usize::from(check(&tag, &hard, &soft, channels as usize, rate));
                }
            }
        }
    }
    clipping
}

macro_rules! captures {
    ($($f:literal),* $(,)?) => {
        [$((($f), capture(include_bytes!(concat!("fixtures/", $f))))),*]
    };
}

macro_rules! oggs {
    ($($f:literal),* $(,)?) => {
        [$((($f), ogg_packets(include_bytes!(concat!("fixtures/", $f)))[2..].to_vec())),*]
    };
}

#[test]
fn demo_captures_soft_clip_identity() {
    let fixtures = captures!(
        "cbr-hybrid-to-celt-mono.bits",
        "cbr-hybrid-to-celt-stereo.bits",
        "cbr-silkwb-to-celt-stereo.bits",
        "celt-plc-burst.bits",
        "celt-plc-lpc-order.bits",
        "celt-to-silk-mono.bits",
        "celt-to-silk-stereo.bits",
        "channel-seams-celt.bits",
        "channel-seams-hybrid.bits",
        "channel-seams-silk.bits",
        "dtx-refenc-voice-silence.bits",
        "fec-celt-to-hybrid.bits",
        "fec-celt-to-silk-stereo.bits",
        "fec-hybrid-bandwidth.bits",
        "fec-hybrid-to-celt.bits",
        "fec-hybrid-two-frame-carrier.bits",
        "fec-lbrr-celt-to-silk.bits",
        "fec-lbrr-hybrid.bits",
        "fec-lbrr-partial-mono.bits",
        "fec-lbrr-partial-stereo.bits",
        "fec-lbrr-stereo-side.bits",
        "fec-silk-to-hybrid-stereo.bits",
        "fec-silk40-stereo-no-lbrr.bits",
        "hybrid-to-celt-fill.bits",
        "loss-celt-burst.bits",
        "loss-celt.bits",
        "loss-hybrid.bits",
        "loss-silkwb.bits",
        "rfc8251-stereo-switch.bits",
        "silk-fec-seam.bits",
        "silk-loss-gain-clamp.bits",
        "silk-loss-seam-interp.bits",
        "silk-loss-to-celt.bits",
        "silk-loss-voiced-unvoiced.bits",
        "switch-celt-to-silkwb.bits",
        "switch-hybrid-to-celt.bits",
        "switch-hybrid-to-silkwb.bits",
        "switch-silknb-to-silkwb.bits",
        "switch-silkwb-to-celt.bits",
        "switch-silkwb-to-silknb.bits",
    );
    for (name, packets) in &fixtures {
        let clipping = run(name, packets);
        eprintln!("{name}: {clipping} clipping decodes");
    }
}

#[test]
fn conformance_vectors_soft_clip_identity() {
    let fixtures = captures!(
        "conformance/cv01-celt-modes.bit",
        "conformance/cv02-celt-hq.bit",
        "conformance/cv03-silk-nb-modes.bit",
        "conformance/cv04-silk-mb-modes.bit",
        "conformance/cv05-silk-wb-modes.bit",
        "conformance/cv06-hybrid-swb-modes.bit",
        "conformance/cv07-hybrid-fb-modes.bit",
        "conformance/cv08-voip-sweep.bit",
        "conformance/cv09-audio-sweep.bit",
        "conformance/cv10-voip-mono-fec-dtx.bit",
        "conformance/cv11-audio-cbr-lowrate.bit",
        "conformance/cv12-lowdelay-cvbr.bit",
    );
    for (name, packets) in &fixtures {
        let clipping = run(name, packets);
        eprintln!("{name}: {clipping} clipping decodes");
    }
}

/// On a vector that never clips, the default (soft-clipping) decoder is
/// bit-exact against the reference decode: the 48 kHz stereo `.dec`.
#[test]
fn conformance_vectors_soft_clip_bit_exact_when_in_range() {
    macro_rules! vectors {
        ($($f:literal),* $(,)?) => {
            [$((
                $f,
                capture(include_bytes!(concat!("fixtures/conformance/", $f, ".bit"))),
                include_bytes!(concat!("fixtures/conformance/", $f, ".dec")).as_slice(),
            )),*]
        };
    }
    let mut exact = 0;
    for (name, packets, dec) in vectors!(
        "cv01-celt-modes",
        "cv02-celt-hq",
        "cv03-silk-nb-modes",
        "cv04-silk-mb-modes",
        "cv05-silk-wb-modes",
        "cv06-hybrid-swb-modes",
        "cv07-hybrid-fb-modes",
        "cv08-voip-sweep",
        "cv09-audio-sweep",
        "cv10-voip-mono-fec-dtx",
        "cv11-audio-cbr-lowrate",
        "cv12-lowdelay-cvbr",
    ) {
        let want: Vec<i16> = dec
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect();
        if want.iter().any(|&s| s == i16::MAX || s == i16::MIN) {
            continue;
        }
        let mut d = OpusDecoder::new();
        assert!(d.soft_clip());
        let mut got = Vec::new();
        for p in &packets {
            let a = d.decode_packet(p).expect("decodes");
            got.extend_from_slice(&a.into_channels(2).pcm);
        }
        assert!(got == want, "{name}: soft-clipped decode differs");
        exact += 1;
    }
    assert!(exact >= 8, "only {exact} in-range vectors");
}

#[test]
fn ogg_streams_soft_clip_identity() {
    let fixtures = oggs!(
        "celt-2.5ms-low-latency.opus",
        "celt-fb-stereo-128kbps.opus",
        "code-0-single-frame.opus",
        "code-1-two-equal-frames.opus",
        "code-2-two-different-frames.opus",
        "code-3-arbitrary-frames-with-padding.opus",
        "fec-on.opus",
        "hybrid-fb-mono-28kbps.opus",
        "mode-switching.opus",
        "pair-mono-48k-64kbps.opus",
        "pair-stereo-48k-64kbps.opus",
        "silence-low-bitrate.opus",
        "silk-mb-60ms-mono-20kbps.opus",
        "silk-nb-mono-16kbps.opus",
        "silk-wb-stereo-20kbps.opus",
    );
    let mut clipping = 0;
    for (name, packets) in &fixtures {
        let c = run(name, packets);
        eprintln!("{name}: {c} clipping decodes");
        clipping += c;
    }
    // The far-from-overs check must have had something to bite on.
    assert!(clipping > 0, "no clipping fixture exercised");
}

/// The multistream decoder hands the guarantee through: each stream's
/// decoder soft clips its own output.
#[test]
fn multistream_soft_clip_identity() {
    let raw = ogg_packets(include_bytes!("fixtures/multistream-5.1.opus"));
    let head = OpusHead::parse(&raw[0]).expect("OpusHead");
    for rate in [48_000, 16_000] {
        for lossy in [false, true] {
            let decode = |soft: bool| {
                let mut ms = MultistreamDecoder::from_head_with_output_rate(&head, rate).unwrap();
                ms.set_soft_clip(soft);
                let mut pcm = Vec::new();
                for (i, p) in raw[2..].iter().enumerate() {
                    let a = if lossy && i % 7 == 6 {
                        ms.conceal_loss()
                    } else {
                        ms.decode_packet(p).expect("decodes")
                    };
                    pcm.extend_from_slice(&a.pcm);
                }
                pcm
            };
            let (hard, soft) = (decode(false), decode(true));
            let ch = usize::from(head.channel_count);
            check(
                &format!("multistream-5.1 {rate} Hz lossy={lossy}"),
                &hard,
                &soft,
                ch,
                rate,
            );
        }
    }
}

/// The registry decoder's `soft-clip` option gives the same guarantee,
/// on its plain 16-bit path and on the float path an output gain takes.
#[cfg(feature = "registry")]
#[test]
fn registry_soft_clip_identity() {
    use oxideav_core::{
        CodecId, CodecOptions, CodecParameters, Frame, Packet, SampleFormat, TimeBase,
    };
    let decode = |raw: &[Vec<u8>], head: &[u8], soft: bool| {
        let mut p = CodecParameters::audio(CodecId::new("opus"));
        p.extradata = head.to_vec();
        p.sample_format = Some(SampleFormat::S16);
        p.options = CodecOptions::new().set("soft-clip", if soft { "true" } else { "false" });
        let mut dec = oxideav_opus::registry::make_decoder(&p).expect("decoder");
        let mut out = Vec::new();
        for d in &raw[2..] {
            dec.send_packet(&Packet::new(0, TimeBase::new(1, 48_000), d.clone()))
                .expect("decode");
            while let Ok(Frame::Audio(f)) = dec.receive_frame() {
                out.extend_from_slice(&f.data[0]);
            }
        }
        out
    };
    for stream in [
        include_bytes!("fixtures/code-0-single-frame.opus").as_slice(),
        include_bytes!("fixtures/pair-mono-48k-64kbps.opus").as_slice(),
        include_bytes!("fixtures/silk-wb-stereo-20kbps.opus").as_slice(),
    ] {
        let raw = ogg_packets(stream);
        for gain in [0i16, -3 * 256] {
            let mut head = raw[0].clone();
            head[16..18].copy_from_slice(&gain.to_le_bytes());
            let hard = decode(&raw, &head, false);
            let rails = hard
                .as_chunks::<2>()
                .0
                .iter()
                .any(|c| matches!(i16::from_le_bytes(*c), i16::MAX | i16::MIN));
            assert!(!rails, "fixture must stay within full scale");
            assert!(hard == decode(&raw, &head, true), "gain {gain}");
        }
    }
}
