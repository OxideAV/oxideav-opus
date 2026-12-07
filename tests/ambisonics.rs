//! Ambisonics channel mapping families 2 and 3 — RFC 8486 §3 — and its
//! updates to RFC 7845 (§5): header parse / compose / validation of
//! every MUST, the family-3 demixing matrix applied by
//! `MultistreamDecoder` on 16-bit and float output, and the §4 stereo
//! downmix.
//!
//! The only inputs are RFC 8486, RFC 7845 and the committed fixtures.

use oxideav_opus::{
    ChannelMappingTable, DemixingMatrix, MultistreamDecoder, OPUS_HEAD_MAX_LEN, OpusHead,
    OpusHeadError, ambisonic_layout, assemble_multistream_packet, downmix_to_stereo,
    downmix_to_stereo_f32, stereo_downmix_matrix,
};

const FIXTURE_NB_MONO: &[u8] = include_bytes!("fixtures/silk-nb-mono-16kbps.opus");
const FIXTURE_WB_STEREO: &[u8] = include_bytes!("fixtures/silk-wb-stereo-20kbps.opus");

/// RFC 8486 §3.3, the explicit list.
const ALLOWED: [u8; 30] = [
    1, 3, 4, 6, 9, 11, 16, 18, 25, 27, 36, 38, 49, 51, 64, 66, 81, 83, 100, 102, 121, 123, 144,
    146, 169, 171, 196, 198, 225, 227,
];

