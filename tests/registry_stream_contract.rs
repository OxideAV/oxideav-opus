//! What a container muxer relies on from the registry encoder, and
//! what a pipeline relies on from both adapters:
//!
//! * every packet is flagged as a random-access point (an Opus packet
//!   refers to no specific earlier packet; convergence after a seek is
//!   the RFC 7845 §4.6 pre-roll's job);
//! * timestamps and durations count 48 kHz samples whatever the input
//!   rate, start where the first input frame starts, and add up to
//!   exactly pre-skip + source length (RFC 7845 §4.4 end trimming);
//! * `output_params` carries the RFC 7845 §5.1 identification header;
//! * every advertised input sample layout encodes, the 16-bit ones
//!   bit-identically to each other and the wider ones without a
//!   16-bit rounding step;
//! * hostile float input (NaN, infinities, far out of range) is safe;
//! * option keys of other namespaces are not this encoder's business;
//! * the decoder's float layouts carry the unquantised float decode
//!   (within the 16-bit rounding of the S16 output, never clipped),
//!   and its `soft-clip` option switches the 16-bit soft clipper.

use oxideav_core::{
    AudioFrame, CodecId, CodecOptions, CodecParameters, Encoder, Frame, GaplessInfo, Packet,
    RuntimeContext, SampleFormat, TimeBase,
};
use oxideav_opus::opus_head::OpusHead;
use oxideav_opus::registry::{
    DECODER_OUTPUT_FORMATS, ENCODER_INPUT_FORMATS, SEEK_PRE_ROLL_SAMPLES, make_decoder,
    make_encoder,
};

fn params(channels: u16, rate: u32, format: SampleFormat) -> CodecParameters {
    let mut p = CodecParameters::audio(CodecId::new("opus"));
    p.channels = Some(channels);
    p.sample_rate = Some(rate);
    p.sample_format = Some(format);
    p
}

/// A deterministic music-like test signal in floating point
/// (harmonic partials with slow amplitude movement plus a little
/// noise), `channels` interleaved, peak about 0.5.
fn signal(rate: u32, channels: usize, n: usize) -> Vec<f64> {
    let mut seed = 0x2545_F491u32;
    let mut out = Vec::with_capacity(n * channels);
    for i in 0..n {
        let t = i as f64 / f64::from(rate);
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let noise = (f64::from(seed >> 8) / 8_388_608.0 - 1.0) * 0.01;
        for c in 0..channels {
            let f0 = 196.0 * (1.0 + 0.5 * c as f64);
            let env = 0.6 + 0.4 * (std::f64::consts::TAU * 1.5 * t).sin();
            let mut v = 0.0;
            for (h, a) in [(1.0, 0.25), (2.0, 0.12), (3.0, 0.08), (5.0, 0.04)] {
                if f0 * h < f64::from(rate) * 0.45 {
                    v += a * (std::f64::consts::TAU * f0 * h * t).sin();
                }
            }
            out.push(env * v + noise);
        }
    }
    out
}

/// Lay interleaved floating-point samples (±1.0) out as the planes of
/// `format`. 16-bit and narrower layouts round to the layout's grid.
fn planes(x: &[f64], channels: usize, format: SampleFormat) -> Vec<Vec<u8>> {
    let enc = |v: f64, dst: &mut Vec<u8>| match format {
        SampleFormat::U8 | SampleFormat::U8P => {
            dst.push(((v * 128.0).round().clamp(-128.0, 127.0) + 128.0) as u8);
        }
        SampleFormat::S8 => dst.push((v * 128.0).round().clamp(-128.0, 127.0) as i8 as u8),
        SampleFormat::S16 | SampleFormat::S16P => {
            dst.extend_from_slice(&((v * 32_768.0).round() as i16).to_le_bytes());
        }
        SampleFormat::S24 => {
            let q = (v * 8_388_608.0).round() as i32;
            dst.extend_from_slice(&q.to_le_bytes()[..3]);
        }
        SampleFormat::S32 | SampleFormat::S32P => {
            dst.extend_from_slice(&((v * 2_147_483_648.0).round() as i32).to_le_bytes());
        }
        SampleFormat::F32 | SampleFormat::F32P => dst.extend_from_slice(&(v as f32).to_le_bytes()),
        SampleFormat::F64 | SampleFormat::F64P => dst.extend_from_slice(&v.to_le_bytes()),
        other => panic!("layout {other:?} not covered by this test"),
    };
    if format.is_planar() {
        (0..channels)
            .map(|c| {
                let mut p = Vec::new();
                for v in x.iter().skip(c).step_by(channels) {
                    enc(*v, &mut p);
                }
                p
            })
            .collect()
    } else {
        let mut p = Vec::new();
        for v in x {
            enc(*v, &mut p);
        }
        vec![p]
    }
}

fn drain(enc: &mut dyn Encoder) -> Vec<Packet> {
    let mut out = Vec::new();
    while let Ok(p) = enc.receive_packet() {
        out.push(p);
    }
    out
}

/// Encode `x` (interleaved, ±1.0) in `format`, fed in uneven chunks.
fn encode(
    p: &CodecParameters,
    x: &[f64],
    first_pts: Option<i64>,
) -> (Vec<Packet>, CodecParameters) {
    let channels = usize::from(p.channels.unwrap());
    let format = p.sample_format.unwrap();
    let mut enc = make_encoder(p).expect("encoder");
    let mut packets = Vec::new();
    let total = x.len() / channels;
    let mut at = 0usize;
    let mut step = 0usize;
    while at < total {
        let n = [441usize, 1, 960, 37, 2_048][step % 5].min(total - at);
        step += 1;
        enc.send_frame(&Frame::Audio(AudioFrame {
            samples: n as u32,
            pts: first_pts.map(|b| b + at as i64),
            data: planes(&x[at * channels..(at + n) * channels], channels, format),
        }))
        .expect("send_frame");
        packets.extend(drain(enc.as_mut()));
        at += n;
    }
    enc.flush().expect("flush");
    packets.extend(drain(enc.as_mut()));
    assert!(matches!(
        enc.receive_packet(),
        Err(oxideav_core::Error::Eof)
    ));
    (packets, enc.output_params().clone())
}

