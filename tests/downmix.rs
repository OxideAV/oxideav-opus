//! RFC 7845 §5.1.1.5 stereo downmix for mapping families 0 and 1:
//! hand-computed outputs for every channel count 1–8, checked against
//! the six-decimal coefficients printed in Figures 4–9, plus the
//! 16-bit saturation and the float path.

use oxideav_opus::{
    ChannelMappingTable, OpusHead, downmix_to_stereo, downmix_to_stereo_f32, stereo_downmix_matrix,
};

/// RFC 7845 Figures 4–9 as printed: `[L row, R row]` per channel count.
fn printed(c: usize) -> [&'static [f64]; 2] {
    match c {
        3 => [&[0.585786, 0.414214, 0.0], &[0.0, 0.414214, 0.585786]],
        4 => [
            &[0.422650, 0.000000, 0.366025, 0.211325],
            &[0.000000, 0.422650, 0.211325, 0.366025],
        ],
        5 => [
            &[0.650802, 0.460186, 0.000000, 0.563611, 0.325401],
            &[0.000000, 0.460186, 0.650802, 0.325401, 0.563611],
        ],
        6 => [
            &[0.529067, 0.374107, 0.000000, 0.458186, 0.264534, 0.374107],
            &[0.000000, 0.374107, 0.529067, 0.264534, 0.458186, 0.374107],
        ],
        7 => [
            &[
                0.455310, 0.321953, 0.000000, 0.394310, 0.227655, 0.278819, 0.321953,
            ],
            &[
                0.000000, 0.321953, 0.455310, 0.227655, 0.394310, 0.278819, 0.321953,
            ],
        ],
        8 => [
            &[
                0.388631, 0.274804, 0.000000, 0.336565, 0.194316, 0.336565, 0.194316, 0.274804,
            ],
            &[
                0.000000, 0.274804, 0.388631, 0.194316, 0.336565, 0.194316, 0.336565, 0.274804,
            ],
        ],
        _ => unreachable!(),
    }
}

/// A family-`family` head with `c` channels (the table content does not
/// matter to the downmix).
fn head(family: u8, c: u8) -> OpusHead {
    let table = if family == 0 {
        ChannelMappingTable::new(1, c - 1, (0..c).collect())
    } else {
        ChannelMappingTable::new(c, 0, (0..c).collect())
    };
    OpusHead::new(1, c, 312, 48_000, 0, family, table)
}

const FRAME: [i16; 8] = [1000, 2000, -3000, 4000, -5000, 6000, 7000, -8000];

#[test]
fn matrices_match_the_printed_figures() {
    for c in 3..=8usize {
        let m = stereo_downmix_matrix(1, c as u8).unwrap();
        assert_eq!(m.len(), c);
        let [l, r] = printed(c);
        for ch in 0..c {
            assert!((m[ch][0] - l[ch]).abs() < 5e-7, "C={c} ch={ch} L");
            assert!((m[ch][1] - r[ch]).abs() < 5e-7, "C={c} ch={ch} R");
        }
        // §5.1.1.5: rows sum to 1 for 3–4 channels, 2 for 5 or more.
        let want = if c <= 4 { 1.0 } else { 2.0 };
        for side in 0..2 {
            let sum: f64 = m.iter().map(|p| p[side]).sum();
            assert!((sum - want).abs() < 1e-12, "C={c} row sum {sum}");
        }
    }
    assert_eq!(stereo_downmix_matrix(0, 1), Some(vec![[1.0, 1.0]]));
    assert_eq!(stereo_downmix_matrix(1, 1), Some(vec![[1.0, 1.0]]));
    assert_eq!(
        stereo_downmix_matrix(0, 2),
        Some(vec![[1.0, 0.0], [0.0, 1.0]])
    );
    assert_eq!(stereo_downmix_matrix(0, 3), None);
    assert_eq!(stereo_downmix_matrix(1, 9), None);
    assert_eq!(stereo_downmix_matrix(1, 0), None);
    // Family 255: no defined channel meaning.
    for c in 1..=8 {
        assert_eq!(stereo_downmix_matrix(255, c), None);
        assert_eq!(downmix_to_stereo(&head(255, c), &[0; 8]), None);
    }
}

