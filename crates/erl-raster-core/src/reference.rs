//! The deterministic reference path.
//!
//! Every kernel here is integer-only, and the scalar CPU backend runs these very functions. That is
//! the point of the arrangement: the reference is not a second implementation kept in step by
//! discipline, it is *the* implementation, and every vectorised or GPU path is required to reproduce
//! its output exactly. A backend that cannot is wrong, and the dispatcher is told so rather than being
//! asked to look the other way.
//!
//! Two consequences are worth stating plainly, because they constrain everything that follows.
//!
//! The first is that [`fill_glyphs_with`] takes the row blender as a parameter. The scalar path passes
//! the scalar blender, a vectorised backend passes a NEON one, and the traversal, the clipping and the
//! accounting stay in one place. A duplication of the loop would be a duplication of the clipping
//! rules, and clipping is where implementations quietly disagree.
//!
//! The second is that a blur is in place. It reads a region of the target and writes the same region
//! back, which forces whoever implements it to own a scratch buffer and to pay for it inside the
//! measured region, exactly as the GPU would.

use crate::error::{RasterError, Result};
use crate::fixed::{mul_u8, sample_fixed, split_fixed, TapDivisor, HALF, ONE};
use crate::geom::Rect;
use crate::glyph::GlyphRun;
use crate::image::{Color, Surface, CHANNELS};
use crate::op::{Batch, BlurOp, Op, ResampleFilter, ResampleOp, Work};

/// Blends one row of a glyph coverage plane onto a row of the target.
///
/// This is the single hottest inner loop in the library, and the one the vector path replaces. The
/// signature is fixed so that both implementations are interchangeable: a mutable target buffer, the
/// byte offset the span starts at, the coverage bytes, the ink, and how many pixels to blend.
///
/// It also returns the number of pixels that carried ink, which the traversal sums into `Work`. The
/// count lives here rather than in the traversal because the zero-coverage test that decides whether a
/// pixel is touched at all is already being made, so the reference pays nothing for it and a vector
/// kernel can fold it into the lanes it has loaded.
///
/// # Panics
///
/// Panics if the offset, the length or the coverage slice run past the buffer. Callers clip first;
/// this is an internal contract, not a boundary the outside world can reach.
#[must_use]
pub fn blend_span_row(
    target: &mut [u8],
    offset: usize,
    coverage: &[u8],
    color: Color,
    len: usize,
) -> u64 {
    debug_assert!(coverage.len() >= len);
    debug_assert!(offset + len * CHANNELS <= target.len());
    let mut touched = 0u64;
    for (index, &cov) in coverage.iter().take(len).enumerate() {
        if cov == 0 {
            // Fully transparent coverage is the common case on the edges of a glyph and the only
            // case where a read-modify-write cycle can be skipped outright.
            continue;
        }
        touched += 1;
        let at = offset + index * CHANNELS;
        let ink = color.scaled(cov);
        let inverse = 255 - cov;
        target[at] = ink.r.saturating_add(mul_u8(target[at], inverse));
        target[at + 1] = ink.g.saturating_add(mul_u8(target[at + 1], inverse));
        target[at + 2] = ink.b.saturating_add(mul_u8(target[at + 2], inverse));
        target[at + 3] = ink.a.saturating_add(mul_u8(target[at + 3], inverse));
    }
    touched
}

/// Draws a glyph run, using the supplied row blender.
///
/// Returns the number of pixels that actually carried ink. The row blender reports it back, because it
/// is the one already walking the coverage bytes and testing each for zero. The clipping is done once
/// per span, so the inner loop carries no bounds test and the count is exact rather than an upper
/// bound.
pub fn fill_glyphs_with<F>(target: &mut Surface, run: &GlyphRun, blend_row: F) -> Result<u64>
where
    F: Fn(&mut [u8], usize, &[u8], Color, usize) -> u64,
{
    let width = target.width() as i32;
    let height = target.height() as i32;
    let stride = target.stride();
    let mut touched = 0u64;

    for (index, span) in run.spans.iter().enumerate() {
        let mask = run
            .masks
            .get(span.mask)
            .ok_or(RasterError::UnknownGlyphMask {
                span: index,
                masks: run.masks.len(),
            })?;

        let mask_width = mask.size().width as usize;
        let mask_height = mask.size().height as i32;
        if mask_width == 0 || mask_height == 0 {
            continue;
        }

        let first_row = (0 - span.origin.y).max(0);
        let last_row = mask_height.min(height - span.origin.y);
        let first_column = (0 - span.origin.x).max(0);
        let last_column = mask.size().width as i32;
        let last_column = last_column.min(width - span.origin.x);
        if last_row <= first_row || last_column <= first_column {
            continue;
        }

        let len = (last_column - first_column) as usize;
        for row in first_row..last_row {
            let destination_byte = (span.origin.y + row) as usize * stride
                + (span.origin.x + first_column) as usize * CHANNELS;
            let coverage_at = row as usize * mask_width + first_column as usize;
            let coverage = &mask.coverage()[coverage_at..coverage_at + len];
            touched += blend_row(
                target.data_mut(),
                destination_byte,
                coverage,
                run.color,
                len,
            );
        }
    }

    Ok(touched)
}

/// Draws a glyph run with the scalar reference blender.
pub fn fill_glyphs(target: &mut Surface, run: &GlyphRun) -> Result<u64> {
    fill_glyphs_with(target, run, blend_span_row)
}

