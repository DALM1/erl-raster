//! Fixed-point arithmetic shared by every deterministic kernel.
//!
//! Two helpers carry the whole core: the rounded division by 255 used everywhere a coverage or an
//! alpha blends a channel, and the 16.16 mapping from a destination index to the source position it
//! samples. Both are written so that an eight-lane NEON register reproduces the scalar value exactly,
//! which is what lets the conformance test demand equality rather than a tolerance.

/// Fractional bits of every fixed-point product in the core.
pub const FRAC_BITS: u32 = 16;

/// One, in 16.16.
pub const ONE: i32 = 1 << FRAC_BITS;

/// Half of one, in 16.16. Used to round a sample position to the nearest texel.
pub const HALF: i32 = ONE / 2;

/// Divides by 255 with round-to-nearest.
///
/// The numerator must not exceed `255 * 255`. The identity used is
/// `x / 255 == (x + 128 + ((x + 128) >> 8)) >> 8`, which is exact over that range and, more
/// importantly here, expresses itself as add and shift on sixteen-bit lanes.
#[inline]
#[must_use]
pub const fn div_255(numerator: u32) -> u8 {
    let biased = numerator + 128;
    ((biased + (biased >> 8)) >> 8) as u8
}

/// Multiplies two channel values, both scaled to `0..=255`.
#[inline]
#[must_use]
pub const fn mul_u8(a: u8, b: u8) -> u8 {
    div_255(a as u32 * b as u32)
}

/// Divides a running sum by the number of taps it accumulated, rounding to nearest.
///
/// The sum must be bounded by `255 * count`. Callers enforce the radius ceiling that guarantees it.
#[inline]
#[must_use]
pub const fn div_round(sum: u32, count: u32) -> u8 {
    ((sum + count / 2) / count) as u8
}

/// A tap count with the division its running sum needs replaced by a multiply.
///
/// The box passes normalise every pixel with [`div_round`], and the divisor is a *runtime* value: it
/// depends on the radius the caller asked for. A compiler cannot turn a division by a value it
/// cannot see into anything cheaper than a division, and on most cores a division is the most
/// expensive instruction in the inner loop -- the four channels of a pixel, six times over a region,
/// is where a blur spends most of its time.
///
/// The divisor is the same for a whole pass and every sum the pass produces is bounded by
/// `255 * count`, so the reciprocal can be resolved once and the division replaced by one multiply.
/// `magic` is `ceil(2^32 / count)`, and `((sum + count / 2) * magic) >> 32` is not an approximation of
/// [`div_round`] over `0..=255 * count`: it is the identical integer, and the module test below
/// checks that exhaustively rather than arguing it.
///
/// The bound is what makes it exact. Writing `count * magic = 2^32 + error` with
/// `0 <= error <= count - 1`, the product `n * magic / 2^32` overshoots `n / count` by
/// `n * error / (count * 2^32)`, which can only change the floor when it reaches the next integer.
/// The worst case is `n * error < 2^32`, and over the largest radius the core allows
/// (`255 * 513 * 512` is under `2^27`) it holds with four orders of magnitude to spare.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TapDivisor {
    magic: u64,
    half: u32,
    count: u32,
}

impl TapDivisor {
    /// Resolves the reciprocal a pass over `count` taps will use.
    ///
    /// `count` is the tap count, `2 * radius + 1`, and is at least one.
    #[inline]
    #[must_use]
    pub const fn new(count: u32) -> Self {
        debug_assert!(count >= 1);
        // `ceil(2^32 / count)`, and `count` is never zero, so the rounding-up form is well behaved.
        Self {
            magic: (1u64 << 32).div_ceil(count as u64),
            half: count / 2,
            count,
        }
    }

    /// Normalises one running sum, producing the byte [`div_round`] would produce.
    #[inline]
    #[must_use]
    pub const fn normalise(&self, sum: u32) -> u8 {
        (((sum + self.half) as u64 * self.magic) >> 32) as u8
    }

