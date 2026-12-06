//! The vectorised compositing row.
//!
//! NEON is architecture-guaranteed on `aarch64`: unlike 32-bit ARM, where Advanced SIMD is an optional
//! extension that has to be detected at run time, every AArch64 core has it. There is therefore no
//! runtime probe here and no fallback path that has to be reachable on the target architecture, only a
//! compile-time one for the machines the open-source benchmark also has to build on.
//!
//! The loop is exact, not approximate. It computes the same `(x + 128 + ((x + 128) >> 8)) >> 8` the
//! scalar path computes, on eight lanes instead of one, and it blends pixels with a zero coverage
//! instead of skipping them, which yields the identical byte because zero ink plus a full-strength
//! backdrop is the backdrop. That is what lets the conformance test demand equality rather than a
//! tolerance, and it is worth more than any amount of extra speed: an approximate fast path is a
//! backend the dispatcher cannot be allowed to pick.

use erl_raster_core::geom::Rect;
use erl_raster_core::image::Color;
use erl_raster_core::reference::HorizontalPlan;

/// Whether a vectorised path exists for this build.
#[must_use]
pub const fn is_available() -> bool {
    cfg!(target_arch = "aarch64")
}

/// The name this path reports, so a report on a laptop does not claim a NEON pipeline it never ran.
#[must_use]
pub const fn report_name() -> &'static str {
    if is_available() {
        "aarch64 NEON"
    } else {
        "scalar reference (no vector path for this architecture)"
    }
}

/// Blends a row of glyph coverage onto the target, vectorised where possible.
///
/// The tail, fewer than eight pixels, is finished inline rather than handed back to the reference. A
/// mask is 26 pixels wide in the published load, so the tail is on almost every row, and a cross-crate
/// call per row costs more in entry and return than the two pixels it blends. The arithmetic is the
/// reference's term for term — the same `mul_u8` and the same saturating add — and the conformance
/// test holds both to the same bytes, so an epilogue that drifted from it by one rounding step would
/// be caught rather than believed.
///
/// The count of inked pixels the traversal accumulates is produced by the same walk, so it costs the
/// vector loop a compare and an add on lanes it has already loaded rather than a second scalar pass.
pub fn blend_span_row(
    target: &mut [u8],
    offset: usize,
    coverage: &[u8],
    color: Color,
    len: usize,
) -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { imp::blend_span_row(target, offset, coverage, color, len) }
    }

    #[cfg(not(target_arch = "aarch64"))]
    {
        // Reached only if a caller builds a vectorised backend on an architecture that has no vector
        // path. `CpuBackend::neon` refuses to exist there, so this is a safety net rather than a route
        // the runtime takes: it produces the right pixels slowly instead of failing.
        erl_raster_core::reference::blend_span_row(target, offset, coverage, color, len)
    }
}

/// One horizontal box pass, vectorised where the architecture allows it.
///
/// The contract is the reference's, to the byte. The window accumulation and the two clamped border
/// bands are left to [`erl_raster_core::reference::box_horizontal_with`]; only the interior band, the
/// one whose taps need no clamp, is handed to the assembly kernel.
pub fn box_horizontal(
    source: &[u8],
    source_stride: usize,
    region: Rect,
    radius: u32,
    output: &mut [u8],
) -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        imp::box_horizontal(source, source_stride, region, radius, output)
    }

    #[cfg(not(target_arch = "aarch64"))]
    {
        erl_raster_core::reference::box_horizontal(source, source_stride, region, radius, output)
    }
}

/// One vertical box pass, vectorised where the architecture allows it.
///
/// The vertical sweep has no clamped band to share: it is three row loops and every one of them walks
/// its whole row contiguously, so the whole pass is the kernel and it lives in the architecture module.
/// What the vector form does not change is the *order* — each column still sees the same adds and
/// subtractions in the same order — so the bytes match the reference.
pub fn box_vertical(
    source: &[u8],
    source_stride: usize,
    output_stride: usize,
    width: usize,
    height: usize,
    radius: u32,
    output: &mut [u8],
) -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        unsafe {
            imp::box_vertical(
                source,
                source_stride,
                output_stride,
                width,
                height,
                radius,
                output,
            )
        }
    }

    #[cfg(not(target_arch = "aarch64"))]
    {
        erl_raster_core::reference::box_vertical(
            source,
            source_stride,
            output_stride,
            width,
            height,
            radius,
            output,
        )
    }
}

