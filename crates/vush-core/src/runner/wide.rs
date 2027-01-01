//! Exact unsigned 256-bit arithmetic for the rate schedule, std only.
//!
//! Products are built from 64-bit halves, and division shifts one bit at a
//! time.

/// The low 64 bits of a `u128`.
const LOW: u128 = u64::MAX as u128;

/// An unsigned 256-bit number. The fields are ordered high then low, so the
/// derived order is the numeric one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Wide {
    hi: u128,
    lo: u128,
}

impl Wide {
    pub(super) fn from(value: u128) -> Wide {
        Wide { hi: 0, lo: value }
    }

    /// The exact product of `a` and `b`.
    pub(super) fn product(a: u128, b: u128) -> Wide {
        let (a_hi, a_lo) = (a >> 64, a & LOW);
        let (b_hi, b_lo) = (b >> 64, b & LOW);
        // Each part multiplies two numbers below 2⁶⁴, so none overflows.
        let low = a_lo * b_lo;
        let cross_a = a_hi * b_lo;
        let cross_b = a_lo * b_hi;
        let high = a_hi * b_hi;
        // Bits 64 to 191: three numbers below 2⁶⁴, so the sum fits.
        let middle = (low >> 64) + (cross_a & LOW) + (cross_b & LOW);
        Wide {
            hi: high + (cross_a >> 64) + (cross_b >> 64) + (middle >> 64),
            lo: (middle << 64) | (low & LOW),
        }
    }

    pub(super) fn add(self, other: Wide) -> Wide {
        let (lo, carry) = self.lo.overflowing_add(other.lo);
        let hi = self
            .hi
            .checked_add(other.hi)
            .and_then(|hi| hi.checked_add(u128::from(carry)))
            .expect("the schedule's bounds keep every sum below 256 bits");
        Wide { hi, lo }
    }

    pub(super) fn sub(self, other: Wide) -> Wide {
        let (lo, borrow) = self.lo.overflowing_sub(other.lo);
        let hi = self
            .hi
            .checked_sub(other.hi)
            .and_then(|hi| hi.checked_sub(u128::from(borrow)))
            .expect("the schedule only takes a smaller number from a larger one");
        Wide { hi, lo }
    }

    /// The quotient and remainder of `self` over `divisor`.
    ///
    /// # Panics
    ///
    /// When `divisor` is zero or the quotient doesn't fit `u128`.
    pub(super) fn div_rem(self, divisor: u128) -> (u128, u128) {
        assert!(divisor != 0, "the schedule never divides by zero");
        assert!(
            self.hi < divisor,
            "the schedule's bounds keep every quotient within u128"
        );
        if self.hi == 0 {
            return (self.lo / divisor, self.lo % divisor);
        }
        // Long division, a bit of `lo` at a time. The remainder starts as
        // `hi` and stays below the divisor.
        let mut quotient = 0;
        let mut remainder = self.hi;
        for bit in (0..u128::BITS).rev() {
            // The bit shifted out of the top of the remainder.
            let carry = remainder >> (u128::BITS - 1) != 0;
            remainder = (remainder << 1) | ((self.lo >> bit) & 1);
            if carry || remainder >= divisor {
                remainder = remainder.wrapping_sub(divisor);
                quotient |= 1 << bit;
            }
        }
        (quotient, remainder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn products_match_u128_where_they_fit() {
        for (a, b) in [
            (0, 7),
            (1, u128::MAX),
            (u64::MAX.into(), u64::MAX.into()),
            (3, 1 << 100),
        ] {
            assert_eq!(Wide::product(a, b), Wide::from(a * b));
        }
    }

    #[test]
    fn the_largest_product_is_exact() {
        assert_eq!(
            Wide::product(u128::MAX, u128::MAX),
            Wide {
                hi: u128::MAX - 1,
                lo: 1
            }
        );
    }

    #[test]
    fn sums_and_differences_carry() {
        let carried = Wide::from(u128::MAX).add(Wide::from(1));
        assert_eq!(carried, Wide { hi: 1, lo: 0 });
        assert_eq!(carried.sub(Wide::from(1)), Wide::from(u128::MAX));
    }

    #[test]
    fn a_wide_division_is_exact() {
        let divisor = (1 << 95) - 1;
        let quotient = (1 << 100) + 7;
        let dividend = Wide::product(quotient, divisor).add(Wide::from(divisor - 1));
        assert_eq!(dividend.div_rem(divisor), (quotient, divisor - 1));
        assert_eq!(Wide::from(1_000).div_rem(7), (142, 6));
        // A divisor above half of `u128`, where the remainder's shift carries.
        let largest = Wide::product(u128::MAX, u128::MAX);
        assert_eq!(largest.div_rem(u128::MAX), (u128::MAX, 0));
    }
}