    /// Normalises a running sum that already carries the rounding bias.
    ///
    /// A box pass can keep `sum + half` in its scratch instead of `sum`, paying the bias once when the
    /// scratch is seeded rather than once per pixel per pass. The bias is a constant, so the sliding
    /// update `sum += entering - leaving` that carries the scratch forward is the same one either way,
    /// and the byte this produces is the byte [`normalise`](Self::normalise) produces:
    /// `normalise(sum) == normalise_biased(sum + half)` for every sum a pass can hold.
    #[inline]
    #[must_use]
    pub const fn normalise_biased(&self, biased: u32) -> u8 {
        ((biased as u64 * self.magic) >> 32) as u8
    }

    /// The tap count this divisor normalises for.
    #[inline]
    #[must_use]
    pub const fn count(&self) -> u32 {
        self.count
    }

    /// The reciprocal the multiply uses, in the wide form the scalar path keeps it in.
    ///
    /// Read by the vector path, which forms the identical product in sixteen-bit lanes: a widening
    /// multiply widens two sixteen-bit lanes into one thirty-two-bit one, so the vector form splits
    /// this into its high and low halves and reassembles `(sum + half) * magic >> 32` from the two
    /// partial products. The result is an integer identity, not a second approximation.
    #[inline]
    #[must_use]
    pub const fn magic(&self) -> u64 {
        self.magic
    }

    /// The bias added to every running sum before the multiply, so the shift rounds to nearest.
    #[inline]
    #[must_use]
    pub const fn half(&self) -> u32 {
        self.half
    }
}

/// A tap count whose normalisation compresses into sixteen-bit lanes.
///
/// [`TapDivisor`] normalises with a thirty-two-bit reciprocal and a fixed shift of thirty-two, which is
/// the widest the scalar path can hold. On NEON that forces a widening multiply two lanes wide and a
/// separate shift per half, so eight output bytes cost four multiplies and four shifts. A `u16`
/// widening multiply is four lanes wide, twice as many per register, which is why the vertical box pass
/// would rather keep its whole scratch in sixteen bits and pay the narrow form.
///
/// The same reciprocal idea works with a smaller shift: `magic = ceil(2^shift / count)` and
/// `(n * magic) >> shift` are `floor(n / count)` for every `n` a pass can hold, provided the shift is
/// large enough. Writing `count * magic = 2^shift + error` with `0 <= error <= count - 1`, the product
/// `n * magic / 2^shift` overshoots `n / count` by `n * error / (count * 2^shift)`, and over the whole
/// range `0..=255 * count + count / 2` the worst case lifts the floor only once `error` reaches the
/// next integer -- that is, `(255 * count + count / 2) * (count - 1) < 2^shift`. The search below takes
/// the smallest shift that satisfies it with `magic` still inside sixteen bits, and that pair runs out
/// of room at a count of 181, a blur radius of 90. The wide path stays as the fallback past it rather
/// than being replaced.
///
/// The search takes the smallest shift that satisfies its bound. Every shift the pass dispatches a
/// kernel on is at least nine, so the eight-lane form can always split it into the eight bits a
/// narrowing of a sixteen-bit lane takes and the rest, which comes off each thirty-two-bit half the
/// widening multiply produced. The single tap -- a shift of one -- never reaches a kernel, because the
/// reference answers it before one is asked.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct NarrowDivisor {
    magic: u16,
    shift: u32,
    half: u16,
}