/// Test-only Ogg de-lacer.
fn ogg_packets(data: &[u8]) -> Vec<Vec<u8>> {
    let mut off = 0usize;
    let mut packets = Vec::new();
    let mut cur = Vec::new();
    while off + 27 <= data.len() {
        let nseg = data[off + 26] as usize;
        let table = &data[off + 27..off + 27 + nseg];
        let mut p = off + 27 + nseg;
        for &s in table {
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

fn audio(data: &[u8]) -> Vec<Vec<u8>> {
    let mut p = ogg_packets(data);
    p.drain(..2);
    p
}

/// The 19 fixed octets of an identification header.
fn fixed(family: u8, channels: u8) -> Vec<u8> {
    let mut h = b"OpusHead".to_vec();
    h.push(1);
    h.push(channels);
    h.extend_from_slice(&312u16.to_le_bytes());
    h.extend_from_slice(&48_000u32.to_le_bytes());
    h.extend_from_slice(&0i16.to_le_bytes());
    h.push(family);
    h
}

/// A family-2 (Figure-3 table) header.
fn family2(n: u8, m: u8, map: &[u8]) -> Vec<u8> {
    let mut h = fixed(2, map.len() as u8);
    h.extend_from_slice(&[n, m]);
    h.extend_from_slice(map);
    h
}

/// A family-3 header: N, M, then the column-major Q15 matrix.
fn family3(channels: u8, n: u8, m: u8, coefficients: &[i16]) -> Vec<u8> {
    let mut h = fixed(3, channels);
    h.extend_from_slice(&[n, m]);
    for q in coefficients {
        h.extend_from_slice(&q.to_le_bytes());
    }
    h
}

#[test]
fn allowed_channel_counts() {
    let accepted: Vec<u8> = (1..=255u8)
        .filter(|&c| ambisonic_layout(c).is_some())
        .collect();
    assert_eq!(accepted, ALLOWED);
    assert_eq!(ambisonic_layout(1), Some((0, false)));
    assert_eq!(ambisonic_layout(3), Some((0, true)));
    assert_eq!(ambisonic_layout(4), Some((1, false)));
    assert_eq!(ambisonic_layout(6), Some((1, true)));
    assert_eq!(ambisonic_layout(225), Some((14, false)));
    assert_eq!(ambisonic_layout(227), Some((14, true)));
}

/// RFC 8486 §3.1 / §3.3: family 2 is the Figure-3 table over an
/// Ambisonics channel count; every other count is rejected.
#[test]
fn family2_parse_compose_and_channel_count() {
    for c in 1..=255u8 {
        // N = C mono streams, identity map.
        let map: Vec<u8> = (0..c).collect();
        let h = family2(c, 0, &map);
        let parsed = OpusHead::parse(&h);
        if ALLOWED.contains(&c) {
            let head = parsed.unwrap();
            assert_eq!(head.mapping, ChannelMappingTable::new(c, 0, map));
            assert!(head.is_defined_mapping_family());
            assert_eq!(head.ambisonic_layout(), ambisonic_layout(c));
            assert_eq!(head.speaker_positions(), None);
            assert_eq!(head.compose().unwrap(), h);
        } else {
            assert_eq!(
                parsed,
                Err(OpusHeadError::ChannelCountForFamily {
                    family: 2,
                    channels: c
                }),
                "C = {c}"
            );
        }
    }
    // Composing a family-2 head with a bad count fails the same way.
    let mut head = OpusHead::parse(&family2(4, 4, &[0, 1, 2, 3])).unwrap();
    head.channel_count = 5;
    head.mapping.mapping.push(4);
    assert!(matches!(
        head.compose(),
        Err(OpusHeadError::ChannelCountForFamily { family: 2, .. })
    ));
}

/// The RFC 7845 Figure-3 table MUSTs hold for family 2, and mixed-order
/// silent ACNs use index 255 (RFC 8486 §3.1).
#[test]
fn family2_table_musts() {
    assert_eq!(
        OpusHead::parse(&family2(0, 0, &[0, 0, 0, 0])),
        Err(OpusHeadError::ZeroStreams)
    );
    assert!(matches!(
        OpusHead::parse(&family2(1, 2, &[0, 0, 0, 0])),
        Err(OpusHeadError::CoupledExceedsStreams { .. })
    ));
    assert!(matches!(
        OpusHead::parse(&family2(2, 1, &[0, 1, 2, 3])),
        Err(OpusHeadError::MappingIndexOutOfRange { index: 3, .. })
    ));
    let mut short = family2(4, 0, &[0, 1, 2, 3]);
    short.pop();
    assert!(matches!(
        OpusHead::parse(&short),
        Err(OpusHeadError::TooShort { .. })
    ));
    // Mixed order: ACN 2 inactive.
    let head = OpusHead::parse(&family2(3, 0, &[0, 1, 255, 2])).unwrap();
    assert_eq!(head.mapping.mapping, [0, 1, 255, 2]);
}

/// RFC 8486 §3.2: N, M and a C × (M + N) column-major Q15 matrix.
#[test]
fn family3_parse_and_compose() {
    // C = 6 (first order + non-diegetic), N = 3, M = 2 → K = 5.
    let coefficients: Vec<i16> = (0..30).map(|i| (i * 1000 - 15_000) as i16).collect();
    let h = family3(6, 3, 2, &coefficients);
    let head = OpusHead::parse(&h).unwrap();
    assert_eq!(head.mapping_family, 3);
    assert_eq!(head.channel_count, 6);
    assert_eq!(head.mapping.stream_count, 3);
    assert_eq!(head.mapping.coupled_count, 2);
    assert_eq!(head.mapping.mapping, [255; 6]);
    assert_eq!(head.ambisonic_layout(), Some((1, true)));
    assert!(head.is_defined_mapping_family());

    let matrix = DemixingMatrix::from_head_packet(&h).unwrap();
    assert_eq!(matrix, DemixingMatrix::new(6, 5, coefficients.clone()));
    // Column-major: (row, column) at column * rows + row.
    assert_eq!(matrix.coefficient_q15(0, 0), Some(-15_000));
    assert_eq!(matrix.coefficient_q15(1, 0), Some(-14_000));
    assert_eq!(matrix.coefficient_q15(0, 1), Some(-9_000));
    assert_eq!(matrix.coefficient_q15(5, 4), Some(14_000));
    assert_eq!(matrix.coefficient_q15(6, 0), None);
    assert_eq!(matrix.coefficient_q15(0, 5), None);
    assert_eq!(matrix.coefficient(1, 0), Some(-14_000.0 / 32_768.0));
    matrix.validate_for(&head.mapping).unwrap();

    assert_eq!(head.compose_with_demixing(&matrix).unwrap(), h);
    // The parsed header carries the matrix, so plain compose writes it;
    // without one it cannot.
    assert_eq!(head.demixing.as_ref(), Some(&matrix));
    assert_eq!(head.compose().unwrap(), h);
    let stripped = head.clone().with_demixing(None);
    assert_eq!(
        stripped.compose(),
        Err(OpusHeadError::DemixingMatrixConflict)
    );
    assert_eq!(stripped.with_demixing(Some(matrix.clone())), head);
    // A matrix for another family is a conflict either way.
    let fam2 = OpusHead::parse(&family2(1, 0, &[0])).unwrap();
    assert_eq!(
        fam2.compose_with_demixing(&matrix),
        Err(OpusHeadError::DemixingMatrixConflict)
    );
    assert_eq!(
        DemixingMatrix::from_head_packet(&family2(1, 0, &[0])),
        Err(OpusHeadError::DemixingMatrixConflict)
    );
    // Wrong shape.
    let bad = DemixingMatrix::new(6, 4, coefficients[..24].to_vec());
    assert_eq!(
        head.compose_with_demixing(&bad),
        Err(OpusHeadError::DemixingMatrixShape {
            expected_rows: 6,
            expected_columns: 5
        })
    );
    let bad = DemixingMatrix::new(6, 5, coefficients[..29].to_vec());
    assert!(matches!(
        bad.validate_for(&head.mapping),
        Err(OpusHeadError::DemixingMatrixShape { .. })
    ));
    // A table with routing indices cannot take a matrix.
    let routed = ChannelMappingTable::new(3, 2, vec![0, 1, 2, 3, 4, 255]);
    assert_eq!(
        matrix.validate_for(&routed),
        Err(OpusHeadError::DemixingMatrixConflict)
    );
}

/// Every family-3 MUST: §3.3 channel count, the matrix "MUST be
/// provided", the N / M field rules, and a header that completes on one
/// Ogg page (RFC 7845 §3).
#[test]
fn family3_musts() {
    // Channel count.
    for c in [2u8, 5, 7, 8, 10, 228, 255] {
        let k = 1usize;
        let h = family3(c, 1, 0, &vec![0; k * c as usize]);
        assert_eq!(
            OpusHead::parse(&h),
            Err(OpusHeadError::ChannelCountForFamily {
                family: 3,
                channels: c
            })
        );
    }
    // Matrix missing or cut short.
    let full = family3(4, 2, 1, &[1; 12]);
    OpusHead::parse(&full).unwrap();
    for cut in [1, 2, 24] {
        let h = &full[..full.len() - cut];
        assert!(matches!(
            OpusHead::parse(h),
            Err(OpusHeadError::TooShort { need: 45, .. })
        ));
    }
    assert!(matches!(
        OpusHead::parse(&full[..20]),
        Err(OpusHeadError::TooShort { need: 21, .. })
    ));
    // N = 0, M > N, M + N > 255.
    assert_eq!(
        OpusHead::parse(&family3(1, 0, 0, &[])),
        Err(OpusHeadError::ZeroStreams)
    );
    assert!(matches!(
        OpusHead::parse(&family3(1, 1, 2, &[0; 3])),
        Err(OpusHeadError::CoupledExceedsStreams { .. })
    ));
    assert!(matches!(
        OpusHead::parse(&family3(1, 200, 100, &[0; 300])),
        Err(OpusHeadError::TooManyDecodedChannels { .. })
    ));
    // One Ogg page: C = 227, K = 255 needs 21 + 2 * 255 * 227 octets.
    let need = 21 + 2 * 255 * 227;
    assert!(need > OPUS_HEAD_MAX_LEN);
    let h = family3(227, 255, 0, &vec![0; 255 * 227]);
    assert_eq!(
        OpusHead::parse(&h),
        Err(OpusHeadError::HeaderTooLong { len: need })
    );
    // The largest full-order case that fits: order 12 plus the pair,
    // one mono stream per channel (C = K = 171).
    let h = family3(171, 171, 0, &vec![0; 171 * 171]);
    assert!(h.len() <= OPUS_HEAD_MAX_LEN);
    let head = OpusHead::parse(&h).unwrap();
    let matrix = DemixingMatrix::from_head_packet(&h).unwrap();
    assert_eq!(head.compose_with_demixing(&matrix).unwrap(), h);
    // Order 13 plus the pair does not fit.
    let h = family3(198, 198, 0, &vec![0; 198 * 198]);
    assert!(matches!(
        OpusHead::parse(&h),
        Err(OpusHeadError::HeaderTooLong { .. })
    ));
}

/// RFC 8486 §5.2: unrecognised families are not decoded.
#[test]
fn unknown_families_are_not_decoded() {
    for family in [4u8, 239, 240, 254] {
        let mut h = fixed(family, 1);
        h.extend_from_slice(&[1, 0, 0]);
        let head = OpusHead::parse(&h).unwrap();
        assert!(!head.is_defined_mapping_family());
        assert_eq!(head.ambisonic_layout(), None);
        assert_eq!(stereo_downmix_matrix(family, 1), None);
        assert_eq!(
            MultistreamDecoder::from_head_packet(&h).err(),
            Some(OpusHeadError::UnsupportedMappingFamily { family })
        );
    }
    for family in [0u8, 1, 2, 255] {
        let mut h = fixed(family, 1);
        if family != 0 {
            h.extend_from_slice(&[1, 0, 0]);
        }
        assert!(MultistreamDecoder::from_head_packet(&h).is_ok());
    }
}

/// Q15 → f64, the RFC 8486 §3.2 coefficient value.
fn q15(q: i16) -> f64 {
    f64::from(q) / 32768.0
}

/// RFC 8486 §3.2 `S = D X` on real packets: the family-3 decode equals
/// the matrix applied by hand to the decoded channels `X`, obtained from
/// a routing decoder that outputs them in §5.1.1 index order.
#[test]
fn family3_decode_applies_the_demixing_matrix() {
    let mono = audio(FIXTURE_NB_MONO);
    let stereo = audio(FIXTURE_WB_STEREO);
    // N = 2, M = 1 → K = 3 decoded channels: L and R of the coupled
    // stream, then the mono stream. C = 4 (first-order Ambisonics).
    #[rustfmt::skip]
    let rows: [[i16; 3]; 4] = [
        [16_384, 16_384, 0],      // W = (L + R) / 2
        [32_767, -32_768, 0],     // Y ≈ L − R (saturates on loud input)
        [0, 0, -32_768],          // Z = −mono
        [8_192, 8_192, 16_384],   // X = (L + R) / 4 + mono / 2
    ];
    let mut coefficients = Vec::new();
    for k in 0..3 {
        for row in &rows {
            coefficients.push(row[k]);
        }
    }
    let h = family3(4, 2, 1, &coefficients);
    let mut dec = MultistreamDecoder::from_head_packet(&h).unwrap();
    let mut dec_f = MultistreamDecoder::from_head_packet(&h).unwrap();
    assert_eq!(
        dec.demixing_matrix(),
        Some(&DemixingMatrix::new(4, 3, coefficients.clone()))
    );
    let identity = ChannelMappingTable::new(2, 1, vec![0, 1, 2]);
    let mut x_dec = MultistreamDecoder::new(identity.clone());
    let mut x_dec_f = MultistreamDecoder::new(identity);

    for k in 0..30 {
        let packet = assemble_multistream_packet(&[&stereo[k], &mono[k]]).unwrap();
        let x = x_dec.decode_packet(&packet).unwrap();
        let s = dec.decode_packet(&packet).unwrap();
        assert_eq!(s.channels, 4);
        assert_eq!(s.samples_per_channel, x.samples_per_channel);
        for t in 0..s.samples_per_channel {
            let xs = &x.pcm[t * 3..t * 3 + 3];
            for (c, row) in rows.iter().enumerate() {
                let sum: f64 = row
                    .iter()
                    .zip(xs)
                    .map(|(&d, &v)| q15(d) * f64::from(v))
                    .sum();
                let want = sum.round().clamp(-32768.0, 32767.0) as i16;
                assert_eq!(s.pcm[t * 4 + c], want, "packet {k} sample {t} ch {c}");
            }
        }

        let x = x_dec_f.decode_packet_f32(&packet).unwrap();
        let s = dec_f.decode_packet_f32(&packet).unwrap();
        assert_eq!(s.channels, 4);
        for t in 0..s.samples_per_channel {
            let xs = &x.pcm[t * 3..t * 3 + 3];
            for (c, row) in rows.iter().enumerate() {
                let sum: f64 = row
                    .iter()
                    .zip(xs)
                    .map(|(&d, &v)| q15(d) * f64::from(v))
                    .sum();
                assert_eq!(s.pcm[t * 4 + c], sum as f32, "packet {k} sample {t} ch {c}");
            }
        }
    }

    // Concealment goes through the matrix too: Z is minus the mono
    // stream's concealment, W is half the coupled stream's sum.
    let x = x_dec.conceal_loss();
    let s = dec.conceal_loss();
    assert_eq!(s.samples_per_channel, x.samples_per_channel);
    for t in 0..s.samples_per_channel {
        let mono = f64::from(x.pcm[t * 3 + 2]);
        assert_eq!(s.pcm[t * 4 + 2], (-mono).clamp(-32768.0, 32767.0) as i16);
    }
    let s = dec_f.conceal_loss_f32();
    assert_eq!(s.pcm.len(), 4 * s.samples_per_channel);
}

/// `from_head` applies a parsed header's matrix; without one a family-3
/// table routes nothing (all 255), and a matrix that does not fit the
/// decoder's table is refused.
#[test]
fn family3_matrix_is_required_and_checked() {
    let mono = audio(FIXTURE_NB_MONO);
    let h = family3(1, 1, 0, &[-32_768]);
    let head = OpusHead::parse(&h).unwrap();
    let mut from_head = MultistreamDecoder::from_head(&head);
    assert_eq!(
        from_head.demixing_matrix(),
        Some(&DemixingMatrix::new(1, 1, vec![-32_768]))
    );
    let mut reduced = MultistreamDecoder::from_head_with_output_rate(&head, 16_000).unwrap();
    assert!(reduced.demixing_matrix().is_some());
    let mut plain = oxideav_opus::OpusDecoder::new();
    let want = plain.decode_packet(&mono[3]).unwrap();
    let neg: Vec<i16> = want.pcm.iter().map(|&v| v.saturating_neg()).collect();
    assert_eq!(from_head.decode_packet(&mono[3]).unwrap().pcm, neg);
    assert!(
        reduced
            .decode_packet(&mono[3])
            .unwrap()
            .pcm
            .iter()
            .any(|&v| v != 0)
    );

    let bare_head = head.clone().with_demixing(None);
    let mut bare = MultistreamDecoder::from_head(&bare_head);
    assert_eq!(bare.demixing_matrix(), None);
    let out = bare.decode_packet(&mono[3]).unwrap();
    assert!(out.pcm.iter().all(|&v| v == 0));

    let mut dec = MultistreamDecoder::from_head(&bare_head);
    assert!(matches!(
        dec.set_demixing_matrix(Some(DemixingMatrix::new(1, 2, vec![1, 2]))),
        Err(OpusHeadError::DemixingMatrixShape { .. })
    ));
    assert_eq!(dec.demixing_matrix(), None);
    dec.set_demixing_matrix(Some(DemixingMatrix::new(1, 1, vec![-32_768])))
        .unwrap();
    // D = [−1]: the output is the plain decode negated.
    let mut plain = oxideav_opus::OpusDecoder::new();
    let want = plain.decode_packet(&mono[3]).unwrap();
    let got = dec.decode_packet(&mono[3]).unwrap();
    let neg: Vec<i16> = want.pcm.iter().map(|&v| v.saturating_neg()).collect();
    assert_eq!(got.pcm, neg);
    // A routing table refuses a matrix.
    let mut routed = MultistreamDecoder::new(ChannelMappingTable::new(1, 0, vec![0]));
    assert_eq!(
        routed.set_demixing_matrix(Some(DemixingMatrix::new(1, 1, vec![1]))),
        Err(OpusHeadError::DemixingMatrixConflict)
    );
    // Removing the matrix restores silence.
    dec.set_demixing_matrix(None).unwrap();
    assert!(
        dec.decode_packet(&mono[4])
            .unwrap()
            .pcm
            .iter()
            .all(|&v| v == 0)
    );
}

/// RFC 8486 §4, Figures 5 and 6.
#[test]
fn ambisonic_stereo_downmix() {
    let head = |family: u8, c: u8| {
        if family == 2 {
            OpusHead::parse(&family2(c, 0, &(0..c).collect::<Vec<_>>())).unwrap()
        } else {
            OpusHead::parse(&family3(c, c, 0, &vec![0; c as usize * c as usize])).unwrap()
        }
    };
    for family in [2u8, 3] {
        // Order 0: W only → L = R = 0.5 W.
        assert_eq!(
            downmix_to_stereo(&head(family, 1), &[1000, -301]),
            Some(vec![500, 500, -151, -151])
        );
        // Order 0 + non-diegetic: L = 0.25 W + 0.5 Ls, R = 0.25 W + 0.5 Rs.
        assert_eq!(
            downmix_to_stereo(&head(family, 3), &[1000, 2000, -4000]),
            Some(vec![1250, -1750])
        );
        // First order (W, Y, Z, X): L = 0.5 (W + Y), R = 0.5 (W − Y).
        assert_eq!(
            downmix_to_stereo(&head(family, 4), &[1000, 2000, 7777, -7777]),
            Some(vec![1500, -500])
        );
        // First order + non-diegetic.
        assert_eq!(
            downmix_to_stereo(&head(family, 6), &[1000, 2000, 5, 5, 600, -800]),
            Some(vec![1050, -650])
        );
        // Third order + non-diegetic: only W, Y and the pair count.
        let mut frame = vec![9999i16; 18];
        frame[0] = 4000;
        frame[1] = -2000;
        frame[16] = 100;
        frame[17] = 300;
        assert_eq!(
            downmix_to_stereo(&head(family, 18), &frame),
            Some(vec![550, 1650])
        );
        let f: Vec<f32> = frame.iter().map(|&v| f32::from(v) / 32768.0).collect();
        let got = downmix_to_stereo_f32(&head(family, 18), &f).unwrap();
        assert_eq!(got, [550.0 / 32768.0, 1650.0 / 32768.0]);
        // W saturates in the 16-bit output only.
        assert_eq!(
            downmix_to_stereo(&head(family, 4), &[i16::MAX, i16::MAX, 0, 0]),
            Some(vec![i16::MAX, 0])
        );
        assert_eq!(
            downmix_to_stereo_f32(&head(family, 4), &[1.5, 1.5, 0.0, 0.0]),
            Some(vec![1.5, 0.0])
        );
        let m = stereo_downmix_matrix(family, 9).unwrap();
        assert_eq!(m.len(), 9);
        assert_eq!(m[0], [0.5, 0.5]);
        assert_eq!(m[1], [0.5, -0.5]);
        assert!(m[2..].iter().all(|&c| c == [0.0, 0.0]));
        assert_eq!(stereo_downmix_matrix(family, 5), None);
    }
}