/// Hand-computed with the printed coefficients for the frame
/// `[1000, 2000, -3000, 4000, -5000, 6000, 7000, -8000]` (first `C`
/// values); none of the sums is near a rounding boundary.
#[test]
fn hand_computed_i16_for_every_channel_count() {
    // C = 1: L = R = mono. C = 2: unchanged.
    assert_eq!(
        downmix_to_stereo(&head(0, 1), &[1000, -7]),
        Some(vec![1000, 1000, -7, -7])
    );
    assert_eq!(
        downmix_to_stereo(&head(1, 1), &[-32768]),
        Some(vec![-32768, -32768])
    );
    assert_eq!(
        downmix_to_stereo(&head(0, 2), &[1000, 2000, 3, -4]),
        Some(vec![1000, 2000, 3, -4])
    );
    assert_eq!(
        downmix_to_stereo(&head(1, 2), &FRAME[..2]),
        Some(vec![1000, 2000])
    );
    let expected: [(usize, [i16; 2]); 6] = [
        // 0.585786*1000 + 0.414214*2000 = 1414.214;
        // 0.414214*2000 + 0.585786*-3000 = -928.930.
        (3, [1414, -929]),
        // 422.650 - 1098.075 + 845.300 = 169.875;
        // 845.300 - 633.975 + 1464.100 = 1675.425.
        (4, [170, 1675]),
        (5, [2199, -2548]),
        (6, [4032, 173]),
        (7, [5465, 2144]),
        (8, [2494, -198]),
    ];
    for (c, want) in expected {
        let [l, r] = printed(c);
        let x = &FRAME[..c];
        let sl: f64 = l.iter().zip(x).map(|(a, &b)| a * f64::from(b)).sum();
        let sr: f64 = r.iter().zip(x).map(|(a, &b)| a * f64::from(b)).sum();
        assert_eq!([sl.round() as i16, sr.round() as i16], want, "C={c} table");
        assert_eq!(
            downmix_to_stereo(&head(1, c as u8), x),
            Some(want.to_vec()),
            "C={c}"
        );
        // Two frames, the second negated; a trailing partial frame is
        // ignored.
        let mut two: Vec<i16> = x.to_vec();
        two.extend(x.iter().map(|v| -v));
        two.push(123);
        assert_eq!(
            downmix_to_stereo(&head(1, c as u8), &two),
            Some(vec![want[0], want[1], -want[0], -want[1]]),
            "C={c}"
        );
    }
}

/// The float path tracks the printed coefficients, unclipped.
#[test]
fn hand_computed_f32_for_every_channel_count() {
    for c in 3..=8usize {
        let [l, r] = printed(c);
        let x: Vec<f32> = FRAME[..c].iter().map(|&v| f32::from(v) / 32768.0).collect();
        let got = downmix_to_stereo_f32(&head(1, c as u8), &x).unwrap();
        let sl: f64 = l.iter().zip(&x).map(|(a, &b)| a * f64::from(b)).sum();
        let sr: f64 = r.iter().zip(&x).map(|(a, &b)| a * f64::from(b)).sum();
        assert!((f64::from(got[0]) - sl).abs() < 1e-6, "C={c}");
        assert!((f64::from(got[1]) - sr).abs() < 1e-6, "C={c}");
    }
    assert_eq!(
        downmix_to_stereo_f32(&head(0, 1), &[0.25, -2.0]),
        Some(vec![0.25, 0.25, -2.0, -2.0])
    );
    assert_eq!(
        downmix_to_stereo_f32(&head(0, 2), &[0.25, -2.0]),
        Some(vec![0.25, -2.0])
    );
    // Full-scale 7.1: each row sums to 2, so the float output reaches
    // ±2.0 instead of clipping.
    let got = downmix_to_stereo_f32(&head(1, 8), &[1.0; 8]).unwrap();
    assert!((got[0] - 2.0).abs() < 1e-6 && (got[1] - 2.0).abs() < 1e-6);
}

/// §5.1.1.5: rows normalised to 2 for 5+ channels trade clipping for
/// dynamic range; the 16-bit output saturates, rows summing to 1 do not.
#[test]
fn i16_output_saturates() {
    for c in 5..=8u8 {
        let n = usize::from(c);
        assert_eq!(
            downmix_to_stereo(&head(1, c), &vec![i16::MAX; n]),
            Some(vec![i16::MAX, i16::MAX])
        );
        assert_eq!(
            downmix_to_stereo(&head(1, c), &vec![i16::MIN; n]),
            Some(vec![i16::MIN, i16::MIN])
        );
    }
    for c in 3..=4u8 {
        let n = usize::from(c);
        assert_eq!(
            downmix_to_stereo(&head(1, c), &vec![i16::MAX; n]),
            Some(vec![i16::MAX, i16::MAX])
        );
        assert_eq!(
            downmix_to_stereo(&head(1, c), &vec![-16_000; n]),
            Some(vec![-16_000, -16_000])
        );
    }
}
