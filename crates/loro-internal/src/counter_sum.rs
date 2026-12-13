//! Reversible Counter accumulation. Finite binary64 inputs are integer
//! multiples of 2^-1074. Keep the exact sum of those units and round once
//! when exposing a value.

use loro_common::{LoroError, LoroResult};
use num::{BigInt, Signed, ToPrimitive, Zero};

/// Most counters fit exactly in one finite double. Promote on the first
/// inexact addition, including overflow. The box keeps other containers'
/// diffs and rollback records small.
#[derive(Debug, Clone)]
pub struct CounterSum(Repr);

#[derive(Debug, Clone)]
enum Repr {
    Small(f64),
    Wide(Box<Wide>),
}

#[derive(Debug, Clone, Default)]
struct Wide {
    units: BigInt,
    // A retreat removes occurrences, including NaN. Negating the operand
    // instead would turn +infinity into an additional -infinity.
    // At most 2^64 peers with fewer than 2^31 operations each.
    positive_inf: i128,
    negative_inf: i128,
    nan: i128,
}

impl Default for CounterSum {
    fn default() -> Self {
        Self(Repr::Small(0.))
    }
}

impl From<f64> for CounterSum {
    fn from(x: f64) -> Self {
        let mut sum = Self::default();
        sum.add(x, false);
        sum
    }
}

impl Wide {
    fn add(&mut self, x: f64, retreat: bool) {
        if x.is_finite() {
            let bits = x.to_bits();
            let exp = ((bits >> 52) & 0x7ff) as usize;
            let mantissa = (bits & ((1 << 52) - 1)) | (u64::from(exp != 0) << 52);
            let units = BigInt::from(mantissa) << exp.saturating_sub(1);
            if x.is_sign_negative() ^ retreat {
                self.units -= units;
            } else {
                self.units += units;
            }
        } else {
            let count = if x.is_nan() {
                &mut self.nan
            } else if x.is_sign_positive() {
                &mut self.positive_inf
            } else {
                &mut self.negative_inf
            };
            *count += if retreat { -1 } else { 1 };
        }
    }

    fn value(&self) -> f64 {
        let positive = self.positive_inf > 0 || self.negative_inf < 0;
        let negative = self.negative_inf > 0 || self.positive_inf < 0;
        if self.nan != 0 || (positive && negative) {
            return f64::NAN;
        }
        if positive {
            return f64::INFINITY;
        }
        if negative {
            return f64::NEG_INFINITY;
        }

        let sign = u64::from(self.units.is_negative()) << 63;
        let n = self.units.magnitude();
        let shift = n.bits().saturating_sub(53);
        if shift > 2045 {
            return f64::from_bits(sign | f64::INFINITY.to_bits());
        }
        // For subnormals and the first normal binade the bits already
        // encode the number of units. Otherwise retain the top 53 bits.
        let mut high = (n >> shift).to_u64().unwrap();
        if shift > 0
            && n.bit(shift - 1)
            && (high & 1 != 0 || n.trailing_zeros().unwrap() < shift - 1)
        {
            high += 1; // round to nearest, ties to even
        }
        // The implicit one increments the biased exponent, as does a
        // rounding carry. At the upper endpoint the latter yields infinity.
        f64::from_bits(sign | ((shift << 52) + high))
    }
}

impl CounterSum {
    fn wide(&mut self) -> &mut Wide {
        if let Repr::Small(x) = self.0 {
            let mut wide = Box::<Wide>::default();
            wide.add(x, false);
            self.0 = Repr::Wide(wide);
        }
        let Repr::Wide(wide) = &mut self.0 else {
            unreachable!()
        };
        wide
    }

    pub(crate) fn add(&mut self, x: f64, retreat: bool) {
        if let Repr::Small(old) = self.0 {
            let y = if retreat { -x } else { x };
            let sum = old + y;
            // FastTwoSum with the larger magnitude first. The residual
            // is zero exactly when the smaller addend is recovered.
            let (large, small) = if old.abs() >= y.abs() {
                (old, y)
            } else {
                (y, old)
            };
            if sum.is_finite() && sum - large == small {
                self.0 = Repr::Small(sum);
                return;
            }
        }
        self.wide().add(x, retreat);
    }

