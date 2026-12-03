//! Zero-`libm`, `no_std` IEEE-754 rounding and continued-fraction rational approximation.
//!
//! Shared by `zenmeta::gainmap`, `zenmeta::xmp::gainmap`, and `zenmeta::apple`
//! so every gain-map feature compiles independently with zero `libm` dependency.

use zenpixels::{SignedFraction, UnsignedFraction};

/// Exact IEEE-754 `floor(x)` without `std` or `libm`.
#[inline]
pub(crate) fn floor_f64(x: f64) -> f64 {
    let bits = x.to_bits();
    let sign = bits >> 63;
    let exp = ((bits >> 52) & 0x7ff) as i32 - 1023;
    if exp >= 52 {
        return x;
    }
    if exp < 0 {
        if (bits << 1) == 0 {
            return x; // preserve +0.0 / -0.0
        }
        return if sign != 0 { -1.0 } else { 0.0 };
    }
    let frac_mask = (1u64 << (52 - exp)) - 1;
    if (bits & frac_mask) == 0 {
        return x;
    }
    let trunc = f64::from_bits(bits & !frac_mask);
    if sign != 0 { trunc - 1.0 } else { trunc }
}

/// Exact IEEE-754 `round(x)` (ties away from zero, matching `f64::round` / `libm::round`)
/// without `std` or `libm`.
#[inline]
pub(crate) fn round_f64(x: f64) -> f64 {
    let bits = x.to_bits();
    let sign_bit = bits & (1u64 << 63);
    let exp = ((bits >> 52) & 0x7ff) as i32 - 1023;
    if exp >= 52 {
        return x;
    }
    if exp < -1 {
        return f64::from_bits(sign_bit);
    }
    if exp == -1 {
        return f64::from_bits(sign_bit | 1.0f64.to_bits());
    }
    let frac_bits = (52 - exp) as u32;
    let half = 1u64 << (frac_bits - 1);
    let frac_mask = (1u64 << frac_bits) - 1;
    f64::from_bits((bits + half) & !frac_mask)
}

/// Convert a non-negative `f64` to an unsigned rational `(numerator, denominator)` using
/// continued fractions (ported from libultrahdr's `floatToUnsignedFractionImpl`).
pub(crate) fn float_to_unsigned_fraction(
    v: f64,
    max_numerator: u32,
    numerator: &mut u32,
    denominator: &mut u32,
) -> bool {
    if v.is_nan() || v < 0.0 || v > max_numerator as f64 {
        return false;
    }
    if v == 0.0 {
        *numerator = 0;
        *denominator = 1;
        return true;
    }
    let max_d: u64 = if v <= (max_numerator as f64) / (u32::MAX as f64) {
        u32::MAX as u64
    } else {
        floor_f64(max_numerator as f64 / v) as u64
    };
    *denominator = 1;
    let mut previous_d: u32 = 0;
    let mut current_v = v - floor_f64(v);
    const MAX_ITER: usize = 39;
    for _ in 0..MAX_ITER {
        let num_double = (*denominator as f64) * v;
        if num_double > max_numerator as f64 {
            return false;
        }
        *numerator = round_f64(num_double) as u32;
        if (num_double - (*numerator as f64)).abs() == 0.0 {
            return true;
        }
        current_v = 1.0 / current_v;
        let new_d = previous_d as f64 + floor_f64(current_v) * (*denominator as f64);
        if new_d > max_d as f64 || round_f64(new_d * v) > max_numerator as f64 {
            return true;
        }
        previous_d = *denominator;
        if new_d > u32::MAX as f64 {
            return false;
        }
        *denominator = new_d as u32;
        current_v -= floor_f64(current_v);
    }
    *numerator = round_f64((*denominator as f64) * v) as u32;
    true
}

/// Convert a finite `f64` to an exact `zenpixels::SignedFraction` via continued fractions.
#[allow(dead_code)]
pub(crate) fn f64_to_signed_fraction(value: f64) -> Option<SignedFraction> {
    if !value.is_finite() {
        return None;
    }
    let limit = if value < 0.0 {
        i32::MIN.unsigned_abs()
    } else {
        i32::MAX as u32
    };
    let (mut n, mut d) = (0u32, 1u32);
    if !float_to_unsigned_fraction(value.abs(), limit, &mut n, &mut d) {
        return None;
    }
    let signed_n = if value < 0.0 {
        n.wrapping_neg() as i32
    } else {
        n as i32
    };
    SignedFraction::try_new(signed_n, d)
}

/// Convert a finite non-negative `f64` to an exact `zenpixels::UnsignedFraction` via continued fractions.
#[allow(dead_code)]
pub(crate) fn f64_to_unsigned_fraction(value: f64) -> Option<UnsignedFraction> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let (mut n, mut d) = (0u32, 1u32);
    if !float_to_unsigned_fraction(value, u32::MAX, &mut n, &mut d) {
        return None;
    }
    UnsignedFraction::try_new(n, d)
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    #[test]
    fn bit_level_floor_and_round_match_std_bits() {
        for value in [
            f64::NEG_INFINITY,
            -0.0,
            0.0,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            f64::MAX,
            -f64::MAX,
            f64::INFINITY,
            0.5,
            -0.5,
            1.5,
            -1.5,
            0.49999999999999994,
            -0.49999999999999994,
            1.9999999999999998,
            -1.9999999999999998,
        ] {
            assert_eq!(
                floor_f64(value).to_bits(),
                value.floor().to_bits(),
                "floor({value})"
            );
            assert_eq!(
                round_f64(value).to_bits(),
                value.round().to_bits(),
                "round({value})"
            );
        }
        let mut bits = 0x51d734f03e991b65u64;
        for _ in 0..16384 {
            bits ^= bits << 13;
            bits ^= bits >> 7;
            bits ^= bits << 17;
            let value = f64::from_bits(bits);
            if value.is_nan() {
                continue;
            }
            assert_eq!(floor_f64(value).to_bits(), value.floor().to_bits());
            assert_eq!(round_f64(value).to_bits(), value.round().to_bits());
        }
        for n in -1024..=1024 {
            let value = f64::from(n) * 0.5;
            assert_eq!(round_f64(value).to_bits(), value.round().to_bits());
        }
    }

    #[test]
    fn tiny_gamma_approximates_exact() {
        let f = f64_to_unsigned_fraction(0.000_000_1).unwrap();
        assert_eq!(f.numerator, 1);
        assert_eq!(f.denominator.get(), 10_000_000);
        assert!((f.to_f64() - 0.000_000_1).abs() < 1e-12);
    }
}