/// Decode `packets` with the stream's identification header, in
/// `format`; returns the planes of all frames concatenated.
fn decode(
    packets: &[Packet],
    extradata: &[u8],
    format: SampleFormat,
) -> (Vec<Vec<u8>>, CodecParameters) {
    let mut p = CodecParameters::audio(CodecId::new("opus"));
    p.extradata = extradata.to_vec();
    p.sample_format = Some(format);
    let mut dec = make_decoder(&p).expect("decoder");
    let mut out: Vec<Vec<u8>> = Vec::new();
    for pk in packets {
        dec.send_packet(pk).expect("decode");
        while let Ok(Frame::Audio(f)) = dec.receive_frame() {
            if out.is_empty() {
                out = vec![Vec::new(); f.data.len()];
            }
            for (dst, src) in out.iter_mut().zip(&f.data) {
                dst.extend_from_slice(src);
            }
        }
    }
    let shape = dec.output_params().expect("decoder states its output");
    (out, shape)
}

fn s16(plane: &[u8]) -> Vec<i16> {
    plane
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}

/// SNR (dB) of the decoded 48 kHz stream against the source, after
/// the stream's own trim (the decoder adapter already dropped the
/// pre-skip), over a window clear of the start-up.
fn snr_vs_source(x: &[f64], decoded: &[i16]) -> f64 {
    let (mut sig, mut err) = (0f64, 0f64);
    for i in 4_800..x.len().min(decoded.len()) {
        let want = x[i] * 32_768.0;
        let e = f64::from(decoded[i]) - want;
        sig += want * want;
        err += e * e;
    }
    10.0 * (sig / err.max(1e-9)).log10()
}

#[test]
fn every_packet_is_a_random_access_point() {
    for (opts, label) in [
        (CodecOptions::new(), "default"),
        (CodecOptions::new().set("mode", "silk"), "silk"),
        (CodecOptions::new().set("mode", "hybrid"), "hybrid"),
        (CodecOptions::new().set("mode", "celt"), "celt"),
        (CodecOptions::new().set("dtx", "true"), "dtx"),
        (CodecOptions::new().set("cbr", "true"), "cbr"),
        (
            CodecOptions::new()
                .set("fec", "true")
                .set("packet-loss", "20"),
            "fec",
        ),
        (CodecOptions::new().set("frame-ms", "2.5"), "2.5 ms"),
        (CodecOptions::new().set("frame-ms", "60"), "60 ms"),
    ] {
        for channels in [1u16, 2] {
            let mut p = params(channels, 48_000, SampleFormat::S16);
            p.options = opts.clone();
            p.bit_rate = Some(32_000);
            // Signal, then silence (DTX markers and the flush packet
            // are packets like any other).
            let mut x = signal(48_000, usize::from(channels), 24_000);
            x.extend(std::iter::repeat_n(0.0, 48_000 * usize::from(channels)));
            let (packets, _) = encode(&p, &x, None);
            assert!(packets.len() >= 25, "{label}: {} packets", packets.len());
            let flagged = packets.iter().filter(|p| p.flags.keyframe).count();
            assert_eq!(flagged, packets.len(), "{label} ch{channels}");
            assert!(
                packets
                    .iter()
                    .all(|p| !p.flags.header && !p.flags.discard && !p.flags.corrupt),
                "{label}"
            );
        }
    }
}

#[test]
fn timing_counts_48k_samples_and_presents_exactly_the_source() {
    for rate in [8_000u32, 12_000, 16_000, 24_000, 48_000] {
        let factor = u64::from(48_000 / rate);
        for (frame_ms, frame) in [("2.5", 120i64), ("10", 480), ("20", 960), ("60", 2_880)] {
            // Lengths around packet boundaries, including a source
            // that ends exactly on one and a one-sample source.
            for n in [1usize, 479, 960, 1_000, 9_600, 12_345] {
                let mut p = params(1, rate, SampleFormat::S16);
                p.options = CodecOptions::new().set("frame-ms", frame_ms);
                let x = signal(rate, 1, n);
                let first_pts = 1_000i64;
                let (packets, out) = encode(&p, &x, Some(first_pts));
                let label = format!("{rate} Hz, {frame_ms} ms, {n} samples");

                let head = OpusHead::parse(&out.extradata).expect("OpusHead in extradata");
                assert_eq!(head.input_sample_rate, rate, "{label}");
                assert_eq!(head.channel_count, 1);
                assert_eq!(out.sample_rate, Some(48_000), "{label}");
                let pre_skip = u64::from(head.pre_skip);
                assert!(pre_skip >= 120, "{label}: pre-skip {pre_skip}");

                // Time base and monotonic, gap-free timestamps from
                // the first input frame's time on the 48 kHz scale.
                let mut expect_pts = first_pts * factor as i64;
                for (i, pk) in packets.iter().enumerate() {
                    assert_eq!(pk.time_base.0.num, 1, "{label}");
                    assert_eq!(pk.time_base.0.den, 48_000, "{label}");
                    assert_eq!(pk.pts, Some(expect_pts), "{label} packet {i}");
                    assert_eq!(pk.dts, pk.pts, "{label}");
                    let d = pk.duration.expect("duration");
                    if i + 1 < packets.len() {
                        assert_eq!(d, frame, "{label} packet {i}");
                    } else {
                        assert!(d > 0 && d <= frame, "{label} last duration {d}");
                    }
                    expect_pts += frame;
                }
                // Durations present exactly pre-skip + source.
                let presented: i64 = packets.iter().map(|p| p.duration.unwrap()).sum();
                let source48 = n as u64 * factor;
                assert_eq!(presented as u64, pre_skip + source48, "{label}");

                // Pre-skip and final padding both disappear on decode.
                let (pcm, shape) = decode(&packets, &out.extradata, SampleFormat::S16);
                let decoded = pcm[0].len() as u64 / 2;
                assert_eq!(decoded, source48, "{label}");
                assert_eq!(shape.sample_rate, Some(48_000));
                assert_eq!(shape.channels, Some(1));
                assert_eq!(shape.sample_format, Some(SampleFormat::S16));
            }
        }
    }
}