impl NarrowDivisor {
    /// Resolves the sixteen-bit reciprocal a pass over `count` taps can use, if one exists.
    ///
    /// `count` is the tap count, `2 * radius + 1`. Every odd tap count from three to 181 has one; past
    /// that the reciprocal no longer fits in the sixteen-bit lanes the narrow path is built around, and
    /// the caller is told so instead of being handed a form that would be a fraction of a byte off.
    #[inline]
    #[must_use]
    pub const fn new(count: u32) -> Option<Self> {
        debug_assert!(count >= 1);
        // The largest value the biased scratch can hold: a window saturated at 255, plus the bias.
        let largest = 255 * count + count / 2;
        // The two conditions on the shift are a lower and an upper bound, so the smallest shift that
        // satisfies both has a closed form and the search is two bit-lengths and a compare. The bound
        // `largest * (count - 1) < 2^shift` first holds one past the bit length of that product, and
        // `magic <= 65535` -- which is `2^shift <= 65535 * count` -- first holds at the bit length of
        // that product. A shift is the smaller bound when it sits under the larger; when it does not,
        // no shift satisfies both and the caller is told no reciprocal exists.
        let product = largest as u64 * (count as u64 - 1);
        let ceiling = 65535u64 * count as u64;
        // `64 - leading_zeros` is `floor(log2) + 1` for a nonzero value and zero for zero; the smallest
        // shift is clamped up to one, the floor the original search started from. The clamp is written
        // out rather than `max` because `u32::max` is not a constant function on every toolchain the
        // core has to build on.
        let bits = 64 - product.leading_zeros();
        let shift = if bits < 1 { 1 } else { bits };
        if shift > 63 - ceiling.leading_zeros() {
            return None;
        }
        Some(Self {
            magic: (1u64 << shift).div_ceil(count as u64) as u16,
            shift,
            half: (count / 2) as u16,
        })
    }

    /// Normalises one biased running sum, producing the byte [`TapDivisor::normalise_biased`] produces.
    ///
    /// The sum must already carry the rounding bias, and must be a value a pass over this divisor's tap
    /// count can hold -- which is what keeps the product inside thirty-two bits, and what the module
    /// test checks exhaustively rather than assumes.
    #[inline]
    #[must_use]
    pub const fn normalise_biased(&self, biased: u16) -> u8 {
        ((biased as u32 * self.magic as u32) >> self.shift) as u8
    }

    /// The reciprocal the multiply uses, sized for a sixteen-bit lane.
    #[inline]
    #[must_use]
    pub const fn magic(&self) -> u16 {
        self.magic
    }

    /// The right shift the product takes, resolved with the reciprocal.
    #[inline]
    #[must_use]
    pub const fn shift(&self) -> u32 {
        self.shift
    }

    /// The bias a pass seeds into its scratch, the biased form of `count / 2`.
    #[inline]
    #[must_use]
    pub const fn half(&self) -> u16 {
        self.half
    }
}

/// Multiplies two 16.16 values.
#[inline]
#[must_use]
pub const fn mul_fixed(a: i32, b: i32) -> i32 {
    (((a as i64) * (b as i64)) >> FRAC_BITS) as i32
}

/// Maps an index in `0..dst_len` to the source position it samples, in 16.16.
///
/// The mapping is centre-aligned: destination pixel `i` covers `[i, i+1)` and samples the centre of
/// the corresponding source interval. Without that half-texel alignment, scaling up and back down
/// shifts the whole image by half a pixel at every step, which is exactly the kind of drift the
/// conformance test would then have to forgive.
#[inline]
#[must_use]
pub fn sample_fixed(dst_index: u32, src_len: u32, dst_len: u32) -> i32 {
    debug_assert!(dst_len > 0 && src_len > 0);
    let numerator = (2 * dst_index as u64 + 1) * src_len as u64 * (1 << (FRAC_BITS - 1));
    let position = (numerator / dst_len as u64) as i64 - (1 << (FRAC_BITS - 1));
    position as i32
}