/// Reads one texel at a byte offset the caller has already proved in bounds.
///
/// The samplers clamp their fetch position to the source before an offset is ever formed, so this
/// never has to answer an out-of-range request the way the earlier per-pixel `texel` did. The
/// assertion records that contract; it is not a test the hot loop pays for. Clamping here instead
/// would smear the last column across every out-of-range fetch, including the ones the bilinear path
/// makes on purpose.
#[inline]
#[must_use]
fn read_pixel(source: &[u8], at: usize) -> Color {
    debug_assert!(at + CHANNELS <= source.len());
    let pixel = &source[at..at + CHANNELS];
    Color::new(pixel[0], pixel[1], pixel[2], pixel[3])
}

/// Samples the nearest texel to a 16.16 source position, clamping to the source bounds.
#[inline]
#[must_use]
fn sample_nearest(
    source: &[u8],
    stride: usize,
    width: u32,
    height: u32,
    fx: i32,
    fy: i32,
) -> Color {
    let x = ((fx + HALF) >> 16).clamp(0, width as i32 - 1) as usize;
    let y = ((fy + HALF) >> 16).clamp(0, height as i32 - 1) as usize;
    read_pixel(source, y * stride + x * CHANNELS)
}

/// The horizontal half of a destination column's sample position, resolved once for the whole image.
///
/// The fixed-point position of a column depends on the column alone, so the two source columns it
/// straddles and the fractions the blend weights are built from are constant down every row. Resolving
/// them once per column takes the split, the clamp and the two column offsets out of the pixel loop,
/// where they were being recomputed for every pixel of every row.
///
/// It is public because the vectorised bilinear row takes the same plans: the split, the clamp and the
/// two offsets are the geometry, and the two kernels must agree on the geometry to the byte.
#[derive(Debug)]
pub struct HorizontalPlan {
    pub left: usize,
    pub right: usize,
    pub fraction: i32,
    pub inverse: i32,
}

impl HorizontalPlan {
    /// Splits a 16.16 source position into the plan a bilinear fetch needs from it.
    #[inline]
    #[must_use]
    fn resolve(fixed_x: i32, last_x: i32) -> Self {
        let (integral, fraction) = split_fixed(fixed_x);
        let column = integral.clamp(0, last_x);
        Self {
            left: column as usize * CHANNELS,
            right: (column + 1).min(last_x) as usize * CHANNELS,
            fraction,
            inverse: ONE - fraction,
        }
    }
}

/// Samples the four texels around a 16.16 source position and mixes them bilinearly.
///
/// The position is no longer split here. Its vertical half is a property of the row and its horizontal
/// half a property of the column, so the caller resolves each once and hands them in; what stays is
/// the blend, and the arithmetic of it is the one the per-pixel form performed.
#[inline]
#[must_use]
fn sample_bilinear(
    source: &[u8],
    top: usize,
    bottom: usize,
    plan: &HorizontalPlan,
    fraction_y: i32,
    inverse_y: i32,
) -> Color {
    // Three weights are computed and the fourth is taken as the remainder, so the four always sum to
    // exactly one and the sampler cannot darken or lighten a flat region. Every product below stays
    // inside thirty-two bits — a fraction is at most `2^16 - 1` and its complement at most `2^16`, so
    // the largest is `(2^16 - 1) * 2^16` — and the weighted sum is bounded by `255 * 2^16`, so the
    // whole of the sampler is exact in thirty-two-bit registers.
    let weight_10 = ((plan.fraction as u32 * inverse_y as u32) >> 16) as i32;
    let weight_01 = ((plan.inverse as u32 * fraction_y as u32) >> 16) as i32;
    let weight_11 = ((plan.fraction as u32 * fraction_y as u32) >> 16) as i32;
    let weight_00 = ONE - weight_10 - weight_01 - weight_11;

    let top_left = read_pixel(source, top + plan.left);
    let top_right = read_pixel(source, top + plan.right);
    let bottom_left = read_pixel(source, bottom + plan.left);
    let bottom_right = read_pixel(source, bottom + plan.right);

    let blend = |a: u8, b: u8, c: u8, d: u8| -> u8 {
        let sum = i32::from(a) * weight_00
            + i32::from(b) * weight_10
            + i32::from(c) * weight_01
            + i32::from(d) * weight_11;
        ((sum + HALF) >> 16) as u8
    };

    Color::new(
        blend(top_left.r, top_right.r, bottom_left.r, bottom_right.r),
        blend(top_left.g, top_right.g, bottom_left.g, bottom_right.g),
        blend(top_left.b, top_right.b, bottom_left.b, bottom_right.b),
        blend(top_left.a, top_right.a, bottom_left.a, bottom_right.a),
    )
}

/// The scalar bilinear row: the geometry already resolved, then the blend and the composite per pixel.
///
/// This is the kernel the vectorised sibling stands in for, and the kernel it falls back to wherever a
/// column's two source offsets are not one pixel apart — the clamped last column, whose right sample is
/// the left one. Keeping that fallback here rather than in the assembly kernel is what leaves the two
/// paths one definition of the geometry to agree on.
pub fn bilinear_row_scalar(
    source: &[u8],
    top: usize,
    bottom: usize,
    columns: &[HorizontalPlan],
    fraction_y: i32,
    inverse_y: i32,
    target: &mut [u8],
) {
    for (slice, plan) in target.chunks_exact_mut(CHANNELS).zip(columns.iter()) {
        let sampled = sample_bilinear(source, top, bottom, plan, fraction_y, inverse_y);
        let composited = sampled.over(read_pixel(slice, 0));
        slice.copy_from_slice(&[composited.r, composited.g, composited.b, composited.a]);
    }
}