#[test]
fn single_packet_end_trim_scales_to_the_output_rate() {
    let p = params(2, 48_000, SampleFormat::S16);
    let (packets, out) = encode(&p, &signal(48_000, 2, 31), None);
    assert_eq!(packets.len(), 1);
    let mut p = params(2, 16_000, SampleFormat::F32P);
    p.extradata = out.extradata;
    let mut dec = make_decoder(&p).unwrap();
    dec.send_packet(&packets[0]).unwrap();
    let Frame::Audio(f) = dec.receive_frame().unwrap() else {
        panic!("expected audio");
    };
    // The 120-sample pre-skip and 31 source samples share a single
    // decoded packet. At 16 kHz the first 40 samples drop and 11 remain.
    assert_eq!(f.samples, 11);
    assert_eq!(f.data.len(), 2);
    assert!(f.data.iter().all(|plane| plane.len() == 11 * 4));

    // A packet wholly past the end still decodes, but emits no frame.
    dec.send_packet(&packets[0].clone().with_duration(0))
        .unwrap();
    assert!(matches!(
        dec.receive_frame(),
        Err(oxideav_core::Error::NeedMore)
    ));
}

#[test]
fn decoded_stream_is_aligned_to_the_source_after_pre_skip() {
    // With the declared pre-skip removed, the decoded audio lines up
    // with the source sample for sample (a wrong pre-skip shows as a
    // collapse of the waveform SNR).
    for rate in [8_000u32, 16_000, 48_000] {
        let n = rate as usize;
        let x = signal(rate, 1, n);
        let mut p = params(1, rate, SampleFormat::S16);
        p.bit_rate = Some(96_000);
        p.options = CodecOptions::new().set("mode", "celt");
        let (packets, out) = encode(&p, &x, None);
        let (pcm, _) = decode(&packets, &out.extradata, SampleFormat::S16);
        let decoded = s16(&pcm[0]);
        // The source on the 48 kHz timeline (the same generator).
        let x48 = signal_resampled(rate, n);
        let snr = snr_vs_source(&x48, &decoded);
        assert!(snr > 15.0, "{rate} Hz: aligned SNR {snr:.1} dB");
        let shifted = snr_vs_source(&x48[40..], &decoded);
        assert!(snr > shifted + 6.0, "{rate} Hz: {snr:.1} vs {shifted:.1}");
    }
}

#[test]
fn frames_keep_their_own_time_when_the_pre_skip_is_removed() {
    // A container puts the pre-skip before 0, so that the first sample
    // to present is at 0. The frame it comes in must say so, not repeat
    // the timestamp of samples it no longer has: a player that goes by
    // timestamps would drop as much real audio again.
    let p = params(2, 48_000, SampleFormat::S16);
    let x = signal(48_000, 2, 9_600);
    let (mut packets, out) = encode(&p, &x, Some(0));
    let skip = i64::from(OpusHead::parse(&out.extradata).expect("head").pre_skip);
    for (rate, base) in [
        (48_000, TimeBase::from_rate(48_000)),
        (16_000, TimeBase::from_rate(48_000)),
        (48_000, TimeBase::MILLIS),
    ] {
        for (at, pk) in packets.iter_mut().enumerate() {
            let pts = TimeBase::from_rate(48_000).rescale(at as i64 * 960 - skip, base);
            (pk.pts, pk.time_base) = (Some(pts), base);
        }
        let mut dp = CodecParameters::audio(CodecId::new("opus"));
        dp.extradata = out.extradata.clone();
        dp.sample_rate = Some(rate);
        let mut dec = make_decoder(&dp).expect("decoder");
        let mut end = 0;
        for pk in &packets {
            dec.send_packet(pk).expect("decode");
            while let Ok(Frame::Audio(f)) = dec.receive_frame() {
                let start = base.rescale(f.pts.expect("pts"), TimeBase::from_rate(rate));
                // To a tick of the container's clock.
                let tick = base.rescale(1, TimeBase::from_rate(rate)).max(1);
                assert!(
                    (start - end).abs() <= tick,
                    "{rate} Hz: {start} after {end}"
                );
                end += i64::from(f.samples);
            }
        }
        // Nor is the pre-skip the container knows about still to do.
        dp.gapless = GaplessInfo::new().with_priming(skip as u32);
        dp.merge_output_params(&dec.output_params().expect("shape"));
        assert_eq!(dp.gapless.priming, Some(0));
    }
    // A decoder built without an `OpusHead` trims nothing, so it leaves
    // the count the container states in force.
    let mut bare = CodecParameters::audio(CodecId::new("opus"));
    bare.channels = Some(2);
    let dec = make_decoder(&bare).expect("decoder");
    bare.gapless = GaplessInfo::new().with_priming(skip as u32);
    bare.merge_output_params(&dec.output_params().expect("shape"));
    assert_eq!(bare.gapless.priming, Some(skip as u32));
}

/// The deterministic part of [`signal`] evaluated on the 48 kHz grid
/// (the noise term is omitted — it does not survive resampling
/// sample-for-sample and sits 30 dB down).
fn signal_resampled(rate: u32, n: usize) -> Vec<f64> {
    let m = (48_000 / rate) as usize;
    (0..n * m)
        .map(|i| {
            let t = i as f64 / 48_000.0;
            let env = 0.6 + 0.4 * (std::f64::consts::TAU * 1.5 * t).sin();
            let mut v = 0.0;
            for (h, a) in [(1.0, 0.25), (2.0, 0.12), (3.0, 0.08), (5.0, 0.04)] {
                if 196.0 * h < f64::from(rate) * 0.45 {
                    v += a * (std::f64::consts::TAU * 196.0 * h * t).sin();
                }
            }
            env * v
        })
        .collect()
}