    pub(crate) fn merge(&mut self, other: Self) {
        match other.0 {
            Repr::Small(x) => self.add(x, false),
            Repr::Wide(rhs) => {
                let wide = self.wide();
                wide.units += rhs.units;
                wide.positive_inf += rhs.positive_inf;
                wide.negative_inf += rhs.negative_inf;
                wide.nan += rhs.nan;
            }
        }
    }

    pub(crate) fn subtract(&mut self, other: Self) {
        match other.0 {
            Repr::Small(x) => self.add(x, true),
            Repr::Wide(rhs) => {
                let wide = self.wide();
                wide.units -= rhs.units;
                wide.positive_inf -= rhs.positive_inf;
                wide.negative_inf -= rhs.negative_inf;
                wide.nan -= rhs.nan;
            }
        }
    }

    pub(crate) fn is_zero(&self) -> bool {
        match &self.0 {
            Repr::Small(x) => *x == 0.,
            Repr::Wide(w) => {
                w.units.is_zero() && w.positive_inf == 0 && w.negative_inf == 0 && w.nan == 0
            }
        }
    }

    pub fn needs_multiple_increments(&self) -> bool {
        match &self.0 {
            Repr::Small(_) => false,
            Repr::Wide(w) => {
                w.nan == 0
                    && w.positive_inf == 0
                    && w.negative_inf == 0
                    && (w.units.bits() > 2098
                        || w.units.bits() - w.units.trailing_zeros().unwrap_or(0) > 53)
            }
        }
    }

    pub fn value(&self) -> f64 {
        match &self.0 {
            Repr::Small(x) => *x,
            Repr::Wide(wide) => wide.value(),
        }
    }

    /// Reauthor a sum as ordinary binary64 increments. Each finite high
    /// part exposes another 53 bits. A finite sum beyond MAX needs one
    /// operation per MAX, so never expand an arbitrary snapshot integer
    /// without a bound. Reading, syncing and checkout do not expand it.
    pub(crate) fn into_increments(mut self) -> LoroResult<Vec<f64>> {
        if let Repr::Wide(w) = &self.0 {
            if w.nan != 0 || w.positive_inf != 0 || w.negative_inf != 0 {
                return Ok(vec![self.value()]);
            }
            // Limit expansion of one synthetic edit to about 2^16 MAXs.
            if w.units.bits() > 2098 + 16 {
                return Err(LoroError::ArgErr("counter delta too large to copy".into()));
            }
        }
        let mut out = Vec::new();
        loop {
            let high = self.value().clamp(-f64::MAX, f64::MAX);
            out.push(high);
            self.add(high, true);
            if self.is_zero() {
                return Ok(out);
            }
        }
    }

    /// Preserve the low bits while an unmodified JS diff is live. This is
    /// the same bounded representation used for a snapshot, minus its prefix.
    #[cfg(feature = "wasm")]
    pub fn diff_tail(&self) -> Option<Vec<u8>> {
        if !self.needs_multiple_increments() {
            return None;
        }
        let mut bytes = Vec::new();
        self.encode(&mut bytes);
        Some(bytes.split_off(8))
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        match &self.0 {
            Repr::Small(_) => 0,
            Repr::Wide(wide) => {
                std::mem::size_of::<Wide>() + wide.units.bits().div_ceil(64) as usize * 8
            }
        }
    }

    /// Internal KV encoding. On the wire the extra bytes go in separate
    /// snapshot metadata so existing readers still see an eight-byte value.
    pub(crate) fn encode(&self, mut w: impl std::io::Write) {
        let value = self.value();
        loro_common::write_all_infallible(&mut w, &value.to_le_bytes());
        let Repr::Wide(wide) = &self.0 else { return };
        let shift = wide.units.trailing_zeros().unwrap_or(0);
        if value.is_finite() && wide.units.bits() - shift <= 53 {
            return;
        }
        // Trim low zero bits. E.g. 2^53 + 1 needs seven mantissa bytes
        // instead of the 141 bytes its unscaled integer would take.
        let mantissa = (&wide.units >> shift).to_signed_bytes_le();
        let data = (
            wide.positive_inf,
            wide.negative_inf,
            wide.nan,
            shift,
            mantissa.as_slice(),
        );
        postcard::to_io(&data, w).expect("in-memory counter encoding");
    }