/// Scales a source surface into a destination rectangle, compositing source-over onto the target.
///
/// Returns the number of destination pixels written.
///
/// The mapping is derived from the *unclipped* destination rectangle, not from the part that survives
/// clipping. Deriving it from the clipped one would rescale the image as it slid off the edge of the
/// surface, which is the kind of subtle wrongness that only shows up in an animation.
///
/// A sample position has a horizontal half that depends on the column alone and a vertical half that
/// depends on the row alone. Both are resolved once — the horizontal one for the whole image, the
/// vertical one per row — and the pixel loop is left with the blend. The split, the clamps and the
/// column and row offsets were recomputed at every pixel before; resolving them outside recomputes
/// nothing, and the values handed to the blend are the ones the per-pixel form computed, so the bytes
/// are the ones it returned.
pub fn resample(target: &mut Surface, op: &ResampleOp) -> Result<u64> {
    resample_with(target, op, bilinear_row_scalar)
}

/// The resample traversal, with the bilinear row kernel taken as a parameter.
///
/// Everything that is geometry — the fixed-point sample positions, the clipping, the per-column plans,
/// the per-row vertical split, the mapping from destination row to source rows — is resolved here, once,
/// and is the only place it is resolved. The two kernels that can walk a row therefore cannot disagree
/// about where a pixel samples from; they can only differ in how they evaluate the same blend, and
/// [`bilinear_row_scalar`] is the definition the vectorised one has to reproduce.
pub fn resample_with<F>(target: &mut Surface, op: &ResampleOp, bilinear_row: F) -> Result<u64>
where
    F: Fn(&[u8], usize, usize, &[HorizontalPlan], i32, i32, &mut [u8]),
{
    let Some(region) = op.destination.clamp_to(target.size()) else {
        return Ok(0);
    };

    let source = &op.source;
    let source_width = source.width();
    let source_height = source.height();
    if source_width == 0 || source_height == 0 {
        return Ok(0);
    }

    let destination_width = op.destination.width;
    let destination_height = op.destination.height;
    if destination_width == 0 || destination_height == 0 {
        return Ok(0);
    }

    let source_stride = source.stride();
    let source_data = source.data();
    let target_stride = target.stride();
    let width_bytes = region.width as usize * CHANNELS;
    let last_x = source_width as i32 - 1;
    let last_y = source_height as i32 - 1;

    // `sample_fixed` carries the only division in the sampler, and it is a division by the destination
    // size alone, so resolving it once per destination column answers the identical fixed-point value
    // the per-pixel call returned, for every row at once.
    let fixed_xs: Vec<i32> = (0..region.width)
        .map(|column| {
            let destination_x = (region.x - op.destination.x) as u32 + column;
            sample_fixed(destination_x, source_width, destination_width)
        })
        .collect();

    let mut written = 0u64;
    let target_data = target.data_mut();

    match op.filter {
        ResampleFilter::Nearest => {
            for row in 0..region.height {
                let destination_y = (region.y - op.destination.y) as u32 + row;
                let fixed_y = sample_fixed(destination_y, source_height, destination_height);
                let target_row =
                    (region.y + row as i32) as usize * target_stride + region.x as usize * CHANNELS;
                let target_slice = &mut target_data[target_row..target_row + width_bytes];

                for (slice, &fixed_x) in
                    target_slice.chunks_exact_mut(CHANNELS).zip(fixed_xs.iter())
                {
                    let sampled = sample_nearest(
                        source_data,
                        source_stride,
                        source_width,
                        source_height,
                        fixed_x,
                        fixed_y,
                    );
                    let composited = sampled.over(read_pixel(slice, 0));
                    slice.copy_from_slice(&[
                        composited.r,
                        composited.g,
                        composited.b,
                        composited.a,
                    ]);
                    written += 1;
                }
            }
        }
        ResampleFilter::Bilinear => {
            // The horizontal half of every sample position is a property of the column and nothing
            // else, so it is resolved here, once, instead of once per pixel.
            let columns: Vec<HorizontalPlan> = fixed_xs
                .iter()
                .map(|&fixed_x| HorizontalPlan::resolve(fixed_x, last_x))
                .collect();

            // A column is a pair — its two source texels adjacent — unless its sample was clamped onto
            // the last source column, and that is the one shape a kernel reading the pair as a single
            // adjacent run cannot evaluate. Those columns form a suffix: the integral part of a
            // destination row never decreases, so the first column to reach the last source column is
            // followed only by columns that have too. Their boundary is a property of the columns and
            // not of the row, so it is resolved here, once, and the row loop is left with nothing to
            // test; the tail goes to the scalar row, which is the definition the paired row is measured
            // against. The boundary is the *first* clamped column rather than the last paired one, so
            // the split is correct even if a plan that sampled backwards ever broke the suffix.
            let paired = columns
                .iter()
                .position(|plan| plan.right != plan.left + CHANNELS)
                .unwrap_or(columns.len());
            let paired_bytes = paired * CHANNELS;

            for row in 0..region.height {
                let destination_y = (region.y - op.destination.y) as u32 + row;
                let fixed_y = sample_fixed(destination_y, source_height, destination_height);
                // And the vertical half is a property of the row: the two source rows it straddles and
                // the fraction the weights are built from.
                let (integral_y, fraction_y) = split_fixed(fixed_y);
                let column_y = integral_y.clamp(0, last_y);
                let top = column_y as usize * source_stride;
                let bottom = (column_y + 1).min(last_y) as usize * source_stride;
                let inverse_y = ONE - fraction_y;
                let target_row =
                    (region.y + row as i32) as usize * target_stride + region.x as usize * CHANNELS;
                let target_slice = &mut target_data[target_row..target_row + width_bytes];

                // `columns` holds one plan per clipped destination column, so the paired run and the
                // clamped tail cover the row exactly and neither half is empty by accident.
                let (head, tail) = target_slice.split_at_mut(paired_bytes);
                bilinear_row(
                    source_data,
                    top,
                    bottom,
                    &columns[..paired],
                    fraction_y,
                    inverse_y,
                    head,
                );
                if paired < columns.len() {
                    bilinear_row_scalar(
                        source_data,
                        top,
                        bottom,
                        &columns[paired..],
                        fraction_y,
                        inverse_y,
                        tail,
                    );
                }
                written += u64::from(region.width);
            }
        }
    }

    Ok(written)
}