#[test]
fn an_empty_stream_emits_no_packet() {
    let mut enc = make_encoder(&params(2, 48_000, SampleFormat::F32)).unwrap();
    enc.flush().unwrap();
    assert!(matches!(
        enc.receive_packet(),
        Err(oxideav_core::Error::Eof)
    ));
}

#[test]
fn seek_pre_roll_is_80_ms() {
    // RFC 7845 §4.6: "a decoder … SHOULD decode at least 3,840 samples
    // (80 ms) prior to the seek target".
    assert_eq!(SEEK_PRE_ROLL_SAMPLES, 3_840);
}

#[test]
fn every_advertised_input_layout_encodes_to_equivalent_quality() {
    let mut ctx = RuntimeContext::new();
    oxideav_opus::register(&mut ctx);
    for channels in [1usize, 2] {
        for rate in [48_000u32, 16_000] {
            let n = rate as usize;
            let x = signal(rate, channels, n);
            let x48: Vec<f64> = if rate == 48_000 {
                x.clone()
            } else {
                Vec::new()
            };
            let mut reference: Option<(Vec<Vec<u8>>, f64)> = None;
            for &format in ENCODER_INPUT_FORMATS {
                let mut p = params(channels as u16, rate, format);
                p.bit_rate = Some(64_000 * channels as u64);
                // The registry resolves an encoder for every layout
                // it advertises.
                assert!(ctx.codecs.first_encoder(&p).is_ok(), "{format:?}");
                let (packets, out) = encode(&p, &x, None);
                let label = format!("{format:?} ch{channels} {rate} Hz");
                let (pcm, _) = decode(&packets, &out.extradata, SampleFormat::S16);
                let decoded = s16(&pcm[0]);
                assert_eq!(decoded.len() % channels, 0);
                let bytes: Vec<Vec<u8>> = packets.iter().map(|p| p.data.to_vec()).collect();
                let snr = if rate == 48_000 {
                    snr_vs_source(&x48, &decoded)
                } else {
                    0.0
                };
                match format {
                    SampleFormat::S16 => reference = Some((bytes, snr)),
                    // Planar 16-bit is the same samples: same packets.
                    SampleFormat::S16P => {
                        assert_eq!(bytes, reference.as_ref().unwrap().0, "{label}");
                    }
                    // 8-bit layouts are much coarser input; they must
                    // encode and decode, nothing more is comparable.
                    SampleFormat::U8 | SampleFormat::U8P | SampleFormat::S8 => {
                        assert_eq!(bytes.len(), reference.as_ref().unwrap().0.len(), "{label}");
                    }
                    _ => {
                        let (ref_bytes, ref_snr) = reference.as_ref().unwrap();
                        assert_eq!(bytes.len(), ref_bytes.len(), "{label}");
                        if rate == 48_000 {
                            assert!(snr > 12.0, "{label}: {snr:.2} dB");
                            assert!(
                                (snr - ref_snr).abs() < 0.75,
                                "{label}: {snr:.2} dB vs S16 {ref_snr:.2} dB"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn float_input_of_16_bit_values_matches_the_integer_path_exactly() {
    // Floats that hold exactly the 16-bit values (v / 32768) must
    // produce the very packets the S16 path produces: the float entry
    // is the same coder, not an approximation of it.
    for rate in [48_000u32, 24_000] {
        let x: Vec<f64> = signal(rate, 2, rate as usize / 2)
            .iter()
            .map(|v| (v * 32_768.0).round() / 32_768.0)
            .collect();
        let (want, _) = encode(&params(2, rate, SampleFormat::S16), &x, None);
        for format in [
            SampleFormat::F32,
            SampleFormat::F32P,
            SampleFormat::F64,
            SampleFormat::F64P,
            SampleFormat::S32,
            SampleFormat::S32P,
            SampleFormat::S24,
        ] {
            let (got, _) = encode(&params(2, rate, format), &x, None);
            assert_eq!(got.len(), want.len());
            if rate == 48_000 {
                for (i, (a, b)) in got.iter().zip(&want).enumerate() {
                    assert_eq!(a.data, b.data, "{format:?} packet {i}");
                }
            }
        }
    }
}

#[test]
fn float_input_is_not_rounded_to_16_bits() {
    // A tone 0.3 of a 16-bit step in amplitude: every sample rounds
    // to zero as S16 (digital silence), but it is a real signal in
    // floating point and must reach the coder as one.
    let n = 48_000usize;
    let x: Vec<f64> = (0..n)
        .map(|i| 0.3 / 32_768.0 * (std::f64::consts::TAU * 1_000.0 * i as f64 / 48_000.0).sin())
        .collect();
    let mut p16 = params(1, 48_000, SampleFormat::S16);
    p16.options = CodecOptions::new()
        .set("mode", "celt")
        .set("signal-adaptive", "false");
    let mut pf = p16.clone();
    pf.sample_format = Some(SampleFormat::F32);
    let (silent, _) = encode(&p16, &x, None);
    let (float, _) = encode(&pf, &x, None);
    let bytes = |v: &[Packet]| v.iter().map(|p| p.data.len()).sum::<usize>();
    assert!(
        bytes(&float) > 4 * bytes(&silent),
        "float {} bytes vs silent {} bytes",
        bytes(&float),
        bytes(&silent)
    );
}

#[test]
fn hostile_float_input_is_safe() {
    for format in [
        SampleFormat::F32,
        SampleFormat::F32P,
        SampleFormat::F64,
        SampleFormat::F64P,
    ] {
        for channels in [1usize, 2] {
            for mode in ["auto", "silk", "hybrid", "celt"] {
                let n = 9_600usize;
                let mut x = signal(48_000, channels, n);
                for (i, v) in x.iter_mut().enumerate() {
                    match i % 97 {
                        0 => *v = f64::NAN,
                        13 => *v = f64::INFINITY,
                        29 => *v = f64::NEG_INFINITY,
                        41 => *v = 1.0e30,
                        59 => *v = -7.5,
                        73 => *v = f64::MIN_POSITIVE / 4.0, // subnormal
                        _ => {}
                    }
                }
                let mut p = params(channels as u16, 48_000, format);
                p.options = CodecOptions::new().set("mode", mode);
                p.bit_rate = Some(32_000);
                let (packets, out) = encode(&p, &x, None);
                assert!(!packets.is_empty());
                let (pcm, _) = decode(&packets, &out.extradata, SampleFormat::F32);
                // Float decode output is not clipped (a full-scale
                // input may overshoot ±1.0 a little) but stays finite
                // and sane.
                for b in pcm[0].as_chunks::<4>().0 {
                    let v = f32::from_le_bytes(*b);
                    assert!(v.is_finite() && v.abs() <= 4.0, "{v}");
                }
            }
        }
        // All-NaN input is silence: the same packets as zeros.
        let nan = vec![f64::NAN; 4_800];
        let zero = vec![0.0f64; 4_800];
        let p = params(1, 48_000, format);
        let (a, _) = encode(&p, &nan, None);
        let (b, _) = encode(&p, &zero, None);
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(&b) {
            assert_eq!(x.data, y.data, "{format:?}");
        }
    }
}

#[test]
fn direct_api_float_entry_matches_the_integer_entry() {
    use oxideav_opus::{Application, OpusDecoder, OpusEncoder};
    let x = signal(48_000, 2, 9_600);
    let ints: Vec<i16> = x.iter().map(|v| (v * 32_768.0).round() as i16).collect();
    let exact: Vec<f32> = ints.iter().map(|&v| f32::from(v) / 32_768.0).collect();
    let mut a = OpusEncoder::new(2, Application::Audio, 96_000).unwrap();
    let mut b = OpusEncoder::new(2, Application::Audio, 96_000).unwrap();
    let mut dec = OpusDecoder::new();
    for (fi, ff) in ints.chunks(1_920).zip(exact.chunks(1_920)) {
        let pa = a.encode_frame(fi).unwrap();
        let pb = b.encode_frame_f32(ff).unwrap();
        assert_eq!(pa, pb);
        assert_eq!(a.final_range(), b.final_range());
        dec.decode_packet(&pb).unwrap();
        assert_eq!(dec.final_range(), b.final_range());
    }
    // Wrong length and hostile values.
    assert!(b.encode_frame_f32(&[0.0; 7]).is_err());
    let bad = vec![f32::NAN; 1_920];
    let p = b.encode_frame_f32(&bad).unwrap();
    dec.decode_packet(&p).unwrap();
}

#[test]
fn decoder_delivers_every_advertised_output_layout() {
    let x = signal(48_000, 2, 9_600);
    let mut p = params(2, 48_000, SampleFormat::F32);
    p.bit_rate = Some(96_000);
    let (packets, out) = encode(&p, &x, None);
    let (want, _) = decode(&packets, &out.extradata, SampleFormat::S16);
    let want = s16(&want[0]);
    assert!(want.iter().any(|&v| v != 0));
    let mut fractional = 0usize;
    for &format in DECODER_OUTPUT_FORMATS {
        let (got, shape) = decode(&packets, &out.extradata, format);
        assert_eq!(shape.sample_format, Some(format));
        assert_eq!(got.len(), format.plane_count(2), "{format:?}");
        let width = format.bytes_per_sample();
        let per_plane = if format.is_planar() { 1 } else { 2 };
        for (c, plane) in got.iter().enumerate() {
            assert_eq!(plane.len(), want.len() / 2 * per_plane * width);
            for (i, b) in plane.chunks_exact(width).enumerate() {
                let w = if format.is_planar() {
                    want[i * 2 + c]
                } else {
                    want[i]
                };
                let v = match format {
                    SampleFormat::S16 | SampleFormat::S16P => {
                        f64::from(i16::from_le_bytes([b[0], b[1]]))
                    }
                    SampleFormat::S32 | SampleFormat::S32P => {
                        f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])) / 65_536.0
                    }
                    SampleFormat::F32 | SampleFormat::F32P => {
                        f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]])) * 32_768.0
                    }
                    _ => f64::from_le_bytes(b.try_into().unwrap()) * 32_768.0,
                };
                if matches!(format, SampleFormat::S16 | SampleFormat::S16P) {
                    assert_eq!(v, f64::from(w), "{format:?} plane {c} sample {i}");
                } else {
                    // The float and S32 layouts are the float decode,
                    // not a conversion of the 16-bit output: within its
                    // rounding (nothing in this signal clips).
                    assert!(
                        (v - f64::from(w)).abs() <= 0.5 + 1e-3,
                        "{format:?} plane {c} sample {i}: {v} vs {w}"
                    );
                    if v.fract() != 0.0 {
                        fractional += 1;
                    }
                }
            }
        }
    }
    assert!(fractional > 0, "float and S32 output carry sub-LSB detail");
    // Default stays interleaved S16; layouts outside the list refuse.
    let mut d = CodecParameters::audio(CodecId::new("opus"));
    d.extradata = out.extradata.clone();
    let dec = make_decoder(&d).unwrap();
    assert_eq!(
        dec.output_params().unwrap().sample_format,
        Some(SampleFormat::S16)
    );
    d.sample_format = Some(SampleFormat::U8);
    assert!(make_decoder(&d).is_err());
}

#[test]
fn malformed_frames_are_rejected_not_misread() {
    // Wrong plane count, wrong byte count.
    let mut enc = make_encoder(&params(2, 48_000, SampleFormat::F32P)).unwrap();
    let one_plane = Frame::Audio(AudioFrame {
        samples: 10,
        pts: None,
        data: vec![vec![0u8; 80]],
    });
    assert!(enc.send_frame(&one_plane).is_err());
    let short = Frame::Audio(AudioFrame {
        samples: 10,
        pts: None,
        data: vec![vec![0u8; 40], vec![0u8; 36]],
    });
    assert!(enc.send_frame(&short).is_err());
    let good = Frame::Audio(AudioFrame {
        samples: 10,
        pts: None,
        data: vec![vec![0u8; 40], vec![0u8; 40]],
    });
    assert!(enc.send_frame(&good).is_ok());
}

#[test]
fn foreign_namespaced_options_are_not_this_encoders_business() {
    let base = params(2, 48_000, SampleFormat::S16);
    // Container track records forwarded by a pipeline.
    let mut p = base.clone();
    p.options = CodecOptions::new()
        .set("mkv.codec_delay", "6500000")
        .set("mkv.seek_pre_roll", "80000000")
        .set("mp4.handler_name", "SoundHandler")
        .set("avi.strh.dwQuality", "0")
        .set("ogg.serial", "1234")
        .set("frame-ms", "10")
        .set("opus.dtx", "true");
    let enc = make_encoder(&p).expect("foreign namespaces are skipped");
    drop(enc);
    // …and they change nothing: same packets as without them.
    let x = signal(48_000, 2, 9_600);
    let mut own = base.clone();
    own.options = CodecOptions::new().set("frame-ms", "10").set("dtx", "true");
    let (a, _) = encode(&p, &x, None);
    let (b, _) = encode(&own, &x, None);
    assert_eq!(a.len(), b.len());
    assert!(a.iter().zip(&b).all(|(x, y)| x.data == y.data));
    assert_eq!(a[0].duration, Some(480));

    // Unknown keys of the encoder's own stay an error, bare or
    // under the codec's namespace; so do malformed values.
    for (k, v) in [
        ("no-such-knob", "1"),
        ("opus.no-such-knob", "1"),
        ("frame-ms", "banana"),
        ("opus.frame-ms", "7"),
        ("mode", "turbo"),
    ] {
        let mut bad = base.clone();
        bad.options = CodecOptions::new().set(k, v);
        assert!(make_encoder(&bad).is_err(), "{k}={v} must be refused");
    }
}

/// The clipping Hybrid fixture as registry packets plus its `OpusHead`.
fn loud_fixture() -> (Vec<Packet>, Vec<u8>) {
    ogg_fixture(include_bytes!("fixtures/hybrid-fb-mono-28kbps.opus"))
}

/// An Ogg Opus file's audio packets (as registry packets) and its
/// `OpusHead`.
fn ogg_fixture(data: &[u8]) -> (Vec<Packet>, Vec<u8>) {
    let mut off = 0usize;
    let mut raw: Vec<Vec<u8>> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    while off + 27 <= data.len() {
        let nseg = data[off + 26] as usize;
        let segtab = &data[off + 27..off + 27 + nseg];
        let mut p = off + 27 + nseg;
        for &s in segtab {
            cur.extend_from_slice(&data[p..p + s as usize]);
            p += s as usize;
            if s < 255 {
                raw.push(std::mem::take(&mut cur));
            }
        }
        off = p;
    }
    let head = raw[0].clone();
    let packets = raw[2..]
        .iter()
        .map(|d| Packet::new(0, TimeBase::new(1, 48_000), d.clone()))
        .collect();
    (packets, head)
}

fn decode_with(
    packets: &[Packet],
    head: &[u8],
    format: SampleFormat,
    opts: CodecOptions,
) -> Vec<u8> {
    let mut p = CodecParameters::audio(CodecId::new("opus"));
    p.extradata = head.to_vec();
    p.sample_format = Some(format);
    p.options = opts;
    let mut dec = make_decoder(&p).expect("decoder");
    let mut out = Vec::new();
    for pk in packets {
        dec.send_packet(pk).expect("decode");
        while let Ok(Frame::Audio(f)) = dec.receive_frame() {
            out.extend_from_slice(&f.data[0]);
        }
    }
    out
}

#[test]
fn soft_clip_decoder_option() {
    let (packets, head) = loud_fixture();
    let on = s16(&decode_with(
        &packets,
        &head,
        SampleFormat::S16,
        CodecOptions::new(),
    ));
    let off = s16(&decode_with(
        &packets,
        &head,
        SampleFormat::S16,
        CodecOptions::new().set("soft-clip", "false"),
    ));
    let off_ns = s16(&decode_with(
        &packets,
        &head,
        SampleFormat::S16,
        CodecOptions::new().set("opus.soft-clip", "false"),
    ));
    let on_explicit = s16(&decode_with(
        &packets,
        &head,
        SampleFormat::S16,
        CodecOptions::new().set("soft-clip", "true"),
    ));
    assert_eq!(on, on_explicit, "default is soft clipping");
    assert_eq!(off, off_ns, "the codec namespace addresses the decoder");
    assert_ne!(on, off, "the option reaches the decoder");
    let flat = |pcm: &[i16]| {
        pcm.windows(3)
            .filter(|w| w.iter().all(|&s| s == i16::MAX) || w.iter().all(|&s| s == i16::MIN))
            .count()
    };
    assert_eq!(flat(&on), 0);
    assert!(
        flat(&off) > 100,
        "hard saturation flat-tops: {}",
        flat(&off)
    );

    // The float layouts are never clipped, whatever the option says.
    let f_on = decode_with(&packets, &head, SampleFormat::F32, CodecOptions::new());
    let f_off = decode_with(
        &packets,
        &head,
        SampleFormat::F32,
        CodecOptions::new().set("soft-clip", "false"),
    );
    assert_eq!(f_on, f_off);
    let peak = f_on
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b).abs())
        .fold(0.0f32, f32::max);
    assert!(peak > 1.2, "float overs survive: {peak}");

    // Keys the decoder does not know are not its business (a pipeline
    // may share one bag); a malformed value for its own key is refused.
    let mut p = CodecParameters::audio(CodecId::new("opus"));
    p.extradata = head.clone();
    p.options = CodecOptions::new()
        .set("frame-ms", "10")
        .set("mkv.codec_delay", "1");
    assert!(make_decoder(&p).is_ok());
    p.options = CodecOptions::new().set("soft-clip", "banana");
    assert!(make_decoder(&p).is_err());

    // The registry advertises the decoder option.
    let mut ctx = RuntimeContext::new();
    oxideav_opus::register(&mut ctx);
    let schema = ctx
        .codecs
        .decoder_options_schema(&CodecId::new("opus"))
        .expect("decoder options declared");
    assert!(schema.iter().any(|f| f.name == "soft-clip"));
    let typed = oxideav_opus::OpusDecoderOptions::default().with_soft_clip(false);
    assert!(!typed.soft_clip);
}

