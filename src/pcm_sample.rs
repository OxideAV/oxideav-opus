//! The encoder's input sample abstraction.
//!
//! Every encoder stage reads its 48 kHz input on the 16-bit amplitude
//! scale (full scale = ±32768) but does its arithmetic in floating
//! point, so nothing in the analysis chain needs the samples to be
//! integers. [`PcmSample`] lets the same code take `i16` input (the
//! historical entry points — conversion to floating point is exact,
//! so their output is unchanged) and `f32` input that was never
//! rounded to 16 bits (the float entry points; values are already on
//! the 16-bit amplitude scale, i.e. a ±1.0 signal multiplied by
//! 32768).

mod sealed {
    pub trait Sealed {}
    impl Sealed for i16 {}
    impl Sealed for f32 {}
}

/// One encoder input sample on the 16-bit amplitude scale.
pub trait PcmSample: Copy + Into<f64> + sealed::Sealed + 'static {
    /// The sample as `f64` (exact for both implementors).
    #[inline]
    fn to_f64(self) -> f64 {
        self.into()
    }
    /// The sample as `f32` (exact for both implementors).
    fn to_f32(self) -> f32;
    /// The sample rounded to the nearest 16-bit integer, saturating.
    fn to_i16(self) -> i16;
    /// Whether the sample is exactly zero (digital silence).
    fn is_zero(self) -> bool;
}

impl PcmSample for i16 {
    #[inline]
    fn to_f32(self) -> f32 {
        f32::from(self)
    }
    #[inline]
    fn to_i16(self) -> i16 {
        self
    }
    #[inline]
    fn is_zero(self) -> bool {
        self == 0
    }
}

impl PcmSample for f32 {
    #[inline]
    fn to_f32(self) -> f32 {
        self
    }
    #[inline]
    fn to_i16(self) -> i16 {
        // `as` saturates and maps NaN to 0.
        self.round() as i16
    }
    #[inline]
    fn is_zero(self) -> bool {
        self == 0.0
    }
}

/// Bring caller-supplied float samples (nominal range ±1.0) onto the
/// encoder's 16-bit amplitude scale: non-finite values become
/// silence and everything is limited to full scale, so no later
/// stage ever sees a NaN, an infinity or an out-of-range amplitude.
#[inline]
#[must_use]
pub fn sanitize_unit_float(v: f32) -> f32 {
    if v.is_finite() {
        (v * 32768.0).clamp(-32768.0, 32767.0)
    } else if v == f32::INFINITY {
        32767.0
    } else if v == f32::NEG_INFINITY {
        -32768.0
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_samples_convert_exactly() {
        for v in [i16::MIN, -1, 0, 1, 12_345, i16::MAX] {
            assert_eq!(f64::from(v.to_f32()), f64::from(v));
            assert_eq!(v.to_i16(), v);
        }
        assert!(0i16.is_zero() && !1i16.is_zero());
    }

    #[test]
    fn float_samples_are_sanitized() {
        assert_eq!(sanitize_unit_float(f32::NAN), 0.0);
        assert_eq!(sanitize_unit_float(f32::INFINITY), 32767.0);
        assert_eq!(sanitize_unit_float(f32::NEG_INFINITY), -32768.0);
        assert_eq!(sanitize_unit_float(4.0), 32767.0);
        assert_eq!(sanitize_unit_float(-4.0), -32768.0);
        assert_eq!(sanitize_unit_float(0.5), 16384.0);
        assert_eq!(1e9f32.to_i16(), i16::MAX);
        assert_eq!(f32::NAN.to_i16(), 0);
    }
}