/// One horizontal box pass, edge pixels duplicating the border.
///
/// The window slides rather than being re-summed at every column. A box of `2r + 1` taps re-read at
/// each step touches `2r + 1` samples per output pixel; carried as a running sum it touches two, the
/// one entering the window and the one leaving it, and the radius stops multiplying the column count.
/// The integer is the one the re-sum would have produced, because the window is the same *multiset*
/// of samples: moving from the window centred on `column` to the one centred on `column + 1` drops
/// `clamp(column - 1 - radius)` and adds `clamp(column + radius)`, which is the whole of the shift.
/// The dropped sample is always one the current sum still holds, so the running total never goes
/// negative and nothing has to be recomputed to recover.
///
/// The clamped taps only matter on the first and last `radius` columns, and testing them on every
/// column instead costs two `csel`s and two branches per sample — more than the running sum saves. The
/// pass is therefore split into the two border bands, where the clamps are real, and the interior,
/// where `column + radius` is known to sit inside the row and `column - 1 - radius` is known to have
/// entered it, so both taps index the row directly. The three bands partition `1..width` and each
/// update is the same `+= entering, -= leaving`, so the bytes are unchanged.
///
/// The four channels advance together rather than one pass each. A channel-at-a-time sweep runs the
/// column loop, its band tests and its pointer arithmetic four times over the same row and reads each
/// pixel as four separate strided bytes. Carrying four running sums instead shares all of that once,
/// reads the four channels of a pixel as one contiguous group, and writes them back as one. The sums
/// stay independent per channel, so every channel sees the exact sequence of adds and subtractions it
/// saw before and the bytes are identical.
///
/// This is also the signature [`blur_with`] hands to a vectorised implementation, which is why it is
/// public and why it takes the stride and the region rather than a surface.
#[must_use]
pub fn box_horizontal(
    source: &[u8],
    source_stride: usize,
    region: Rect,
    radius: u32,
    output: &mut [u8],
) -> u64 {
    box_horizontal_with(
        source,
        source_stride,
        region,
        radius,
        output,
        horizontal_interior,
    )
}

/// The scalar interior band, the kernel [`box_horizontal_with`] exists to swap out.
///
/// It reads and writes the running sums through a mutable slice so that a vectorised kernel can keep
/// the four lanes in a register across the whole band and store them once at the end. The sums arrive
/// already carrying the divisor's rounding bias — the traversal seeds them that way — so the
/// normalisation here and in the vector kernel is the bias-free form.
fn horizontal_interior(
    enters: &[u8],
    leaves: &[u8],
    slots: &mut [u8],
    sums: &mut [u32],
    divisor: &TapDivisor,
) {
    for ((enter, leave), slot) in enters
        .chunks_exact(CHANNELS)
        .zip(leaves.chunks_exact(CHANNELS))
        .zip(slots.chunks_exact_mut(CHANNELS))
    {
        for channel in 0..CHANNELS {
            sums[channel] = sums[channel] + u32::from(enter[channel]) - u32::from(leave[channel]);
            slot[channel] = divisor.normalise_biased(sums[channel]);
        }
    }
}