/// RFC 7845 §5.1 output gain runs before the 16-bit conversion: on the
/// clipping fixture a +6 dB gain leaves no flat-topped run with the
/// soft clipper on, the integer output is the conversion of the gained
/// float output, and the float output is the ungained one scaled.
#[test]
fn output_gain_applies_before_clipping() {
    let (packets, head) = loud_fixture();
    let mut gained = head.clone();
    let gain: i16 = 6 * 256;
    gained[16..18].copy_from_slice(&gain.to_le_bytes());
    let scale = 10f64.powf(f64::from(gain) / (20.0 * 256.0));

    let f32s = |b: Vec<u8>| -> Vec<f32> {
        b.as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect()
    };
    let plain = f32s(decode_with(
        &packets,
        &head,
        SampleFormat::F32,
        CodecOptions::new(),
    ));
    let loud = f32s(decode_with(
        &packets,
        &gained,
        SampleFormat::F32,
        CodecOptions::new(),
    ));
    assert_eq!(plain.len(), loud.len());
    for (&a, &b) in plain.iter().zip(&loud) {
        assert!(
            (f64::from(a) * scale - f64::from(b)).abs() < 1e-5,
            "{a} {b}"
        );
    }

    let hard = s16(&decode_with(
        &packets,
        &gained,
        SampleFormat::S16,
        CodecOptions::new().set("soft-clip", "false"),
    ));
    let want: Vec<i16> = loud
        .iter()
        .map(|&v| (f64::from(v) * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
        .collect();
    assert_eq!(hard, want, "hard saturation of the gained signal");

    let soft = s16(&decode_with(
        &packets,
        &gained,
        SampleFormat::S16,
        CodecOptions::new(),
    ));
    let flat = |pcm: &[i16]| {
        pcm.windows(3)
            .filter(|w| w.iter().all(|&s| s == i16::MAX) || w.iter().all(|&s| s == i16::MIN))
            .count()
    };
    assert!(flat(&hard) > 100);
    assert_eq!(flat(&soft), 0, "soft clipping after the gain");
}

/// An empty packet on a multistream (mapped) stream is concealed and
/// queued like on a single stream, so the output timeline keeps its
/// length.
#[test]
fn empty_packet_on_multistream_keeps_the_timeline() {
    let (packets, head) = ogg_fixture(include_bytes!("fixtures/multistream-5.1.opus"));
    let full = decode_with(&packets, &head, SampleFormat::S16, CodecOptions::new());
    let mut lossy = packets.clone();
    lossy[5] = Packet::new(0, TimeBase::new(1, 48_000), Vec::new());
    for format in [SampleFormat::S16, SampleFormat::F32] {
        let got = decode_with(&lossy, &head, format, CodecOptions::new());
        assert_eq!(
            got.len() / format.bytes_per_sample(),
            full.len() / 2,
            "{format:?}: one concealed packet's worth of samples, not a gap"
        );
    }
}

fn s32s(b: &[u8]) -> Vec<i32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| i32::from_le_bytes(*c))
        .collect()
}