/// One bilinear resample row, vectorised where the architecture allows it.
///
/// The geometry — the two source rows, the per-column plans, the two vertical fractions — is the
/// caller's and is handed in resolved, so the vector kernel evaluates the same blend the reference
/// evaluates and nothing else. Every column in the run is expected to sample two adjacent texels: a
/// clamped plan is the one shape the kernel cannot evaluate, and
/// [`erl_raster_core::reference::resample_with`] hands the run that stops before the first of them.
pub fn bilinear_row(
    source: &[u8],
    top: usize,
    bottom: usize,
    columns: &[HorizontalPlan],
    fraction_y: i32,
    inverse_y: i32,
    target: &mut [u8],
) {
    #[cfg(target_arch = "aarch64")]
    {
        unsafe {
            imp::bilinear_row(source, top, bottom, columns, fraction_y, inverse_y, target);
        }
    }

    #[cfg(not(target_arch = "aarch64"))]
    {
        erl_raster_core::reference::bilinear_row_scalar(
            source, top, bottom, columns, fraction_y, inverse_y, target,
        );
    }
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use core::arch::aarch64::*;
    use erl_raster_core::fixed::{mul_u8, NarrowDivisor, TapDivisor, HALF, ONE};
    use erl_raster_core::geom::Rect;
    use erl_raster_core::image::{Color, CHANNELS};
    use erl_raster_core::reference::HorizontalPlan;

    /// The scalar division by 255, on eight lanes.
    ///
    /// The inputs never exceed `255 * 255`, so the biased intermediate stays under `65536` and sixteen
    /// bits are enough. Widening to thirty-two would halve the throughput for a range that cannot
    /// occur.
    #[inline]
    unsafe fn divide_by_255(value: uint16x8_t) -> uint16x8_t {
        let biased = vaddq_u16(value, vdupq_n_u16(128));
        vshrq_n_u16::<8>(vaddq_u16(biased, vshrq_n_u16::<8>(biased)))
    }

    /// Blends one channel of eight pixels: ink scaled by coverage, plus the backdrop attenuated by the
    /// complement of that coverage.
    #[inline]
    unsafe fn blend_channel(backdrop: uint8x8_t, coverage: uint16x8_t, channel: u8) -> uint8x8_t {
        let complement = vsubq_u16(vdupq_n_u16(255), coverage);
        let ink = divide_by_255(vmulq_u16(vdupq_n_u16(u16::from(channel)), coverage));
        let remainder = divide_by_255(vmulq_u16(vmovl_u8(backdrop), complement));
        // Saturating, exactly like the scalar path: rounding both halves up can reach 256 and wrapping
        // there would turn a near-white pixel black.
        vmovn_u16(vqaddq_u16(ink, remainder))
    }

    pub unsafe fn blend_span_row(
        target: &mut [u8],
        offset: usize,
        coverage: &[u8],
        color: Color,
        len: usize,
    ) -> u64 {
        let mut index = 0usize;
        // The inked-pixel count the traversal accumulates. Each step adds at most one per lane, and a
        // row is bounded by `MAX_DIMENSION`, so eight pixels a step never reaches a sixteen-bit lane's
        // ceiling; the horizontal add at the end is the only reduction the count needs.
        let mut inked = vdupq_n_u16(0);

        while index + 8 <= len {
            // Eight pixels is four channels times eight, which is one `LD4`/`ST4` pair: the interleaved
            // layout deinterleaves for free, and the four planes come back in registers.
            let destination = target.as_mut_ptr().add(offset + index * CHANNELS);
            let lanes = vld1_u8(coverage.as_ptr().add(index));

            // A block whose coverage is entirely zero blends to the bytes already in the target -- a
            // zero coverage leaves the backdrop untouched term for term -- so the load, the modify and
            // the store are all skipped and only the counter advances. The published mask is mostly
            // transparent, so nearly half of a row's blocks take this branch and the arithmetic below
            // is not reached for them; the count is unchanged because a zero lane contributes none.
            if vmaxv_u8(lanes) == 0 {
                index += 8;
                continue;
            }

            let lanes = vmovl_u8(lanes);

            // A lane is one in exactly the pixels the scalar path counts and non-zero in exactly the
            // pixels it blends, so the count and the blend read the same zero test.
            let nonzero = vcgtq_u16(lanes, vdupq_n_u16(0));
            inked = vaddq_u16(inked, vandq_u16(nonzero, vdupq_n_u16(1)));

            let pixels = vld4_u8(destination);
            let blended = uint8x8x4_t(
                blend_channel(pixels.0, lanes, color.r),
                blend_channel(pixels.1, lanes, color.g),
                blend_channel(pixels.2, lanes, color.b),
                blend_channel(pixels.3, lanes, color.a),
            );
            vst4_u8(destination, blended);

            index += 8;
        }

        let mut touched = u64::from(vaddvq_u16(inked));

        // Tail: fewer than eight pixels are left, and the published mask is twenty-six wide, so this
        // runs on almost every row — for two pixels, no less. The blend is written out here rather than
        // handed to `reference::blend_span_row`, because that is a *call* per row whose entry and return
        // cost more than the two pixels it blends. The arithmetic is the reference's, term for term, and
        // the conformance test holds both to the same bytes, so an epilogue that drifted from it by a
        // single rounding step would be caught rather than believed.
        let mut tail = offset + index * CHANNELS;
        while index < len {
            let cov = *coverage.get_unchecked(index);
            if cov != 0 {
                touched += 1;
                let ink = color.scaled(cov);
                let inverse = 255 - cov;
                *target.get_unchecked_mut(tail) = ink
                    .r
                    .saturating_add(mul_u8(*target.get_unchecked(tail), inverse));
                *target.get_unchecked_mut(tail + 1) = ink
                    .g
                    .saturating_add(mul_u8(*target.get_unchecked(tail + 1), inverse));
                *target.get_unchecked_mut(tail + 2) = ink
                    .b
                    .saturating_add(mul_u8(*target.get_unchecked(tail + 2), inverse));
                *target.get_unchecked_mut(tail + 3) = ink
                    .a
                    .saturating_add(mul_u8(*target.get_unchecked(tail + 3), inverse));
            }
            index += 1;
            tail += CHANNELS;
        }

        touched
    }

    /// Widens the four bytes of one word into four thirty-two-bit lanes.
    ///
    /// The word is doubled into both halves of a sixteen-byte group and the low half is kept, which is
    /// the cheapest way to get four bytes into four lanes without a gather.
    #[inline]
    unsafe fn widen4(word: u32) -> uint32x4_t {
        vmovl_u16(vget_low_u16(vmovl_u8(vreinterpret_u8_u32(vdup_n_u32(
            word,
        )))))
    }

    /// Widens the four bytes of one word into four sixteen-bit lanes.
    ///
    /// The narrow [`widen4`], and the same shape: the word is doubled into a sixteen-byte group and the
    /// low half widened, which stops one widening short of the thirty-two-bit form the wide path wants.
    #[inline]
    unsafe fn widen4_u16(word: u32) -> uint16x4_t {
        vget_low_u16(vmovl_u8(vreinterpret_u8_u32(vdup_n_u32(word))))
    }

    /// Narrows four normalised lanes back into the four bytes they spell and stores them.
    ///
    /// The narrowing is the saturating one. A composite is a sum of two channels and so can reach 510,
    /// and saturating at the byte is exactly the clamp the reference writes; doing it here rather than
    /// with a `umin` ahead of the narrowing takes a dependent instruction off the chain that ends in
    /// the store, which is the chain the whole pixel waits on.
    #[inline]
    unsafe fn store4(pointer: *mut u8, lanes: uint32x4_t) {
        let halves = vmovn_u32(lanes);
        let bytes = vqmovn_u16(vcombine_u16(halves, halves));
        vst1_lane_u32::<0>(pointer as *mut u32, vreinterpret_u32_u8(bytes));
    }

    /// Widens eight source bytes into a low and a high half of four thirty-two-bit lanes.
    #[inline]
    unsafe fn widen8(bytes: uint8x8_t) -> (uint32x4_t, uint32x4_t) {
        let widened = vmovl_u8(bytes);
        (
            vmovl_u16(vget_low_u16(widened)),
            vmovl_u16(vget_high_u16(widened)),
        )
    }

    /// The eight-lane signed difference of an entering and a leaving tap.
    ///
    /// A tap is a byte, so the difference of a pair is a signed sixteen-bit quantity however the two
    /// are ordered: the widening subtract forms that value in one instruction, where widening both
    /// taps to sixteen bits and subtracting after costs three. Sign-extending the result back to
    /// thirty-two bits is then the difference the reference forms, and the modular value is the one
    /// the reference's ordered subtraction produced. A box pass spends almost its whole budget on this
    /// pair, so the saving is the pass.
    #[inline]
    unsafe fn tap_difference(enters: *const u8, leaves: *const u8) -> int16x8_t {
        vreinterpretq_s16_u16(vsubl_u8(vld1_u8(enters), vld1_u8(leaves)))
    }

    /// Adds a signed tap difference into an unsigned running sum.
    ///
    /// The widening add takes and returns signed lanes, and the running sum is a total of bytes that
    /// stays in range whichever way it is read, so the reinterpretations cost nothing and the modular
    /// thirty-two-bit sum they produce is the one the reference produces.
    #[inline]
    unsafe fn add_difference(sum: uint32x4_t, difference: int16x4_t) -> uint32x4_t {
        vreinterpretq_u32_s32(vaddw_s16(vreinterpretq_s32_u32(sum), difference))
    }

    /// Packs eight normalised lanes into the eight bytes they spell.
    #[inline]
    unsafe fn pack8(low: uint32x4_t, high: uint32x4_t) -> uint8x8_t {
        vmovn_u16(vcombine_u16(vmovn_u32(low), vmovn_u32(high)))
    }

    /// The scalar normalisation on four lanes: `biased * magic >> 32`.
    ///
    /// `magic` fits in thirty-two bits for every tap count the core allows — it is `ceil(2^32 / count)`
    /// and the smallest count a blur can ask for is three — so the widening multiply is the ordinary
    /// one and the high half of each product is the answer. `vmull` is two lanes wide, so four lanes
    /// take two of them and the halves are stitched back together. This reproduces the reference's
    /// integer identity exactly; it is not a second approximation of the division it stands in for.
    ///
    /// The lanes arrive already carrying the divisor's rounding bias, which the pass seeds into its
    /// scratch once per row instead of adding it to every sum: the add would otherwise be one of the
    /// two instructions this loop spends on each normalisation, and it is a constant.
    #[inline]
    unsafe fn normalise4(biased: uint32x4_t, magic: uint32x4_t) -> uint32x4_t {
        let low = vshrn_n_u64::<32>(vmull_u32(vget_low_u32(biased), vget_low_u32(magic)));
        let high = vshrn_n_u64::<32>(vmull_high_u32(biased, magic));
        vcombine_u32(low, high)
    }

    /// The vectorised interior band of the horizontal pass.
    ///
    /// The four channels of a pixel are one whole lane group, so the running sums live in a register
    /// for the length of the band and are written back once. Each step reads the entering pixel and the
    /// leaving one and writes the normalised four back.
    ///
    /// A single group cannot be widened: the window advances one pixel at a time and the next pixel's
    /// sum is the previous one's plus one entering tap minus one leaving tap, which is a recurrence on
    /// the group itself. What *can* be widened is the step. Two pixels are produced from one pair of
    /// eight-byte loads, the second sum carried forward from the first, and the two groups are packed
    /// back into the eight bytes they spell.
    ///
    /// The recurrence is also the only chain in the band, so the step is written to leave it as short
    /// as possible. The scalar band evaluates `(sum + entering) - leaving`, which puts both the add and
    /// the subtract on the carried chain, two dependent operations per pixel. Evaluating
    /// `sum + (entering - leaving)` instead moves the subtract off the chain and onto the entering and
    /// leaving taps, which do not depend on the sum at all: the chain is then one add per pixel, and it
    /// runs at the same time as the loads, the packing and the normalisation. The two forms are the
    /// same integer because the whole update is exact thirty-two-bit arithmetic — the difference
    /// `entering - leaving` is allowed to wrap, and the sum that follows is the identical value the
    /// scalar band's ordered add-then-subtract produced.
    pub fn horizontal_interior(
        enters: &[u8],
        leaves: &[u8],
        slots: &mut [u8],
        sums: &mut [u32],
        divisor: &TapDivisor,
    ) {
        // The band's sums fit in sixteen bits for every tap count past this point, and the narrow form
        // is the faster one, so it is taken whenever it exists and the wide loop below is the fallback.
        if let Some(narrow) = NarrowDivisor::new(divisor.count()) {
            // The normalisation takes eight of its shift from the final narrowing of a sixteen-bit lane
            // and the rest off each thirty-two-bit half, so the band picks the instantiation its divisor
            // resolves to. The branch is taken once, and a shift outside the band a narrow divisor
            // resolves to can only be one the divisor did not resolve to, which the wide band answers.
            let magic = unsafe { vdupq_n_u16(narrow.magic()) };
            unsafe {
                match narrow.shift() {
                    9 => horizontal_interior_narrow::<1>(enters, leaves, slots, sums, magic),
                    10 => horizontal_interior_narrow::<2>(enters, leaves, slots, sums, magic),
                    11 => horizontal_interior_narrow::<3>(enters, leaves, slots, sums, magic),
                    12 => horizontal_interior_narrow::<4>(enters, leaves, slots, sums, magic),
                    13 => horizontal_interior_narrow::<5>(enters, leaves, slots, sums, magic),
                    14 => horizontal_interior_narrow::<6>(enters, leaves, slots, sums, magic),
                    15 => horizontal_interior_narrow::<7>(enters, leaves, slots, sums, magic),
                    16 => horizontal_interior_narrow::<8>(enters, leaves, slots, sums, magic),
                    17 => horizontal_interior_narrow::<9>(enters, leaves, slots, sums, magic),
                    18 => horizontal_interior_narrow::<10>(enters, leaves, slots, sums, magic),
                    19 => horizontal_interior_narrow::<11>(enters, leaves, slots, sums, magic),
                    20 => horizontal_interior_narrow::<12>(enters, leaves, slots, sums, magic),
                    21 => horizontal_interior_narrow::<13>(enters, leaves, slots, sums, magic),
                    22 => horizontal_interior_narrow::<14>(enters, leaves, slots, sums, magic),
                    23 => horizontal_interior_narrow::<15>(enters, leaves, slots, sums, magic),
                    _ => horizontal_interior_wide(enters, leaves, slots, sums, divisor),
                }
            }
            return;
        }

        unsafe {
            horizontal_interior_wide(enters, leaves, slots, sums, divisor);
        }
    }

    /// The wide [`horizontal_interior`], for the radii the narrow form cannot cover.
    #[inline]
    unsafe fn horizontal_interior_wide(
        enters: &[u8],
        leaves: &[u8],
        slots: &mut [u8],
        sums: &mut [u32],
        divisor: &TapDivisor,
    ) {
        let length = slots.len() / CHANNELS;
        let magic = vdupq_n_u32(divisor.magic() as u32);
        let mut running = vld1q_u32(sums.as_ptr());

        let mut index = 0usize;
        while index + 2 <= length {
            let at = index * CHANNELS;
            let difference = tap_difference(enters.as_ptr().add(at), leaves.as_ptr().add(at));
            let first = add_difference(running, vget_low_s16(difference));
            let second = add_difference(first, vget_high_s16(difference));
            vst1_u8(
                slots.as_mut_ptr().add(at),
                pack8(normalise4(first, magic), normalise4(second, magic)),
            );
            running = second;
            index += 2;
        }

        while index < length {
            let at = index * CHANNELS;
            let entering = (enters.as_ptr().add(at) as *const u32).read_unaligned();
            let leaving = (leaves.as_ptr().add(at) as *const u32).read_unaligned();
            running = vaddq_u32(running, vsubq_u32(widen4(entering), widen4(leaving)));
            store4(slots.as_mut_ptr().add(at), normalise4(running, magic));
            index += 1;
        }

        vst1q_u32(sums.as_mut_ptr(), running);
    }

    /// Adds two sixteen-bit lanes behind an optimisation barrier.
    ///
    /// The horizontal recurrence carries the running sum from one group to the next, so that one add is
    /// the shortest possible loop-carried chain. Writing the add in Rust does not give it: the four sums
    /// of a group are prefix sums of the same four differences, and the optimiser reassociates them into
    /// a single chain of four dependent adds because that is the fewest operations, ignoring that the
    /// chain is then longer than the entire rest of the step. An `asm` block is opaque, so
    /// the carried sum stays a single add and the three other sums are derived from it by subtraction,
    /// off the chain. The barrier costs nothing here: the operands and the result stay in vector
    /// registers, unlike [`core::hint::black_box`], which takes the address of its input and forces a
    /// stack round trip.
    #[inline]
    unsafe fn opaque_add_u16(left: uint16x4_t, right: uint16x4_t) -> uint16x4_t {
        let sum: uint16x4_t;
        core::arch::asm!(
            "add {sum:v}.4h, {left:v}.4h, {right:v}.4h",
            sum = lateout(vreg) sum,
            left = in(vreg) left,
            right = in(vreg) right,
            options(pure, nomem, nostack, preserves_flags),
        );
        sum
    }

    /// The narrow [`horizontal_interior`]: the same band with its sums in sixteen-bit lanes.
    ///
    /// The four running sums of a pixel fit in sixteen bits for the tap counts [`NarrowDivisor`] covers,
    /// so two pixels of the band share one register: the second sum is carried forward from the first
    /// exactly as before, but both are normalised together on eight lanes instead of twice on four, and
    /// the differences and the adds stay sixteen-bit instead of widening to thirty-two.
    ///
    /// The sums arrive and leave as words because the traversal around the band holds them that way.
    /// Both the narrow at the door and the widen at the exit are exact over a pass's range -- the same
    /// bound that lets the scratch be sixteen bits at all -- so the band agrees with the wide one to
    /// the byte. The tap difference wraps in sixteen bits here just as it wraps in thirty-two there, and
    /// the sum that follows is the identical integer.
    unsafe fn horizontal_interior_narrow<const S: i32>(
        enters: &[u8],
        leaves: &[u8],
        slots: &mut [u8],
        sums: &mut [u32],
        magic: uint16x8_t,
    ) {
        let length = slots.len() / CHANNELS;
        let mut running = vmovn_u32(vld1q_u32(sums.as_ptr()));

        let mut index = 0usize;
        // Four pixels per trip. The counter, the test and the branch are paid once for four pixels
        // instead of once for two, and two eight-byte taps cover the four pixels with each pair of
        // lanes inside one a pixel.
        //
        // The four sums of the trip are prefix sums of the same four tap differences, and the optimiser
        // computes them the cheapest way it knows: one add per pixel, chained, four dependent adds on
        // the carried value. That chain is longer than the whole rest of the step, so the band stalls on
        // it every trip. The window total is instead formed first, pairwise, and the carried add is
        // taken behind [`opaque_add_u16`], which the optimiser cannot see through: it still issues the
        // associative re-grouping, but only inside the barrier, so the loop carries a single add. The
        // three other sums fall off the chain, derived from the carried one by subtracting the tap
        // differences back out. Modular sixteen-bit addition is associative, so every sum here is the
        // identical integer the ordered chain produced and the bytes do not move. A wider trip of eight
        // pixels was tried and measured no faster, so the loop stops at four.
        while index + 4 <= length {
            let at = index * CHANNELS;
            let leading = vsubl_u8(
                vld1_u8(enters.as_ptr().add(at)),
                vld1_u8(leaves.as_ptr().add(at)),
            );
            let trailing = vsubl_u8(
                vld1_u8(enters.as_ptr().add(at + 8)),
                vld1_u8(leaves.as_ptr().add(at + 8)),
            );
            let pair = vadd_u16(vget_low_u16(leading), vget_high_u16(leading));
            let boundary = vadd_u16(vget_low_u16(trailing), vget_high_u16(trailing));
            let total = vadd_u16(pair, boundary);
            let fourth = opaque_add_u16(running, total);
            let second = vsub_u16(fourth, boundary);
            let first = vsub_u16(second, vget_high_u16(leading));
            let third = vsub_u16(fourth, vget_high_u16(trailing));
            vst1_u8(
                slots.as_mut_ptr().add(at),
                normalise8_narrow::<S>(vcombine_u16(first, second), magic),
            );
            vst1_u8(
                slots.as_mut_ptr().add(at + 8),
                normalise8_narrow::<S>(vcombine_u16(third, fourth), magic),
            );
            running = fourth;
            index += 4;
        }
        while index + 2 <= length {
            let at = index * CHANNELS;
            // The taps of two adjacent pixels are eight contiguous bytes each, so one load widens both.
            // The widening subtract forms the difference in one instruction where widening the two
            // taps first and subtracting after costs three: a tap is a byte, so the difference of a
            // pair is a signed sixteen-bit quantity however the two are ordered and the modular
            // result is the one the ordered thirty-two-bit subtraction produced. The pair is summed
            // before it reaches the running value so only one add sits on the chain.
            let difference = vsubl_u8(
                vld1_u8(enters.as_ptr().add(at)),
                vld1_u8(leaves.as_ptr().add(at)),
            );
            let low = vget_low_u16(difference);
            let high = vget_high_u16(difference);
            let first = vadd_u16(running, low);
            let second = vadd_u16(running, vadd_u16(low, high));
            vst1_u8(
                slots.as_mut_ptr().add(at),
                normalise8_narrow::<S>(vcombine_u16(first, second), magic),
            );
            running = second;
            index += 2;
        }

        while index < length {
            let at = index * CHANNELS;
            let entering = widen4_u16((enters.as_ptr().add(at) as *const u32).read_unaligned());
            let leaving = widen4_u16((leaves.as_ptr().add(at) as *const u32).read_unaligned());
            running = vadd_u16(running, vsub_u16(entering, leaving));
            // Only the low four lanes carry the pixel; the upper half is the same value repeated so the
            // eight-lane normalisation and its store have a whole register to work on.
            let bytes = normalise8_narrow::<S>(vcombine_u16(running, running), magic);
            vst1_lane_u32::<0>(
                slots.as_mut_ptr().add(at) as *mut u32,
                vreinterpret_u32_u8(bytes),
            );
            index += 1;
        }

        vst1q_u32(sums.as_mut_ptr(), vmovl_u16(running));
    }

    /// Adds a whole source row into the running sums.
    ///
    /// The bytes are widened once, to sixteen bits, and the add widens them the rest of the way: the
    /// unsigned widening add is both the widening and the addition, where widening the row all the way
    /// to thirty-two bits first spends two more instructions on the same arithmetic.
    #[inline]
    unsafe fn accumulate(sums: &mut [u32], row: &[u8]) {
        let count = row.len();
        let mut index = 0usize;
        while index + 8 <= count {
            let added = vmovl_u8(vld1_u8(row.as_ptr().add(index)));
            let low = vaddw_u16(vld1q_u32(sums.as_ptr().add(index)), vget_low_u16(added));
            let high = vaddw_u16(
                vld1q_u32(sums.as_ptr().add(index + 4)),
                vget_high_u16(added),
            );
            vst1q_u32(sums.as_mut_ptr().add(index), low);
            vst1q_u32(sums.as_mut_ptr().add(index + 4), high);
            index += 8;
        }
        while index < count {
            sums[index] += u32::from(row[index]);
            index += 1;
        }
    }

    /// Multiplies a whole source row by a scalar and adds it into thirty-two-bit running sums.
    ///
    /// The wide form of [`mla16`]. The bytes widen to sixteen bits first, then the widening
    /// multiply-accumulate takes them the rest of the way into the thirty-two-bit sums: one
    /// `vmlal_n_u16` per half where widening to thirty-two bits first and multiplying after would
    /// spend an extra multiply on the same arithmetic. Used to fold the `radius + 1` clamped copies of
    /// the first row of a vertical seed into a single load.
    #[inline]
    unsafe fn mla32(sums: &mut [u32], row: &[u8], k: u16) {
        let count = row.len();
        let mut index = 0usize;
        while index + 8 <= count {
            let row16 = vmovl_u8(vld1_u8(row.as_ptr().add(index)));
            let low = vmlal_n_u16(vld1q_u32(sums.as_ptr().add(index)), vget_low_u16(row16), k);
            let high = vmlal_n_u16(
                vld1q_u32(sums.as_ptr().add(index + 4)),
                vget_high_u16(row16),
                k,
            );
            vst1q_u32(sums.as_mut_ptr().add(index), low);
            vst1q_u32(sums.as_mut_ptr().add(index + 4), high);
            index += 8;
        }
        while index < count {
            sums[index] += u32::from(row[index]) * u32::from(k);
            index += 1;
        }
    }

    /// Normalises the running sums into a whole output row.
    #[inline]
    unsafe fn normalise_row(sums: &[u32], out: &mut [u8], divisor: &TapDivisor, magic: uint32x4_t) {
        let count = out.len();
        let mut index = 0usize;
        while index + 8 <= count {
            let low = normalise4(vld1q_u32(sums.as_ptr().add(index)), magic);
            let high = normalise4(vld1q_u32(sums.as_ptr().add(index + 4)), magic);
            vst1_u8(out.as_mut_ptr().add(index), pack8(low, high));
            index += 8;
        }
        while index < count {
            out[index] = divisor.normalise_biased(sums[index]);
            index += 1;
        }
    }

    /// Advances the running sums by one row and normalises the result into an output row.
    #[inline]
    unsafe fn step_row(
        sums: &mut [u32],
        enters: &[u8],
        leaves: &[u8],
        out: &mut [u8],
        divisor: &TapDivisor,
        magic: uint32x4_t,
    ) {
        let count = out.len();
        let mut index = 0usize;
        while index + 8 <= count {
            let difference = tap_difference(enters.as_ptr().add(index), leaves.as_ptr().add(index));
            let low = add_difference(
                vld1q_u32(sums.as_ptr().add(index)),
                vget_low_s16(difference),
            );
            let high = add_difference(
                vld1q_u32(sums.as_ptr().add(index + 4)),
                vget_high_s16(difference),
            );
            vst1q_u32(sums.as_mut_ptr().add(index), low);
            vst1q_u32(sums.as_mut_ptr().add(index + 4), high);
            vst1_u8(
                out.as_mut_ptr().add(index),
                pack8(normalise4(low, magic), normalise4(high, magic)),
            );
            index += 8;
        }
        while index < count {
            let value = sums[index] + u32::from(enters[index]) - u32::from(leaves[index]);
            sums[index] = value;
            out[index] = divisor.normalise_biased(value);
            index += 1;
        }
    }

    /// The sixteen-bit normalisation on eight lanes: `biased * magic >> shift`.
    ///
    /// The narrow counterpart of [`normalise4`]. Its lanes are bytes wide, not words, so the shift
    /// splits across the two narrowings the shape allows: eight bits come off the final narrowing of a
    /// sixteen-bit lane, and the rest, `S`, is taken from each thirty-two-bit half the widening
    /// multiply produced. The band only dispatches on shifts of nine or more, so `S` is at least one
    /// and never exceeds the fifteen the dispatch covers -- positive, and inside the sixteen a narrowing
    /// of a thirty-two bit lane spans. Truncating each half before the lanes are stitched back together
    /// loses only bits the final narrowing would have dropped anyway, so the byte is the one the wide
    /// form produces.
    #[inline]
    unsafe fn normalise8_narrow<const S: i32>(biased: uint16x8_t, magic: uint16x8_t) -> uint8x8_t {
        let low = vshrn_n_u32::<S>(vmull_u16(vget_low_u16(biased), vget_low_u16(magic)));
        let high = vshrn_n_u32::<S>(vmull_high_u16(biased, magic));
        vshrn_n_u16::<8>(vcombine_u16(low, high))
    }

    /// Adds a whole source row into sixteen-bit running sums.
    ///
    /// The narrow form of [`accumulate`]: the bytes still widen to sixteen bits, but the running sums
    /// are already there, so one add stands in for the two widening adds a thirty-two-bit scratch needs
    /// and the store is half as wide.
    #[inline]
    unsafe fn accumulate16(sums: &mut [u16], row: &[u8]) {
        let count = row.len();
        let mut index = 0usize;
        while index + 8 <= count {
            // The widening add takes the source bytes straight into the sixteen-bit sums: one
            // instruction where widening the row first and adding after costs two.
            let total = vaddw_u8(
                vld1q_u16(sums.as_ptr().add(index)),
                vld1_u8(row.as_ptr().add(index)),
            );
            vst1q_u16(sums.as_mut_ptr().add(index), total);
            index += 8;
        }
        while index < count {
            sums[index] += u16::from(row[index]);
            index += 1;
        }
    }

    /// Multiplies a whole source row by a scalar and adds it into sixteen-bit running sums.
    ///
    /// The narrow form of [`mla32`]. The widening multiply-accumulate takes the source bytes straight
    /// into the sixteen-bit sums: one `vmlal_u8` (with the scalar broadcast) where the equivalent
    /// `accumulate16` repeated `k` times would load the row that many times. Used to fold the
    /// `radius + 1` clamped copies of the first row of a vertical seed into a single load.
    #[inline]
    unsafe fn mla16(sums: &mut [u16], row: &[u8], k: u8) {
        let count = row.len();
        let scalar = vdup_n_u8(k);
        let mut index = 0usize;
        while index + 8 <= count {
            let total = vmlal_u8(
                vld1q_u16(sums.as_ptr().add(index)),
                vld1_u8(row.as_ptr().add(index)),
                scalar,
            );
            vst1q_u16(sums.as_mut_ptr().add(index), total);
            index += 8;
        }
        while index < count {
            sums[index] += u16::from(row[index]) * u16::from(k);
            index += 1;
        }
    }

    /// Normalises a whole row of biased sixteen-bit sums into output bytes.
    #[inline]
    unsafe fn normalise_row16<const S: i32>(
        sums: &[u16],
        out: &mut [u8],
        divisor: &NarrowDivisor,
        magic: uint16x8_t,
    ) {
        let count = out.len();
        let mut index = 0usize;
        while index + 8 <= count {
            vst1_u8(
                out.as_mut_ptr().add(index),
                normalise8_narrow::<S>(vld1q_u16(sums.as_ptr().add(index)), magic),
            );
            index += 8;
        }
        while index < count {
            out[index] = divisor.normalise_biased(sums[index]);
            index += 1;
        }
    }

    /// One eight-byte step of the vertical narrow pass.
    ///
    /// The widening subtract forms the tap difference in one instruction; the add into the sixteen-bit
    /// sums is the plain modular one, exact because the true sum never leaves the range a blur's window
    /// can hold. Written against raw pointers so the caller can take two of them per trip without a
    /// second copy of the arithmetic to keep in step.
    #[inline]
    unsafe fn step_row16_chunk<const S: i32>(
        sums: *mut u16,
        enters: *const u8,
        leaves: *const u8,
        out: *mut u8,
        magic: uint16x8_t,
    ) {
        let difference = vsubl_u8(vld1_u8(enters), vld1_u8(leaves));
        let total = vaddq_u16(vld1q_u16(sums), difference);
        vst1q_u16(sums, total);
        vst1_u8(out, normalise8_narrow::<S>(total, magic));
    }

    /// Advances a row of sixteen-bit running sums by one row and normalises the result.
    ///
    /// The narrow [`step_row`]. Both taps are bytes, so they widen once each as before, but the
    /// difference and the add are sixteen-bit: the true sum never leaves `0..=65535` while the window
    /// sits inside the plane, so the modular subtraction and addition wrap to exactly the value the
    /// reference holds in a thirty-two-bit sum. That is what lets the scratch and its stores be half as
    /// wide without a byte moving.
    #[inline]
    unsafe fn step_row16<const S: i32>(
        sums: &mut [u16],
        enters: &[u8],
        leaves: &[u8],
        out: &mut [u8],
        divisor: &NarrowDivisor,
        magic: uint16x8_t,
    ) {
        let count = out.len();
        let mut index = 0usize;
        // Four eight-byte steps per trip. The steps touch disjoint addresses and each one's sum is its
        // own column's, so the order between them is not an order the bytes can see; what the wider
        // trip buys is one counter increment, one compare and one branch for thirty-two bytes instead
        // of eight, which on a pass that visits every byte of a row is most of the loop's overhead.
        // Eight steps per trip was tried and measured slower -- the wider body costs more in
        // scheduling than the two extra loop instructions it saves -- so the loop stops at four.
        while index + 32 <= count {
            step_row16_chunk::<S>(
                sums.as_mut_ptr().add(index),
                enters.as_ptr().add(index),
                leaves.as_ptr().add(index),
                out.as_mut_ptr().add(index),
                magic,
            );
            step_row16_chunk::<S>(
                sums.as_mut_ptr().add(index + 8),
                enters.as_ptr().add(index + 8),
                leaves.as_ptr().add(index + 8),
                out.as_mut_ptr().add(index + 8),
                magic,
            );
            step_row16_chunk::<S>(
                sums.as_mut_ptr().add(index + 16),
                enters.as_ptr().add(index + 16),
                leaves.as_ptr().add(index + 16),
                out.as_mut_ptr().add(index + 16),
                magic,
            );
            step_row16_chunk::<S>(
                sums.as_mut_ptr().add(index + 24),
                enters.as_ptr().add(index + 24),
                leaves.as_ptr().add(index + 24),
                out.as_mut_ptr().add(index + 24),
                magic,
            );
            index += 32;
        }
        while index + 16 <= count {
            step_row16_chunk::<S>(
                sums.as_mut_ptr().add(index),
                enters.as_ptr().add(index),
                leaves.as_ptr().add(index),
                out.as_mut_ptr().add(index),
                magic,
            );
            step_row16_chunk::<S>(
                sums.as_mut_ptr().add(index + 8),
                enters.as_ptr().add(index + 8),
                leaves.as_ptr().add(index + 8),
                out.as_mut_ptr().add(index + 8),
                magic,
            );
            index += 16;
        }
        while index + 8 <= count {
            step_row16_chunk::<S>(
                sums.as_mut_ptr().add(index),
                enters.as_ptr().add(index),
                leaves.as_ptr().add(index),
                out.as_mut_ptr().add(index),
                magic,
            );
            index += 8;
        }
        while index < count {
            let total = sums[index]
                .wrapping_add(u16::from(enters[index]))
                .wrapping_sub(u16::from(leaves[index]));
            sums[index] = total;
            out[index] = divisor.normalise_biased(total);
            index += 1;
        }
    }

    /// The vertical box pass, sixteen-bit scratch when the tap count allows it.
    ///
    /// A radius of zero makes the divisor one, whose reciprocal is `2^32` and does not fit in the
    /// thirty-two bits the vector multiply takes. A blur never asks for it -- the blur returns before
    /// running a pass -- but the reference handles it correctly and this pass must not quietly disagree,
    /// so it is handed back. Past that the tap count decides the width: up to 181 it has a
    /// [`NarrowDivisor`] and the sums fit in sixteen bits, and beyond it the wide pass takes over.
    pub unsafe fn box_vertical(
        source: &[u8],
        source_stride: usize,
        output_stride: usize,
        width: usize,
        height: usize,
        radius: u32,
        output: &mut [u8],
    ) -> u64 {
        if radius == 0 {
            return erl_raster_core::reference::box_vertical(
                source,
                source_stride,
                output_stride,
                width,
                height,
                radius,
                output,
            );
        }
        match NarrowDivisor::new(radius * 2 + 1) {
            Some(divisor) => {
                // The normalisation takes eight of its shift from the final narrowing of a sixteen-bit
                // lane and the rest off each thirty-two-bit half, so the pass picks the instantiation
                // its divisor resolves to. The branch is taken once, before a row is touched. A shift
                // outside the band a narrow divisor resolves to -- a single tap, which the reference
                // answers before a kernel is asked -- is handed to the wide pass.
                let magic = vdupq_n_u16(divisor.magic());
                match divisor.shift() {
                    9 => box_vertical_narrow::<1>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    10 => box_vertical_narrow::<2>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    11 => box_vertical_narrow::<3>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    12 => box_vertical_narrow::<4>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    13 => box_vertical_narrow::<5>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    14 => box_vertical_narrow::<6>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    15 => box_vertical_narrow::<7>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    16 => box_vertical_narrow::<8>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    17 => box_vertical_narrow::<9>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    18 => box_vertical_narrow::<10>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    19 => box_vertical_narrow::<11>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    20 => box_vertical_narrow::<12>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    21 => box_vertical_narrow::<13>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    22 => box_vertical_narrow::<14>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    23 => box_vertical_narrow::<15>(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                        divisor,
                        magic,
                    ),
                    _ => box_vertical_wide(
                        source,
                        source_stride,
                        output_stride,
                        width,
                        height,
                        radius,
                        output,
                    ),
                }
            }
            None => box_vertical_wide(
                source,
                source_stride,
                output_stride,
                width,
                height,
                radius,
                output,
            ),
        }
    }

    /// The vertical box pass in sixteen-bit lanes.
    ///
    /// Rows are independent of one another column by column, so one biased running sum per column
    /// advances down the plane four columns at a time. The order of the adds and subtractions, and the
    /// rows they read, are the wide pass's; only the width of the scratch and the reciprocal that
    /// normalises it change. Every position is the identical byte because a blur's sums are bounded by
    /// `255 * count + count / 2`, which a tap count under 182 keeps inside sixteen bits, and there the
    /// narrow divisor returns exactly the byte the wide one does.
    // Keep the validated plane layout and precomputed divisor explicit at this low-level kernel boundary.
    #[allow(clippy::too_many_arguments)]
    unsafe fn box_vertical_narrow<const S: i32>(
        source: &[u8],
        source_stride: usize,
        output_stride: usize,
        width: usize,
        height: usize,
        radius: u32,
        output: &mut [u8],
        divisor: NarrowDivisor,
        magic: uint16x8_t,
    ) -> u64 {
        let radius = radius as i32;
        let last = height as i32 - 1;
        let row_bytes = width * CHANNELS;

        // The scratch carries the rounding bias from the seed, so no add is spent on it per pixel.
        //
        // When the radius fits inside the column every clamped tap is the first row, so the window is
        // that row counted `radius + 1` times followed by the rows after it. The multiply folds the
        // repeated reads of row zero into one load and one accumulate; the general form stays for the
        // short columns where the taps really do land on both borders. The sum is the same integer
        // either way, so the bytes are identical.
        let mut sums = vec![divisor.half(); row_bytes];
        if radius <= last {
            mla16(&mut sums, &source[..row_bytes], (radius + 1) as u8);
            for tap in 1..=radius {
                let at = tap as usize * source_stride;
                accumulate16(&mut sums, &source[at..at + row_bytes]);
            }
        } else {
            for tap in -radius..=radius {
                let at = tap.clamp(0, last) as usize * source_stride;
                accumulate16(&mut sums, &source[at..at + row_bytes]);
            }
        }

        normalise_row16::<S>(&sums, &mut output[..row_bytes], &divisor, magic);

        for row in 1..height as i32 {
            let entering = (row + radius).clamp(0, last) as usize * source_stride;
            let leaving = (row - 1 - radius).clamp(0, last) as usize * source_stride;
            let enters = &source[entering..entering + row_bytes];
            let leaves = &source[leaving..leaving + row_bytes];
            let out_at = row as usize * output_stride;
            let slots = &mut output[out_at..out_at + row_bytes];
            step_row16::<S>(&mut sums, enters, leaves, slots, &divisor, magic);
        }

        (width * height) as u64
    }

    /// The vertical box pass in thirty-two-bit lanes, for the radii the narrow form cannot cover.
    ///
    /// Rows are independent of one another column by column, which is what lets one running sum per
    /// column advance four columns at a time. The order of the adds and subtractions is the reference's
    /// and the rows are the same rows, so the bytes are too.
    unsafe fn box_vertical_wide(
        source: &[u8],
        source_stride: usize,
        output_stride: usize,
        width: usize,
        height: usize,
        radius: u32,
        output: &mut [u8],
    ) -> u64 {
        let radius = radius as i32;
        let divisor = TapDivisor::new((radius * 2 + 1) as u32);
        let magic = vdupq_n_u32(divisor.magic() as u32);
        let last = height as i32 - 1;
        let row_bytes = width * CHANNELS;

        // The scratch carries the rounding bias from the seed, so no add is spent on it per pixel.
        //
        // The same fold as the narrow pass: when the radius fits inside the column the window is row
        // zero counted `radius + 1` times followed by the rows after it, so a multiply-accumulate
        // replaces the repeated loads. The scalar only applies while the multiplier fits the sixteen
        // bits `vmlal_n_u16` takes; larger radii keep the general clamped loop, which is correct for
        // every shape.
        let mut sums = vec![divisor.half(); row_bytes];
        if radius <= last && (radius + 1) as u32 <= u16::MAX as u32 {
            mla32(&mut sums, &source[..row_bytes], (radius + 1) as u16);
            for tap in 1..=radius {
                let at = tap as usize * source_stride;
                accumulate(&mut sums, &source[at..at + row_bytes]);
            }
        } else {
            for tap in -radius..=radius {
                let at = tap.clamp(0, last) as usize * source_stride;
                accumulate(&mut sums, &source[at..at + row_bytes]);
            }
        }

        normalise_row(&sums, &mut output[..row_bytes], &divisor, magic);

        for row in 1..height as i32 {
            let entering = (row + radius).clamp(0, last) as usize * source_stride;
            let leaving = (row - 1 - radius).clamp(0, last) as usize * source_stride;
            let enters = &source[entering..entering + row_bytes];
            let leaves = &source[leaving..leaving + row_bytes];
            let out_at = row as usize * output_stride;
            let slots = &mut output[out_at..out_at + row_bytes];
            step_row(&mut sums, enters, leaves, slots, &divisor, magic);
        }

        (width * height) as u64
    }

    /// The horizontal box pass: the reference traversal with the vectorised interior.
    ///
    /// Everything but the interior band is the reference's — the accumulating window, the two clamped
    /// borders, the clamping itself — so the only difference between this pass and the scalar one is
    /// which kernel walks the middle.
    #[must_use]
    pub fn box_horizontal(
        source: &[u8],
        source_stride: usize,
        region: Rect,
        radius: u32,
        output: &mut [u8],
    ) -> u64 {
        // A radius of zero makes the divisor one, whose reciprocal is `2^32` and does not fit in the
        // thirty-two bits the vector multiply takes. A blur never asks for it -- the blur returns
        // before running a pass -- but the reference handles it correctly and this pass must not
        // quietly disagree, so it is handed back, exactly as the vertical pass hands it back.
        if radius == 0 {
            return erl_raster_core::reference::box_horizontal(
                source,
                source_stride,
                region,
                radius,
                output,
            );
        }
        erl_raster_core::reference::box_horizontal_with(
            source,
            source_stride,
            region,
            radius,
            output,
            horizontal_interior,
        )
    }

    /// The scalar division by 255 on four lanes: `(x * y + 128 + ((x * y + 128) >> 8)) >> 8`.
    ///
    /// The identity [`erl_raster_core::fixed::div_255`] evaluates one lane at a time. Its inputs are two
    /// channels and so never exceed `255 * 255`; the lanes here are already thirty-two bits wide from
    /// the blend, so the wide form is the one that costs nothing.
    #[inline]
    unsafe fn mul_u8_lanes(left: uint32x4_t, right: uint32x4_t) -> uint32x4_t {
        let biased = vaddq_u32(vmulq_u32(left, right), vdupq_n_u32(128));
        vshrq_n_u32::<8>(vaddq_u32(biased, vshrq_n_u32::<8>(biased)))
    }

    /// One destination pixel of a bilinear row: the sampled colour, left in lanes before the composite.
    ///
    /// Factored out so a row can walk more than one column per step without a second copy of the
    /// arithmetic to keep in step. The weights are the column's and the row's together, formed by the
    /// same three multiplies and remainder the reference performs, so the lanes this returns spell the
    /// byte the scalar kernel writes. The composite is deliberately not folded in here: a pair of
    /// columns is composited together on sixteen-bit lanes, which needs both samples in hand first, so
    /// this stops at the sample and the paired step finishes both pixels over the backdrop in one pass.
    #[inline]
    // Keep row weights and the SIMD rounding lane explicit to avoid repacking them per sample.
    #[allow(clippy::too_many_arguments)]
    unsafe fn bilinear_sample(
        source: &[u8],
        top: usize,
        bottom: usize,
        plan: &HorizontalPlan,
        vertical: u32,
        inverse_vertical: u32,
        one: u32,
        half: uint32x4_t,
    ) -> uint32x4_t {
        let weight_10 = (plan.fraction as u32 * inverse_vertical) >> 16;
        let weight_01 = (plan.inverse as u32 * vertical) >> 16;
        let weight_11 = (plan.fraction as u32 * vertical) >> 16;
        let weight_00 = one - weight_10 - weight_01 - weight_11;

        let (top_left, top_right) = widen8(vld1_u8(source.as_ptr().add(top + plan.left)));
        let (bottom_left, bottom_right) = widen8(vld1_u8(source.as_ptr().add(bottom + plan.left)));

        let sum = vaddq_u32(
            vaddq_u32(
                vmulq_n_u32(top_left, weight_00),
                vmulq_n_u32(top_right, weight_10),
            ),
            vaddq_u32(
                vmulq_n_u32(bottom_left, weight_01),
                vmulq_n_u32(bottom_right, weight_11),
            ),
        );
        vshrq_n_u32::<16>(vaddq_u32(sum, half))
    }

    /// Composites one sampled pixel over its backdrop, on thirty-two-bit lanes.
    ///
    /// The odd trailing column a paired row leaves behind finishes a single pixel, and a lone pixel has
    /// nothing to share its lanes with, so it is composited wide. The complement of the sampled alpha
    /// is a property of one lane and is wanted in all four: forming `255 - sampled` across the whole
    /// group and broadcasting lane three keeps the value in the vector file, where extracting the lane
    /// to a general register and duplicating the scalar back would cost two register-file crossings on
    /// the chain that leads to the store.
    #[inline]
    unsafe fn composite4(at: *mut u8, sampled: uint32x4_t) {
        let inverse_alpha = vdupq_laneq_u32::<3>(vsubq_u32(vdupq_n_u32(255), sampled));
        let backdrop = widen4((at as *const u32).read_unaligned());
        // The reference's clamp onto 255 is not applied here. The lanes leave at up to 510, and the
        // saturating narrowing at the store reduces them to 255 exactly as the clamp would, so folding
        // the clamp into the store is one fewer dependent instruction between the blend and the byte.
        store4(
            at,
            vaddq_u32(sampled, mul_u8_lanes(backdrop, inverse_alpha)),
        );
    }

    /// Byte indices that spread two pixels' alpha bytes across the two halves of one group.
    ///
    /// A sampled pair spells `r g b a r g b a` in sixteen-bit lanes, so the two alphas are the low
    /// bytes of lanes three and seven — bytes six and fourteen. The composite attenuates every channel
    /// by the *pixel's* alpha, so each alpha is wanted in all four of its own lanes, which is a gather
    /// and not a shift: the table reads bytes six and seven into the first four lanes and fourteen and
    /// fifteen into the last four.
    const ALPHA_LANES: [u8; 16] = [6, 7, 6, 7, 6, 7, 6, 7, 14, 15, 14, 15, 14, 15, 14, 15];

    /// One bilinear resample row, two destination pixels per step with their channels in lanes.
    ///
    /// The two source texels a column straddles are adjacent — `right` is `left` plus one pixel — and
    /// that adjacency is a precondition of this kernel rather than a test inside it. The caller,
    /// [`erl_raster_core::reference::resample_with`], resolves where the run of adjacent-texel columns
    /// ends and hands over only that run; the clamped tail belongs to the reference. The single
    /// eight-byte load per source row then carries both texels, the widening split hands back the left
    /// and the right without a gather, and the four channels of the destination pixel are one lane
    /// group. The blend is the reference's to the arithmetic: the four weights sum to one, the biased
    /// sum is shifted down by sixteen, and the result is composited over the backdrop with the same
    /// exact divide-by-255 and the same saturating add.
    ///
    /// Two columns are walked per step even though neither shares a weight with the other: the two
    /// chains are independent end to end — separate plans, separate loads, separate stores — so the
    /// second fills the pipeline the first would leave half empty, and the counter and the branch are
    /// paid once for both.
    ///
    /// The two samples are then composited together rather than one at a time. A sample is a byte per
    /// channel, so two of them are eight bytes, and the whole composite — the complement of the alpha,
    /// the backdrop scale, the divide by 255 — runs on one sixteen-bit group instead of two
    /// thirty-two-bit ones. The arithmetic is the reference's in both widths: a channel and its
    /// complement are bytes, their product is bounded by `255 * 255` and so fits sixteen bits, and the
    /// biased rounding shift is the same `mul_u8` the scalar kernel evaluates. Nothing is approximated
    /// by the narrower lanes; they simply carry two pixels where the wide ones carried one.
    ///
    /// The complement is taken of the *alpha* and not of each channel, because that is what the
    /// reference attenuates the destination by: every channel of a pixel is scaled by `255 - alpha` of
    /// that same pixel. In lanes that is a gather rather than the element-wise subtract the grouping
    /// invites, so [`ALPHA_LANES`] spreads the two alphas over their halves first. Getting this wrong
    /// is invisible on a cleared target — a zero backdrop contributes nothing either way — which is
    /// why the backdrop case is the one the conformance set has to reach.
    ///
    /// # Safety
    ///
    /// Every plan in `columns` must sample two adjacent texels, so that `plan.right` is
    /// `plan.left + CHANNELS`; the eight-byte load a column starts would otherwise run past the pair it
    /// is meant to read. `top` and `bottom` must be offsets inside `source` with at least
    /// `plan.left + 2 * CHANNELS` bytes of row at each of them, and `target` must hold the four bytes
    /// of every column.
    pub unsafe fn bilinear_row(
        source: &[u8],
        top: usize,
        bottom: usize,
        columns: &[HorizontalPlan],
        fraction_y: i32,
        inverse_y: i32,
        target: &mut [u8],
    ) {
        let vertical = fraction_y as u32;
        let inverse_vertical = inverse_y as u32;
        let one = ONE as u32;
        let half = vdupq_n_u32(HALF as u32);
        let byte_ceiling = vdupq_n_u16(255);
        let rounding = vdupq_n_u16(128);
        let alpha_lanes = vld1q_u8(ALPHA_LANES.as_ptr());
        let count = columns.len();
        let base = target.as_mut_ptr();

        let mut column = 0usize;
        // Two columns per step. A four-column trip -- the same pair walked twice per branch, which is
        // what the operands allow without sharing a weight -- was tried and measured *slower* on both
        // the isolated row and `resample.card`, so the loop stops at two and the branch is left where
        // it is.
        while column + 2 <= count {
            let at = base.add(column * CHANNELS);
            // Both plans are inside the run: `column + 2 <= count` is the loop guard. Reading them
            // without a bounds test takes two `cmp`/`b.hs` pairs out of the step, which is the whole
            // of the loop's remaining scalar overhead.
            let low = bilinear_sample(
                source,
                top,
                bottom,
                columns.get_unchecked(column),
                vertical,
                inverse_vertical,
                one,
                half,
            );
            let high = bilinear_sample(
                source,
                top,
                bottom,
                columns.get_unchecked(column + 1),
                vertical,
                inverse_vertical,
                one,
                half,
            );

            // The two samples are bytes wide, so eight of them fit one sixteen-bit group. Narrowing
            // them together is what lets the whole composite run on eight lanes: the complement of each
            // pixel's alpha multiplies its four backdrop channels in the same width the reference's
            // `mul_u8` works in, and one saturating narrow writes the eight bytes the two pixels spell.
            let sampled = vcombine_u16(vmovn_u32(low), vmovn_u32(high));
            // The table spreads the two alphas over the two halves before the complement is taken, so
            // each channel is attenuated by its own pixel's alpha and not by its own value.
            let alpha =
                vreinterpretq_u16_u8(vqtbl1q_u8(vreinterpretq_u8_u16(sampled), alpha_lanes));
            let inverse_alpha = vsubq_u16(byte_ceiling, alpha);
            let backdrop = vmovl_u8(vld1_u8(at));
            let product = vmulq_u16(backdrop, inverse_alpha);
            let biased = vaddq_u16(product, rounding);
            let divided = vshrq_n_u16::<8>(vaddq_u16(biased, vshrq_n_u16::<8>(biased)));
            vst1_u8(at, vqmovn_u16(vqaddq_u16(sampled, divided)));
            column += 2;
        }

        // The odd trailing column, if the run had one.
        if column < count {
            let at = base.add(column * CHANNELS);
            let sampled = bilinear_sample(
                source,
                top,
                bottom,
                &columns[column],
                vertical,
                inverse_vertical,
                one,
                half,
            );
            composite4(at, sampled);
        }
    }
}