/// One horizontal box pass with the interior band supplied by the caller.
///
/// The window accumulation and the two border bands, where the taps are genuinely clamped, stay here;
/// only the interior — the columns whose taps are known to sit inside the row and which advance one
/// pixel at a time — is the caller's. That is the same trade [`fill_glyphs_with`] makes, and for the
/// same reason: the clamping is the part where an off-by-one hides, so it is written once and every
/// kernel inherits it rather than reproducing it.
///
/// The interior is handed slices rather than raw offsets or a surface, so a kernel sees exactly the
/// bytes it may read and write and nothing else.
///
/// The running sums carry the divisor's rounding bias from the moment they are seeded, so the whole
/// pass — the first column, the two borders and the interior — normalises with
/// [`TapDivisor::normalise_biased`]. Seeding the bias once per row instead of adding it at every
/// pixel is free for the scalar form and removes one add per normalisation from the vector one.
pub fn box_horizontal_with<F>(
    source: &[u8],
    source_stride: usize,
    region: Rect,
    radius: u32,
    output: &mut [u8],
    interior: F,
) -> u64
where
    F: Fn(&[u8], &[u8], &mut [u8], &mut [u32], &TapDivisor),
{
    let width = region.width as i32;
    let row_bytes = region.width as usize * CHANNELS;
    let radius = radius as i32;
    // The tap count the pass normalises by, resolved into the multiply that replaces its division.
    // It is the same for every pixel of every row, which is what makes resolving it here worth doing.
    let divisor = TapDivisor::new((radius * 2 + 1) as u32);
    let last = width - 1;
    // The first column whose leaving tap has entered the row, and the first whose entering tap runs
    // past it. The interior is the columns below both.
    let entering_inside = radius + 1;
    let leaving_inside = width - radius;

    // The longest clamped border band the repeated-pixel handoff below can hold. Radii past it keep
    // the scalar border loops, which are correct for every shape.
    const PINNED_MAX: usize = 128;
    // One border band's pinned tap, rewritten per row and per band: the pixel the clamp holds is the
    // same for the whole band, so the run handed to the kernel is that pixel repeated.
    let mut edge = [0u8; PINNED_MAX * CHANNELS];

    for row in 0..region.height as i32 {
        let row_start = (region.y + row) as usize * source_stride + region.x as usize * CHANNELS;
        // One bounds test for the whole row, checked once instead of once per sample: every index
        // below is a column the loop has already bounded, so the slice's length proves it too.
        let input = &source[row_start..row_start + row_bytes];
        let output_row = row as usize * row_bytes;
        let out = &mut output[output_row..output_row + row_bytes];

        // The window centred on the first column, its taps clamped the way the border duplicates. The
        // seed is the rounding bias, so the running value is `sum + half` from here on.
        //
        // When the radius fits inside the row every clamped tap is the first column, so the window is
        // that column counted `radius + 1` times followed by the columns after it, and both the
        // repeated reads and the clamp on every tap disappear. The general form stays for the narrow
        // rows where the taps really do land on both borders, and the sum is the same integer either
        // way, so the bytes are identical.
        let mut sums = [divisor.half(); CHANNELS];
        if radius <= last {
            let head = &input[..CHANNELS];
            for (sum, byte) in sums.iter_mut().zip(head) {
                *sum += u32::from(*byte) * (radius as u32 + 1);
            }
            for tap in 1..=radius {
                let at = tap as usize * CHANNELS;
                for (sum, byte) in sums.iter_mut().zip(&input[at..at + CHANNELS]) {
                    *sum += u32::from(*byte);
                }
            }
        } else {
            for tap in -radius..=radius {
                let at = tap.clamp(0, last) as usize * CHANNELS;
                for (sum, byte) in sums.iter_mut().zip(&input[at..at + CHANNELS]) {
                    *sum += u32::from(*byte);
                }
            }
        }
        for (slot, sum) in out.iter_mut().zip(sums) {
            *slot = divisor.normalise_biased(sum);
        }

        // On a row wide enough that neither border band reaches across to the opposite edge, each
        // band's clamped tap is the same pixel for the whole band — the left band keeps subtracting
        // column 0, the right band keeps adding the last column. Handing the kernel that pixel as a
        // run of the band's length lets the band reuse the interior kernel with the identical
        // per-column `+= entering, -= leaving` the scalar loops perform, so the bytes are unchanged.
        // Rows too narrow for it, and radii beyond what the run buffer holds, keep the scalar loops.
        let pinned = radius > 0 && radius <= PINNED_MAX as i32 && radius * 2 <= last;
        let mut column = 1;
        if pinned {
            let length = radius as usize;
            let run = &mut edge[..length * CHANNELS];
            for pixel in run.chunks_exact_mut(CHANNELS) {
                pixel.copy_from_slice(&input[..CHANNELS]);
            }
            let after = (radius as usize + 1) * CHANNELS;
            let enters = &input[after..after + length * CHANNELS];
            let slots = &mut out[CHANNELS..after];
            interior(enters, run, slots, &mut sums, &divisor);
            column = radius + 1;
        } else {
            while column < width && column < entering_inside {
                // Every column here is within `radius` of the row's start, so `column - 1 - radius` is
                // negative and the leaving tap clamps onto the first column. The clamp is the constant,
                // not a value to compute.
                let entering = (column + radius).clamp(0, last) as usize * CHANNELS;
                let at = column as usize * CHANNELS;
                for channel in 0..CHANNELS {
                    sums[channel] = sums[channel] + u32::from(input[entering + channel])
                        - u32::from(input[channel]);
                    out[at + channel] = divisor.normalise_biased(sums[channel]);
                }
                column += 1;
            }
        }
        // The interior is the only band whose taps need no clamp, and both of its tap indices advance
        // by exactly one pixel per step. It is handed to the kernel as three runs — the bytes
        // entering the window, the bytes leaving it, and the slots to write — so a kernel works on
        // whole pixels and carries no per-pixel index arithmetic of its own.
        let interior_end = leaving_inside.min(width);
        if column < interior_end {
            let length = (interior_end - column) as usize;
            let entering = (column + radius) as usize * CHANNELS;
            let out_at = column as usize * CHANNELS;
            let enters = &input[entering..entering + length * CHANNELS];
            let leaves = &input[..length * CHANNELS];
            let slots = &mut out[out_at..out_at + length * CHANNELS];
            interior(enters, leaves, slots, &mut sums, &divisor);
            column = interior_end;
        }
        if pinned {
            // Symmetrically, every column of this band is at least `radius` past the first — the
            // interior above stops at `width - radius` — so `column + radius` runs past the row and
            // the entering tap clamps onto the last column for the whole band. The leaving tap walks
            // the run `radius` wide that ends just before the last column, so it too needs no clamp.
            let length = radius as usize;
            let run = &mut edge[..length * CHANNELS];
            let last_at = last as usize * CHANNELS;
            for pixel in run.chunks_exact_mut(CHANNELS) {
                pixel.copy_from_slice(&input[last_at..last_at + CHANNELS]);
            }
            let border = (width as usize - radius as usize - 1) * CHANNELS;
            let leaves = &input[border - length * CHANNELS..border];
            let slots = &mut out[border + CHANNELS..];
            interior(run, leaves, slots, &mut sums, &divisor);
        } else {
            // The same symmetry the pinned branch relies on: `column + radius` always runs past the
            // row here, so the entering tap clamps onto the last column — a constant, not a value.
            let entering = last as usize * CHANNELS;
            while column < width {
                let leaving = (column - 1 - radius).clamp(0, last) as usize * CHANNELS;
                let at = column as usize * CHANNELS;
                for channel in 0..CHANNELS {
                    sums[channel] = sums[channel] + u32::from(input[entering + channel])
                        - u32::from(input[leaving + channel]);
                    out[at + channel] = divisor.normalise_biased(sums[channel]);
                }
                column += 1;
            }
        }
    }

    region.size().area()
}

