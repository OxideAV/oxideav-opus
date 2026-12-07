//! Output soft clipper for the 16-bit conversion (this crate's own
//! design; RFC 6716 leaves output clipping to the implementation, and
//! its reference listing hard-saturates).
//!
//! The CELT layer, and the Hybrid sum of the SILK and CELT layers, can
//! exceed 16-bit full scale on loud, heavily mastered material.
//! Saturating those samples flattens the wave tops, which adds harsh
//! odd harmonics. Instead, each sample beyond full scale anchors a
//! smooth gain dip: a raised cosine reaching `full scale / |x|` exactly
//! at that sample and returning to unity [`HALF_WIDTH_MS`] either side.
//! The applied gain is the minimum over all dips, so every over lands
//! within range, and the gain contour stays smooth.
//!
//! Samples farther than the half-width from any over are untouched: a
//! frame with no over (and no dip carried in from the previous frame)
//! converts exactly as plain saturation would, bit for bit. A dip that
//! runs past the end of a frame continues into the next one. One that
//! would start before the frame cannot reach output already delivered,
//! so it is cut there.

/// Half-width of each gain dip, in milliseconds.
pub(crate) const HALF_WIDTH_MS: usize = 2;

/// Per-channel carried state of the soft clipper.
#[derive(Debug, Clone, Default)]
pub(crate) struct SoftClip {
    /// For each channel, the gain reduction (`1 - gain`) still owed to
    /// the first samples of the next frame by dips of earlier frames.
    carry: Vec<Vec<f64>>,
}

/// Largest gain reduction a sample `x` (in 16-bit units) needs to land
/// within `[-32768, 32767]`; zero when it already does.
fn needed_reduction(x: i32) -> f64 {
    if x > 32767 {
        1.0 - 32767.0 / f64::from(x)
    } else if x < -32768 {
        1.0 - 32768.0 / -f64::from(x)
    } else {
        0.0
    }
}

impl SoftClip {
    /// Forget any dip carried from earlier output (the next frame does
    /// not continue the timeline this state was built on).
    pub(crate) fn reset(&mut self) {
        self.carry.clear();
    }

    /// Convert interleaved `input` (16-bit units, unsaturated) into
    /// `out`, soft-clipping overs. `rate_hz` sets the dip width.
    pub(crate) fn process(
        &mut self,
        input: &[i32],
        out: &mut [i16],
        channels: usize,
        rate_hz: u32,
    ) {
        debug_assert_eq!(input.len(), out.len());
        let channels = channels.max(1);
        let per_channel = input.len() / channels;
        let half = (rate_hz as usize * HALF_WIDTH_MS / 1000).max(1);
        if self.carry.len() != channels {
            self.carry = vec![Vec::new(); channels];
        }

        let any_over = input.iter().any(|&x| !(-32768..=32767).contains(&x));
        if !any_over && self.carry.iter().all(Vec::is_empty) {
            for (o, &x) in out.iter_mut().zip(input) {
                *o = x as i16;
            }
            return;
        }

        // Raised-cosine dip shape: 1 at the anchor, 0 at `half + 1`.
        let shape: Vec<f64> = (0..=half)
            .map(|d| 0.5 * (1.0 + (core::f64::consts::PI * d as f64 / (half + 1) as f64).cos()))
            .collect();

        let mut reduction = vec![0.0f64; per_channel + half];
        for c in 0..channels {
            reduction.fill(0.0);
            for (r, &owed) in reduction.iter_mut().zip(&self.carry[c]) {
                *r = owed;
            }
            for i in 0..per_channel {
                let need = needed_reduction(input[i * channels + c]);
                if need == 0.0 {
                    continue;
                }
                let lo = i.saturating_sub(half);
                for (j, r) in reduction.iter_mut().enumerate().take(i + half + 1).skip(lo) {
                    let v = need * shape[j.abs_diff(i)];
                    if v > *r {
                        *r = v;
                    }
                }
            }
            for i in 0..per_channel {
                let x = input[i * channels + c];
                let r = reduction[i];
                out[i * channels + c] = if r == 0.0 {
                    x.clamp(-32768, 32767) as i16
                } else {
                    (f64::from(x) * (1.0 - r)).round().clamp(-32768.0, 32767.0) as i16
                };
            }
            let tail = &reduction[per_channel..];
            self.carry[c] = if tail.iter().any(|&r| r > 0.0) {
                tail.to_vec()
            } else {
                Vec::new()
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_range_input_is_bit_identical() {
        let input: Vec<i32> = (0..960).map(|i| ((i * 977) % 65536) - 32768).collect();
        let mut out = vec![0i16; 960];
        SoftClip::default().process(&input, &mut out, 2, 48_000);
        assert!(input.iter().zip(&out).all(|(&a, &b)| a == i32::from(b)));
    }

    #[test]
    fn overs_land_in_range_and_far_samples_are_untouched() {
        // 1 kHz sine at 1.5× full scale, mono, 48 kHz.
        let input: Vec<i32> = (0..960)
            .map(|i| (49_000.0 * (i as f64 * 2.0 * core::f64::consts::PI / 48.0).sin()) as i32)
            .collect();
        let mut out = vec![0i16; 960];
        SoftClip::default().process(&input, &mut out, 1, 48_000);
        // Every peak reaches full scale but not beyond (the i16 range
        // guarantees the latter); no flat-topped run of saturated samples.
        let max = out.iter().map(|&s| i32::from(s).abs()).max().unwrap();
        assert!(max >= 32766, "peak {max}");
        let flat = out
            .windows(3)
            .filter(|w| w.iter().all(|&s| s == 32767))
            .count();
        assert_eq!(flat, 0, "soft clip must not flat-top");
        // A quiet stretch far from any over passes through exactly.
        let mut quiet = vec![0i32; 960];
        quiet[0] = 40_000;
        for (i, q) in quiet.iter_mut().enumerate().skip(200) {
            *q = (i as i32 * 31) % 20_000 - 10_000;
        }
        let mut out = vec![0i16; 960];
        SoftClip::default().process(&quiet, &mut out, 1, 48_000);
        assert_eq!(out[0], 32767);
        assert!(
            quiet[200..]
                .iter()
                .zip(&out[200..])
                .all(|(&a, &b)| a == i32::from(b))
        );
    }

    #[test]
    fn dip_carries_into_the_next_frame_then_releases() {
        let mut clip = SoftClip::default();
        let mut first = vec![10_000i32; 96];
        first[95] = 60_000;
        let mut out = vec![0i16; 96];
        clip.process(&first, &mut out, 1, 48_000);
        assert_eq!(out[95], 32767);
        let second = vec![10_000i32; 200];
        let mut out2 = vec![0i16; 200];
        clip.process(&second, &mut out2, 1, 48_000);
        assert!(out2[0] < 10_000, "dip continues: {}", out2[0]);
        assert!(out2[0] <= out2[50] && out2[50] <= out2[96]);
        assert_eq!(out2[100], 10_000, "released after the half-width");
        // Fully released: the following frame takes the exact path.
        let mut out3 = vec![0i16; 10];
        clip.process(&[123; 10], &mut out3, 1, 48_000);
        assert_eq!(out3, [123; 10]);
    }

    #[test]
    fn negative_full_scale_is_reachable() {
        let mut out = vec![0i16; 1];
        SoftClip::default().process(&[-70_000], &mut out, 1, 48_000);
        assert_eq!(out[0], -32768);
    }
}