fn f32s(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

/// S32 is the float decode scaled by 2^31, rounded and saturated; for
/// SILK-only content (integer-native) it is exactly the 16-bit output
/// shifted left by 16 — the values the S32 layout carried when it was
/// derived from the 16-bit output.
#[test]
fn s32_output_is_the_float_decode_and_exact_for_silk() {
    // SILK-only: S32 == S16 << 16, bit for bit, on mono and stereo.
    for fixture in [
        &include_bytes!("fixtures/silk-mb-60ms-mono-20kbps.opus")[..],
        &include_bytes!("fixtures/silk-wb-stereo-20kbps.opus")[..],
    ] {
        let (packets, head) = ogg_fixture(fixture);
        let a = s16(&decode_with(
            &packets,
            &head,
            SampleFormat::S16,
            CodecOptions::new(),
        ));
        let b = s32s(&decode_with(
            &packets,
            &head,
            SampleFormat::S32,
            CodecOptions::new(),
        ));
        assert_eq!(a.len(), b.len());
        assert!(a.iter().any(|&v| v != 0));
        for (i, (&x, &y)) in a.iter().zip(&b).enumerate() {
            assert_eq!(i32::from(x) << 16, y, "sample {i}");
        }
    }

    // CELT content within full scale: S32 is the float output rounded
    // to 32 bits, carrying detail below the 16-bit step.
    let (packets, head) = ogg_fixture(include_bytes!("fixtures/celt-fb-stereo-128kbps.opus"));
    let f = f32s(&decode_with(
        &packets,
        &head,
        SampleFormat::F32,
        CodecOptions::new(),
    ));
    let s = s32s(&decode_with(
        &packets,
        &head,
        SampleFormat::S32,
        CodecOptions::new().set("soft-clip", "false"),
    ));
    assert_eq!(f.len(), s.len());
    let mut sub_lsb = 0usize;
    for (&v, &got) in f.iter().zip(&s) {
        let want = (f64::from(v) * 2_147_483_648.0).round() as i32;
        assert_eq!(got, want);
        if got & 0xFFFF != 0 {
            sub_lsb += 1;
        }
    }
    assert!(sub_lsb > s.len() / 2, "S32 keeps sub-16-bit detail");
}

/// S32 overs: with the soft clipper off they hard-saturate the float
/// signal; with it on (the default) no flat-topped run remains and
/// the overs land within full scale.
#[test]
fn s32_output_clipping_follows_the_soft_clip_option() {
    let (packets, head) = loud_fixture();
    let f = f32s(&decode_with(
        &packets,
        &head,
        SampleFormat::F32,
        CodecOptions::new(),
    ));
    let hard = s32s(&decode_with(
        &packets,
        &head,
        SampleFormat::S32,
        CodecOptions::new().set("soft-clip", "false"),
    ));
    let soft = s32s(&decode_with(
        &packets,
        &head,
        SampleFormat::S32,
        CodecOptions::new(),
    ));
    let want: Vec<i32> = f
        .iter()
        .map(|&v| {
            (f64::from(v) * 2_147_483_648.0)
                .round()
                .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
        })
        .collect();
    assert_eq!(hard, want, "hard saturation of the float signal");
    let flat = |pcm: &[i32]| {
        pcm.windows(3)
            .filter(|w| w.iter().all(|&s| s == i32::MAX) || w.iter().all(|&s| s == i32::MIN))
            .count()
    };
    assert!(flat(&hard) > 100, "hard saturation flat-tops");
    assert_eq!(flat(&soft), 0, "soft clipping on S32");
    // The largest over of the stream is pulled exactly onto full
    // scale (a smaller over next to a larger one sits inside it).
    let (peak_at, _) =
        f.iter().enumerate().fold(
            (0, 0f32),
            |m, (i, &v)| if v.abs() > m.1 { (i, v.abs()) } else { m },
        );
    assert!(f[peak_at].abs() > 1.0);
    let want_peak = if f[peak_at] > 0.0 { i32::MAX } else { i32::MIN };
    assert_eq!(soft[peak_at], want_peak);
    // The clipper only ever lowers magnitudes.
    for (&a, &b) in soft.iter().zip(&hard) {
        assert!(i64::from(a).abs() <= i64::from(b).abs());
    }
}

/// A multistream (mapped) stream takes the multistream float decode for
/// the float and S32 layouts: sub-16-bit detail on the CELT 5.1
/// fixture, the same samples as the direct float API, S32 its 2^31
/// scaling, and S16 unchanged.
#[test]
fn multistream_float_layouts_take_the_float_decode() {
    use oxideav_opus::MultistreamDecoder;
    let (packets, head) = ogg_fixture(include_bytes!("fixtures/multistream-5.1.opus"));
    let parsed = OpusHead::parse(&head).unwrap();
    let skip = usize::from(parsed.pre_skip) * 6;

    let mut float_dec = MultistreamDecoder::from_head(&parsed);
    let mut int_dec = MultistreamDecoder::from_head(&parsed);
    let mut want_f = Vec::new();
    let mut want_i = Vec::new();
    for p in &packets {
        want_f.extend(float_dec.decode_packet_f32(&p.data).unwrap().pcm);
        want_i.extend(int_dec.decode_packet(&p.data).unwrap().pcm);
    }
    // The packet API keeps the coded order (FL, FC, FR, RL, RR, LFE); the
    // adapter delivers `ChannelLayout::Surround51`.
    fn reordered<T: Copy>(coded: &[T]) -> Vec<T> {
        coded
            .as_chunks::<6>()
            .0
            .iter()
            .flat_map(|&[fl, fc, fr, rl, rr, lfe]| [fl, fr, fc, lfe, rl, rr])
            .collect()
    }
    let want_f = reordered(&want_f[skip..]);
    let want_i = reordered(&want_i[skip..]);

    let got_f = f32s(&decode_with(
        &packets,
        &head,
        SampleFormat::F32,
        CodecOptions::new(),
    ));
    assert_eq!(got_f, want_f, "F32 is the multistream float decode");
    let frac = got_f
        .iter()
        .filter(|&&v| (f64::from(v) * 32768.0).fract() != 0.0)
        .count();
    assert!(frac > got_f.len() / 2, "sub-LSB detail survives");

    let got_s32 = s32s(&decode_with(
        &packets,
        &head,
        SampleFormat::S32,
        CodecOptions::new(),
    ));
    let max = want_f.iter().fold(0f32, |m, v| m.max(v.abs()));
    assert!(max <= 1.0, "fixture stays within full scale");
    for (&v, &got) in want_f.iter().zip(&got_s32) {
        assert_eq!(got, (f64::from(v) * 2_147_483_648.0).round() as i32);
    }

    let got_s16 = s16(&decode_with(
        &packets,
        &head,
        SampleFormat::S16,
        CodecOptions::new(),
    ));
    assert_eq!(got_s16, want_i, "S16 stays the 16-bit decode");
}

/// RFC 8486: a family-3 stream is decoded through its demixing matrix,
/// even a single-stream one the plain decoder could otherwise take, and
/// an undefined mapping family is refused (§5.2).
#[test]
fn family3_extradata_applies_the_demixing_matrix() {
    let x = signal(48_000, 1, 48_000 / 5);
    let (packets, out) = encode(&params(1, 48_000, SampleFormat::S16), &x, Some(0));
    let (plain, _) = decode(&packets, &out.extradata, SampleFormat::S16);
    let head = OpusHead::parse(&out.extradata).unwrap();

    // Same header as family 3: C = 1, N = 1, M = 0, D = [−1].
    let mut fam3 = out.extradata[..18].to_vec();
    fam3.push(3);
    fam3.extend_from_slice(&[1, 0]);
    fam3.extend_from_slice(&(-32_768i16).to_le_bytes());
    let parsed = OpusHead::parse(&fam3).unwrap();
    assert_eq!(parsed.pre_skip, head.pre_skip);
    let (demixed, _) = decode(&packets, &fam3, SampleFormat::S16);
    let want: Vec<i16> = s16(&plain[0]).iter().map(|&v| v.saturating_neg()).collect();
    assert_eq!(s16(&demixed[0]), want);
    assert!(want.iter().any(|&v| v != 0));

    // Mapping family 4 is not defined: not decoded.
    let mut fam4 = out.extradata[..18].to_vec();
    fam4.push(4);
    fam4.extend_from_slice(&[1, 0, 0]);
    assert!(OpusHead::parse(&fam4).is_ok());
    let mut p = CodecParameters::audio(CodecId::new("opus"));
    p.extradata = fam4;
    assert!(make_decoder(&p).is_err());
}