/// One vertical box pass over an already horizontally blurred plane.
///
/// The window slides down a column exactly as the horizontal one slides across a row, and for the
/// same reason: see [`box_horizontal`]. The four channels advance together for the same reason they
/// do there.
///
/// The sweep runs row by row and carries a running sum for *every* column at once, rather than
/// finishing one column before starting the next. The two produce the same bytes — each column sees
/// the identical sequence of adds and subtractions in the identical order — but only the row-major
/// form walks the plane contiguously: every step reads two whole source rows and writes one output
/// row, in address order, and the row the window drops was read one window-length earlier and is
/// still in the first-level cache. Finishing a column first strides down the plane instead, touching
/// one cache line per output row for as many rows as the plane is tall, which is exactly the traffic
/// a streaming sweep avoids. The column sums live in a scratch row of `width * CHANNELS` words, small
/// enough to stay resident beside the streams. The clamp is applied once per row rather than once per
/// pixel, so it costs nothing in the inner loop and the border rows come out right by construction.
///
/// As in the horizontal pass, the scratch is seeded with the divisor's rounding bias so the
/// normalisation is the bias-free form and no add is spent on it per pixel.
///
/// The output carries its own stride, which the source's does not have to match. Every pass but the
/// last writes a packed plane whose rows are `row_bytes` apart, and the last one writes the region
/// back into the target, whose rows are the surface's stride apart; giving the store its own stride
/// lets that final sweep land in the target directly instead of into a plane that is copied across
/// afterwards. The arithmetic does not see the difference, so no byte moves.
#[must_use]
pub fn box_vertical(
    source: &[u8],
    source_stride: usize,
    output_stride: usize,
    width: usize,
    height: usize,
    radius: u32,
    output: &mut [u8],
) -> u64 {
    let radius = radius as i32;
    // Same story as the horizontal pass: one divisor, resolved once, used down the whole plane.
    let divisor = TapDivisor::new((radius * 2 + 1) as u32);
    let last = height as i32 - 1;
    let row_bytes = width * CHANNELS;

    // One running sum per column channel, carried across the whole sweep. The window centred on the
    // first output row is accumulated tap by tap in the order the per-column form accumulated it, so
    // each column's total sees the identical sequence of additions. The bias is the seed.
    let mut sums = vec![divisor.half(); row_bytes];
    for tap in -radius..=radius {
        let at = tap.clamp(0, last) as usize * source_stride;
        let row = &source[at..at + row_bytes];
        for (sum, byte) in sums.iter_mut().zip(row) {
            *sum += u32::from(*byte);
        }
    }

    let first = &mut output[..row_bytes];
    for (slot, sum) in first.iter_mut().zip(sums.iter()) {
        *slot = divisor.normalise_biased(*sum);
    }

    for row in 1..height as i32 {
        let entering = (row + radius).clamp(0, last) as usize * source_stride;
        let leaving = (row - 1 - radius).clamp(0, last) as usize * source_stride;
        let enters = &source[entering..entering + row_bytes];
        let leaves = &source[leaving..leaving + row_bytes];
        let out_at = row as usize * output_stride;
        let slots = &mut output[out_at..out_at + row_bytes];
        for ((slot, sum), (enter, leave)) in slots
            .iter_mut()
            .zip(sums.iter_mut())
            .zip(enters.iter().zip(leaves.iter()))
        {
            // Add the entering tap then drop the leaving one, in the same order the per-column form
            // used; the running total still holds the leaving sample, so it never goes negative.
            *sum = *sum + u32::from(*enter) - u32::from(*leave);
            *slot = divisor.normalise_biased(*sum);
        }
    }

    (width * height) as u64
}