/// Splits a 16.16 value into its integral part and its `0..=65535` fraction.
#[inline]
#[must_use]
pub const fn split_fixed(value: i32) -> (i32, i32) {
    (value >> FRAC_BITS, value & (ONE - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn division_by_255_is_exact_on_every_product_of_two_channels() {
        // The identity is only claimed over this range, so this is the range that gets checked, and
        // exhaustively: a sampled test would leave exactly the boundary cases that matter.
        for a in 0..=255u32 {
            for b in 0..=255u32 {
                let expected = ((a * b) as f64 / 255.0).round() as u8;
                assert_eq!(div_255(a * b), expected, "div_255({a} * {b})");
            }
        }
    }

    #[test]
    fn centre_mapping_is_symmetric() {
        // The first and the last destination pixel of a symmetric scale must be symmetric about the
        // centre of the source, otherwise the sampler is off by a half texel. The mapping is expressed
        // in texel-centre coordinates, where texel `j` sits at integer `j`, so the source's own centre
        // is `(src_len - 1) / 2` and the two ends have to add up to twice that. The tempting `src_len`
        // is one texel too far: it would only hold if texels sat at `j + 0.5`, and it is the identity
        // resample, which samples exact texel centres, that rules that convention out.
        let src_len = 4;
        let first = sample_fixed(0, src_len, 8);
        let last = sample_fixed(7, src_len, 8);
        assert_eq!(
            first + last,
            (src_len as i32 - 1) * ONE,
            "the two ends should average to the source centre"
        );
    }

    #[test]
    fn splitting_recovers_integral_and_fraction() {
        let value = (3 << FRAC_BITS) | 0x7FFF;
        let (integral, fraction) = split_fixed(value);
        assert_eq!(integral, 3);
        assert_eq!(fraction, 0x7FFF);
    }

    #[test]
    fn the_reciprocal_normalises_exactly_over_every_tap_count_and_sum() {
        // `TapDivisor` is only allowed to exist if it returns the byte `div_round` returns, for every
        // tap count the core can ask for and every sum the blur can accumulate. That is the whole
        // range -- `255 * count` is what a window of taps saturated at 255 produces -- and it is
        // checked rather than argued, because the day it stops holding every blurred pixel is wrong.
        let largest_count = 2 * crate::op::MAX_BLUR_RADIUS + 1;
        for count in 1..=largest_count {
            let divisor = TapDivisor::new(count);
            assert_eq!(divisor.count(), count);
            for sum in 0..=255 * count {
                assert_eq!(
                    divisor.normalise(sum),
                    div_round(sum, count),
                    "count {count}, sum {sum}"
                );
                // The passes keep `sum + half` in their scratch, so the biased form has to land on
                // the same byte as the plain one for every sum a pass can hold -- an off-by-one here
                // would shift every blurred pixel rather than raise anything.
                assert_eq!(
                    divisor.normalise_biased(sum + divisor.half()),
                    div_round(sum, count),
                    "biased, count {count}, sum {sum}"
                );
            }
        }
    }

    #[test]
    fn the_reciprocal_rounds_to_nearest_like_the_division_it_replaces() {
        // Two hand-checkable corners: a sum that sits exactly on a half rounds up, and the largest
        // sum a five-tap window can hold stays inside the byte the division produced.
        let divisor = TapDivisor::new(5);
        assert_eq!(divisor.normalise(2), 0);
        assert_eq!(divisor.normalise(3), 1);
        assert_eq!(divisor.normalise(255 * 5), 255);
    }

    #[test]
    fn the_narrow_reciprocal_matches_the_wide_one_wherever_it_exists() {
        // The narrow form is allowed to exist only if it returns the byte the wide form returns, for
        // every tap count it claims and every biased sum a pass can hold. It is not derived from the
        // wide one, so nothing but this check ties them together -- and the day they disagree every
        // vertical box pixel past the first row is wrong.
        let largest_count = 2 * crate::op::MAX_BLUR_RADIUS + 1;
        for count in 1..=largest_count {
            let Some(narrow) = NarrowDivisor::new(count) else {
                continue;
            };
            let wide = TapDivisor::new(count);
            for sum in 0..=255 * count {
                let biased = sum + count / 2;
                assert_eq!(
                    narrow.normalise_biased(biased as u16),
                    wide.normalise_biased(biased),
                    "count {count}, sum {sum}"
                );
            }
        }
    }

    #[test]
    fn the_narrow_reciprocal_reaches_radius_ninety_and_no_further() {
        // The coverage is what the vertical pass's dispatch turns on: past the last count that has a
        // narrow form the pass has to fall back, and getting the boundary wrong in either direction is
        // either a silent byte error or a slower path taken for no reason.
        assert!(NarrowDivisor::new(181).is_some());
        assert!(NarrowDivisor::new(182).is_none());
    }
}