    pub fn decode(value: f64, tail: &[u8]) -> LoroResult<Self> {
        if tail.is_empty() {
            let mut sum = Self::default();
            sum.add(value, false);
            return Ok(sum);
        }
        let ((positive_inf, negative_inf, nan, shift, bytes), rest) =
            postcard::take_from_bytes::<(i128, i128, i128, u64, &[u8])>(tail)
                .map_err(|_| LoroError::DecodeDataCorruptionError)?;
        // A finite delta has at most 2098 bits in subnormal units. Even
        // the entire ID space adds fewer than 2^95 such deltas. Bound
        // both allocation and shift before constructing the integer.
        const BITS: u64 = 2098 + 95;
        if !rest.is_empty()
            || bytes.is_empty()
            || bytes.len() > BITS.div_ceil(8) as usize
            || shift >= BITS
            || [positive_inf, negative_inf, nan]
                .iter()
                .any(|n| !(0..1i128 << 95).contains(n))
        {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        let units = BigInt::from_signed_bytes_le(bytes) << shift;
        if units.bits() > BITS {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        let sum = Self(Repr::Wide(Box::new(Wide {
            units,
            positive_inf,
            negative_inf,
            nan,
        })));
        if sum.value().to_bits() != value.to_bits() {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        Ok(sum)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use num::BigRational;

    fn roundtrip(sum: &CounterSum) -> CounterSum {
        let mut buf = Vec::new();
        sum.encode(&mut buf);
        let value = f64::from_le_bytes(buf[..8].try_into().unwrap());
        assert_eq!(value.to_bits(), sum.value().to_bits());
        CounterSum::decode(value, &buf[8..]).unwrap()
    }

    #[test]
    fn common_case_stays_small_and_promotes_only_when_needed() {
        let mut sum = CounterSum::default();
        for x in [
            0.5,
            1.,
            -0.5,
            -1.,
            f64::from_bits(1),
            -f64::from_bits(1),
            2f64.powi(53),
        ] {
            sum.add(x, false);
            assert!(matches!(sum.0, Repr::Small(_)));
        }
        sum.add(1., false);
        assert!(sum.needs_multiple_increments());
        sum = roundtrip(&sum);
        sum.add(2f64.powi(53), true);
        assert_eq!(sum.value(), 1.);
        assert!(matches!(roundtrip(&sum).0, Repr::Small(1.)));
    }

    #[test]
    fn arbitrary_mantissas_match_rational_arithmetic() {
        // Use a second, independent rounding implementation as the oracle.
        let mut seed = 0xe10f_23a7_0123_4567u64;
        for _ in 0..40 {
            let mut sum = CounterSum::default();
            let mut expected = BigRational::zero();
            for _ in 0..12 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let x = f64::from_bits(seed);
                if !x.is_finite() {
                    continue;
                }
                expected += BigRational::from_float(x).unwrap();
                sum.add(x, false);
                assert_eq!(sum.value().to_bits(), expected.to_f64().unwrap().to_bits());
                sum = roundtrip(&sum);
            }
            let mut copy = CounterSum::default();
            for part in sum.clone().into_increments().unwrap() {
                copy.add(part, false);
            }
            copy.subtract(sum);
            assert!(copy.is_zero());
        }
    }

    #[test]
    fn rejects_invalid_checkpoint_residuals() {
        let tail = |count: i128, shift: u64, bytes: &[u8]| {
            postcard::to_stdvec(&(count, 0i128, 0i128, shift, bytes)).unwrap()
        };
        for invalid in [
            tail(-1, 0, &[1]),
            tail(1 << 95, 0, &[1]),
            tail(0, u64::MAX, &[1]),
            tail(0, 0, &[]),
            tail(0, 0, &[0; 276]),
            tail(0, 2192, &[2]),
            tail(0, 1074, &[2]),
            vec![0; 2],
        ] {
            assert!(CounterSum::decode(1., &invalid).is_err());
        }
        let mut good = tail(0, 1074, &[1]);
        assert!(CounterSum::decode(1., &good).is_ok());
        good.push(0);
        assert!(CounterSum::decode(1., &good).is_err());
    }
}