/// Blurs a region of the target in place, with the two box passes supplied by the caller.
///
/// The passes are parameters for the same reason [`fill_glyphs_with`] takes its row blender: the
/// scratch planes, the ping-pong between them and the write back into the target are the part that
/// must not differ between the reference and a vectorised backend, and they live here once. A backend
/// hands in its own horizontal and vertical passes and inherits every decision about where they read,
/// how many times they run and which plane they land in.
///
/// The two planes come from `scratch`, which the caller owns. Its contents are never read before they
/// are written, so it carries no contract beyond its length, and a caller that runs many blurs hands
/// back the same buffer each time so the two planes are allocated and touched once rather than per
/// call. [`blur`] passes a fresh buffer, which is what a one-shot caller wants.
///
/// Each pass is a plain slice-to-slice sweep rather than something that knows about a surface, so a
/// pass sees the packed plane it actually operates on and the stride it is laid out with.
pub fn blur_with<H, V>(
    target: &mut Surface,
    op: &BlurOp,
    scratch: &mut Vec<u8>,
    horizontal: H,
    vertical: V,
) -> Result<u64>
where
    H: Fn(&[u8], usize, Rect, u32, &mut [u8]) -> u64,
    V: Fn(&[u8], usize, usize, usize, usize, u32, &mut [u8]) -> u64,
{
    let Some(region) = op.region.clamp_to(target.size()) else {
        return Ok(0);
    };
    if region.is_empty() || op.radius == 0 {
        return Ok(0);
    }

    let stride = target.stride();
    let row_bytes = region.width as usize * CHANNELS;
    let packed = Rect::new(0, 0, region.width, region.height);
    let plane_bytes = row_bytes * region.height as usize;

    // The two packed planes ping-pong through the passes. They are scratch, not output: every byte of
    // each is written by the pass that produces it before the pass that follows reads any, so their
    // contents are never observed before they are set and the caller's buffer needs no fill. The
    // buffer is the caller's so that a repeat caller reuses one allocation and its already-touched
    // pages; a caller that fires once pays only for the two planes it actually needs.
    scratch.resize(plane_bytes * 2, 0);
    let (horizontal_plane, vertical_plane) = scratch.split_at_mut(plane_bytes);

    // Only the first horizontal pass reads the target. Every later pass reads the packed plane the
    // previous vertical pass wrote, and the last vertical pass writes the region straight back into
    // the target through the surface's own stride, so a multi-pass blur is written to the target once
    // instead of once per pass and then copied across. The passes ping-pong between the two packed
    // planes and the region's pixels travel through exactly the same kernels in exactly the same
    // order, so the bytes are unchanged.
    let _ = horizontal(
        target.data(),
        stride,
        region,
        op.radius,
        &mut *horizontal_plane,
    );

    let destination = target.data_mut();
    let base = region.y as usize * stride + region.x as usize * CHANNELS;
    // The two passes report the area they touched, which is the same region on every pass, so the last
    // vertical pass already carries the answer this function returns.
    let mut touched = 0;
    for pass in 0..op.passes {
        if pass + 1 < op.passes {
            touched = vertical(
                &*horizontal_plane,
                row_bytes,
                row_bytes,
                region.width as usize,
                region.height as usize,
                op.radius,
                &mut *vertical_plane,
            );
            let _ = horizontal(
                &*vertical_plane,
                row_bytes,
                packed,
                op.radius,
                &mut *horizontal_plane,
            );
        } else {
            // The last pass lands in the target, whose rows are the surface's stride apart rather than
            // the plane's `row_bytes`, so it takes the two strides separately and stores where the
            // region belongs without a copy on the side.
            touched = vertical(
                &*horizontal_plane,
                row_bytes,
                stride,
                region.width as usize,
                region.height as usize,
                op.radius,
                &mut destination[base..],
            );
        }
    }

    Ok(touched)
}

/// Blurs a region of the target in place, with the scalar reference passes.
///
/// Returns the number of region pixels the blur touched, before the pass and tap multiplier that turns
/// it into work units. Edge pixels duplicate the border rather than being renormalised by a smaller
/// tap count: a renormalisation makes the divisor vary per pixel, which costs a division per channel
/// and gives the vector path nothing to line up on.
pub fn blur(target: &mut Surface, op: &BlurOp) -> Result<u64> {
    // A one-shot caller, so the scratch buffer is born and dies with the call.
    let mut scratch = Vec::new();
    blur_with(target, op, &mut scratch, box_horizontal, box_vertical)
}

/// Runs a whole batch against a target, with the scalar reference kernels.
///
/// The target must be the size the batch was built for. That check is the only validation the hot
/// path performs, and it is worth its cost: a mismatched pair would otherwise write past the end of a
/// buffer, which is a crash rather than a wrong pixel.
pub fn execute(target: &mut Surface, batch: &Batch) -> Result<Work> {
    if batch.target() != target.size() {
        return Err(RasterError::TargetMismatch {
            batch: (batch.target().width, batch.target().height),
            target: (target.width(), target.height()),
        });
    }

    let mut work = Work::default();
    for op in batch.ops() {
        work += match op {
            Op::FillGlyphs(run) => Work {
                operations: 1,
                glyph_pixels: fill_glyphs(target, run)?,
                ..Work::default()
            },
            Op::Resample(resample_op) => Work {
                operations: 1,
                resample_pixels: resample(target, resample_op)?,
                source_bytes: resample_op.source_bytes(),
                ..Work::default()
            },
            Op::Blur(blur_op) => {
                let area = blur(target, blur_op)?;
                Work {
                    operations: 1,
                    blur_pixels: area * u64::from(blur_op.passes) * u64::from(blur_op.taps()) * 2,
                    ..Work::default()
                }
            }
        };
    }

    Ok(work)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixed::div_round;
    use crate::geom::{Point, Size};
    use crate::glyph::GlyphMask;
    use crate::op::BlurOp;

    #[test]
    fn a_blur_leaves_a_flat_region_flat() {
        // The strongest statement a box blur has to satisfy: it averages, so a region where every
        // pixel is the same must come back unchanged. A rounding error anywhere shows up immediately.
        let size = Size::new(24, 24);
        let mut surface =
            Surface::filled(size, Color::from_straight(90, 140, 200, 255)).expect("allocates");
        let before = surface.clone();
        blur(&mut surface, &BlurOp::new(Rect::from_size(size), 5, 3)).expect("blurs");
        assert_eq!(surface, before);
    }

    #[test]
    fn a_blur_spreads_a_single_bright_pixel() {
        let size = Size::new(16, 16);
        let mut surface = Surface::try_new(size).expect("allocates");
        surface.set_pixel(8, 8, Color::from_straight(255, 255, 255, 255));
        blur(&mut surface, &BlurOp::new(Rect::from_size(size), 2, 1)).expect("blurs");
        // A box blur averages, and the average is a *separable* one: five taps across then five down
        // leave the single bright texel spread over twenty-five positions, so the centre comes back at
        // 255 divided twice, not at 255. Expecting the original value here would only be right for a
        // blur that sums instead of averaging, which the flat-region test already rules out.
        let expected = div_round(u32::from(div_round(255, 5)), 5);
        assert_eq!(surface.pixel(8, 8).a, expected);
        assert!(
            surface.pixel(7, 8).a > 0,
            "the blur should have spread outwards"
        );
        assert_eq!(surface.pixel(0, 0).a, 0, "and not reached the far corner");
    }

    #[test]
    fn resampling_at_the_same_size_is_close_to_the_identity() {
        let size = Size::new(32, 32);
        let mut source = Surface::try_new(size).expect("allocates");
        for y in 0..32 {
            for x in 0..32 {
                source.set_pixel(
                    x,
                    y,
                    Color::from_straight((x * 8) as u8, (y * 8) as u8, 10, 255),
                );
            }
        }
        let mut target = Surface::try_new(size).expect("allocates");
        let op = ResampleOp::new(
            source.clone(),
            Rect::from_size(size),
            ResampleFilter::Bilinear,
        );
        resample(&mut target, &op).expect("resamples");
        // An identity scale samples exactly on texel centres, so every pixel must come back exactly.
        assert_eq!(target, source);
    }

    #[test]
    fn a_nearest_resample_picks_the_source_pixel_under_each_destination_centre() {
        let source_size = Size::new(2, 1);
        let mut source = Surface::try_new(source_size).expect("allocates");
        source.set_pixel(0, 0, Color::new(10, 0, 0, 255));
        source.set_pixel(1, 0, Color::new(200, 0, 0, 255));

        let target_size = Size::new(4, 1);
        let mut target = Surface::try_new(target_size).expect("allocates");
        let op = ResampleOp::new(
            source,
            Rect::from_size(target_size),
            ResampleFilter::Nearest,
        );
        resample(&mut target, &op).expect("resamples");

        assert_eq!(target.pixel(0, 0).r, 10);
        assert_eq!(target.pixel(1, 0).r, 10);
        assert_eq!(target.pixel(2, 0).r, 200);
        assert_eq!(target.pixel(3, 0).r, 200);
    }

    #[test]
    fn glyph_coverage_blends_proportionally() {
        let size = Size::new(4, 1);
        let mut target = Surface::filled(size, Color::OPAQUE_BLACK).expect("allocates");
        let mut mask = GlyphMask::blank(Size::new(4, 1));
        mask.set(0, 0, 255);
        mask.set(1, 0, 128);
        let mut run = GlyphRun::new(Color::WHITE);
        run.place(mask, Point::ORIGIN);

        let touched = fill_glyphs(&mut target, &run).expect("draws");
        assert_eq!(touched, 2);
        assert_eq!(target.pixel(0, 0).r, 255);
        assert_eq!(target.pixel(1, 0).r, 128);
        assert_eq!(target.pixel(2, 0).r, 0);
    }

    #[test]
    fn a_run_clipped_entirely_off_the_surface_changes_nothing() {
        let size = Size::new(8, 8);
        let mut target = Surface::filled(size, Color::OPAQUE_BLACK).expect("allocates");
        let before = target.clone();
        let mut mask = GlyphMask::blank(Size::new(4, 4));
        mask.set(1, 1, 255);
        let mut run = GlyphRun::new(Color::WHITE);
        run.place(mask, Point::new(100, 100));
        assert_eq!(fill_glyphs(&mut target, &run).expect("draws"), 0);
        assert_eq!(target, before);
    }

    #[test]
    fn a_run_partly_off_the_surface_clips_the_right_way() {
        // Only the two rightmost columns of the mask should land on the surface.
        let size = Size::new(2, 1);
        let mut target = Surface::try_new(size).expect("allocates");
        let mut mask = GlyphMask::blank(Size::new(4, 1));
        mask.set(0, 0, 255);
        mask.set(1, 0, 255);
        mask.set(2, 0, 255);
        mask.set(3, 0, 255);
        let mut run = GlyphRun::new(Color::WHITE);
        run.place(mask, Point::new(-2, 0));
        assert_eq!(fill_glyphs(&mut target, &run).expect("draws"), 2);
        assert_eq!(target.pixel(0, 0).a, 255);
        assert_eq!(target.pixel(1, 0).a, 255);
    }

    #[test]
    fn a_batch_built_for_another_size_is_refused() {
        let batch = Batch::new(Size::new(4, 4));
        let mut target = Surface::try_new(Size::new(8, 8)).expect("allocates");
        assert!(matches!(
            execute(&mut target, &batch),
            Err(RasterError::TargetMismatch { .. })
        ));
    }
}
