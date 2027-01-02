// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pure pixel conversions the system backends use: device formats in, RGBA out. No hardware, no
//! allocation beyond the returned buffer.
/// The largest frame edge accepted; anything larger is refused so the size math stays bounded.
const MAX_DIMENSION: u32 = 16_384;

fn frame_pixels(width: u32, height: u32) -> Option<u64> {
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return None;
    }
    Some(u64::from(width) * u64::from(height))
}

/// Returns the RGBA output length when `src` holds exactly `width * height` pixels of
/// `src_channels` bytes each.
fn checked_out_len(src: &[u8], width: u32, height: u32, src_channels: u64) -> Option<usize> {
    let pixels = frame_pixels(width, height)?;
    if src.len() as u64 != pixels * src_channels {
        return None;
    }
    usize::try_from(pixels * 4).ok()
}

/// Reorders an `RGB8` buffer to `RGBA` with an opaque alpha; `None` unless the length matches
/// `width * height * 3`.
pub fn rgba_from_rgb(src: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    rgba_from_rgb_into(src, width, height, &mut out).then_some(out)
}

/// Expands a single-channel `GRAY8` buffer to `RGBA`; `None` unless the length matches
/// `width * height`.
pub fn rgba_from_gray(src: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    rgba_from_gray_into(src, width, height, &mut out).then_some(out)
}

/// Converts packed `YUYV422` (Y0 U Y1 V per four bytes) to `RGBA` with the BT.601 studio-swing
/// matrix; `None` unless the length matches `width * height * 2` and the width is even.
pub fn rgba_from_yuyv(src: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    rgba_from_yuyv_into(src, width, height, &mut out).then_some(out)
}

/// Converts an `NV12` frame (a full-resolution Y plane followed by quarter-resolution
/// interleaved UV, U first) to `RGBA`; `None` unless the width and height are even and the
/// length matches `width * height * 3 / 2`. Both pixels of each 2x2 block share one chroma.
pub fn rgba_from_nv12(src: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    rgba_from_nv12_into(src, width, height, &mut out).then_some(out)
}

/// Reverses a packed `BGR8` buffer to `RGBA` with an opaque alpha; `None` unless the length
/// matches `width * height * 3`.
pub fn rgba_from_bgr(src: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    rgba_from_bgr_into(src, width, height, &mut out).then_some(out)
}

/// Writes the `RGB8` to `RGBA` conversion into `out`, reusing its allocation. Returns `false`
/// (leaving `out` untouched) unless the length matches `width * height * 3`.
pub fn rgba_from_rgb_into(src: &[u8], width: u32, height: u32, out: &mut Vec<u8>) -> bool {
    let Some(out_len) = checked_out_len(src, width, height, 3) else {
        return false;
    };
    out.resize(out_len, 0);
    for (px, dst) in src.chunks_exact(3).zip(out.chunks_exact_mut(4)) {
        dst[0] = px[0];
        dst[1] = px[1];
        dst[2] = px[2];
        dst[3] = 255;
    }
    true
}

/// Writes the `GRAY8` to `RGBA` expansion into `out`, reusing its allocation. Returns `false`
/// (leaving `out` untouched) unless the length matches `width * height`.
pub fn rgba_from_gray_into(src: &[u8], width: u32, height: u32, out: &mut Vec<u8>) -> bool {
    let Some(out_len) = checked_out_len(src, width, height, 1) else {
        return false;
    };
    out.resize(out_len, 0);
    for (&y, dst) in src.iter().zip(out.chunks_exact_mut(4)) {
        dst[0] = y;
        dst[1] = y;
        dst[2] = y;
        dst[3] = 255;
    }
    true
}

/// Writes the packed `YUYV422` to `RGBA` conversion into `out`, reusing its allocation. Returns
/// `false` (leaving `out` untouched) unless the length matches `width * height * 2` and the
/// width is even.
pub fn rgba_from_yuyv_into(src: &[u8], width: u32, height: u32, out: &mut Vec<u8>) -> bool {
    if !width.is_multiple_of(2) {
        return false;
    }
    let Some(out_len) = checked_out_len(src, width, height, 2) else {
        return false;
    };
    out.resize(out_len, 0);
    for (pair, dst) in src.chunks_exact(4).zip(out.chunks_exact_mut(8)) {
        let (y0, u, y1, v) = (pair[0], pair[1], pair[2], pair[3]);
        dst[..4].copy_from_slice(&yuv_to_rgba(y0, u, v));
        dst[4..].copy_from_slice(&yuv_to_rgba(y1, u, v));
    }
    true
}

/// Writes the `NV12` to `RGBA` conversion into `out`, reusing its allocation. Returns `false`
/// (leaving `out` untouched) unless the width and height are even and the length matches
/// `width * height * 3 / 2`. Both pixels of each 2x2 block share one chroma.
pub fn rgba_from_nv12_into(src: &[u8], width: u32, height: u32, out: &mut Vec<u8>) -> bool {
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return false;
    }
    let Some(pixel_count) = frame_pixels(width, height) else {
        return false;
    };
    if src.len() as u64 != pixel_count + pixel_count / 2 {
        return false;
    }
    let Ok(pixels) = usize::try_from(pixel_count) else {
        return false;
    };
    let Ok(out_len) = usize::try_from(pixel_count * 4) else {
        return false;
    };
    let Ok(stride) = usize::try_from(width) else {
        return false;
    };
    let Ok(rows) = usize::try_from(height) else {
        return false;
    };
    out.resize(out_len, 0);
    for row in 0..rows {
        let chroma_row = row / 2;
        let luma_row = &src[row * stride..(row + 1) * stride];
        let out_row = &mut out[row * stride * 4..(row + 1) * stride * 4];
        for (column_pair, (luma_pair, dst)) in luma_row
            .chunks_exact(2)
            .zip(out_row.chunks_exact_mut(8))
            .enumerate()
        {
            let chroma = chroma_row * stride + column_pair * 2;
            let u = src[pixels + chroma];
            let v = src[pixels + chroma + 1];
            dst[..4].copy_from_slice(&yuv_to_rgba(luma_pair[0], u, v));
            dst[4..].copy_from_slice(&yuv_to_rgba(luma_pair[1], u, v));
        }
    }
    true
}

/// Writes the packed `BGR8` to `RGBA` reversal into `out`, reusing its allocation. Returns
/// `false` (leaving `out` untouched) unless the length matches `width * height * 3`.
pub fn rgba_from_bgr_into(src: &[u8], width: u32, height: u32, out: &mut Vec<u8>) -> bool {
    let Some(out_len) = checked_out_len(src, width, height, 3) else {
        return false;
    };
    out.resize(out_len, 0);
    for (px, dst) in src.chunks_exact(3).zip(out.chunks_exact_mut(4)) {
        dst[0] = px[2];
        dst[1] = px[1];
        dst[2] = px[0];
        dst[3] = 255;
    }
    true
}

/// Integer BT.601 studio-swing conversion (16-bit fixed point, opaque alpha).
#[inline]
fn yuv_to_rgba(y: u8, u: u8, v: u8) -> [u8; 4] {
    let cy = (i32::from(y) - 16) * 76_284;
    let cu = i32::from(u) - 128;
    let cv = i32::from(v) - 128;
    let r = ((cy + 104_597 * cv + 32_768) >> 16).clamp(0, 255) as u8;
    let g = ((cy - 25_624 * cu - 53_281 * cv + 32_768) >> 16).clamp(0, 255) as u8;
    let b = ((cy + 132_252 * cu + 32_768) >> 16).clamp(0, 255) as u8;
    [r, g, b, 255]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_becomes_rgba_with_opaque_alpha() {
        let out = rgba_from_rgb(&[1, 2, 3, 4, 5, 6], 2, 1).expect("a whole rgb buffer converts");
        assert_eq!(out, vec![1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn a_short_rgb_buffer_is_refused() {
        assert_eq!(rgba_from_rgb(&[1, 2, 3], 2, 1), None);
    }

    #[test]
    fn nv12_uses_full_width_chroma_stride_for_four_by_four() {
        // Two independent UV rows: red upper half, blue lower half.
        let input = [
            81, 81, 81, 81, 81, 81, 81, 81, 41, 41, 41, 41, 41, 41, 41, 41, 90, 240, 90, 240, 240,
            110, 240, 110,
        ];
        let out = rgba_from_nv12(&input, 4, 4).expect("valid NV12 frame");
        let expected = [
            254, 0, 0, 255, 254, 0, 0, 255, 254, 0, 0, 255, 254, 0, 0, 255, 254, 0, 0, 255, 254, 0,
            0, 255, 254, 0, 0, 255, 254, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
            0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
        ];
        assert_eq!(out, expected);
    }

    #[test]
    fn a_zero_sized_frame_is_refused_by_every_converter() {
        // Kills the removal of the `width == 0 || height == 0` guard in `frame_pixels`.
        assert_eq!(rgba_from_rgb(&[], 0, 0), None);
        assert_eq!(rgba_from_gray(&[], 0, 0), None);
        assert_eq!(rgba_from_yuyv(&[], 0, 0), None);
        assert_eq!(rgba_from_nv12(&[], 0, 0), None);
        assert_eq!(rgba_from_bgr(&[], 0, 0), None);
    }

    #[test]
    fn an_overlarge_frame_is_refused_without_panicking_in_every_converter() {
        // Kills the removal of `MAX_DIMENSION` or of the checked `u64` size arithmetic: the
        // `u32::MAX` product must be rejected before any `usize` conversion or allocation.
        assert_eq!(rgba_from_rgb(&[], u32::MAX, u32::MAX), None);
        assert_eq!(rgba_from_gray(&[], u32::MAX, u32::MAX), None);
        assert_eq!(rgba_from_yuyv(&[], u32::MAX, u32::MAX), None);
        assert_eq!(rgba_from_nv12(&[], u32::MAX, u32::MAX), None);
        assert_eq!(rgba_from_bgr(&[], u32::MAX, u32::MAX), None);
    }

    #[test]
    fn gray_expands_to_equal_channels_with_opaque_alpha() {
        let out = rgba_from_gray(&[7, 200], 2, 1).expect("a whole gray buffer converts");
        assert_eq!(out, vec![7, 7, 7, 255, 200, 200, 200, 255]);
        assert_eq!(rgba_from_gray(&[7], 2, 1), None);
    }

    #[test]
    fn yuyv_converts_two_pixels_per_four_bytes_with_neutral_chroma() {
        // The fixture is four bytes for a 2x1 image: Y=235 near white and Y=16 black, both with
        // U=V=128; 1.164 * (235 - 16) = 254.916 rounds to 255 and 1.164 * (16 - 16) = 0.
        let out = rgba_from_yuyv(&[235, 128, 16, 128], 2, 1).expect("a whole yuyv buffer converts");
        assert_eq!(out, vec![255, 255, 255, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn yuyv_converts_saturated_chroma_within_tolerance() {
        // Red pixel: Y=81, U=90, V=240 -> yf=65, uf=-38, vf=112.
        //   r = 1.164 * 65 + 1.596 * 112 = 75.66 + 178.752 = 254.412 -> 254
        //   g = 1.164 * 65 - 0.391 * (-38) - 0.813 * 112 = 75.66 + 14.858 - 91.056 = -0.538 -> 0
        //   b = 1.164 * 65 + 2.018 * (-38) = 75.66 - 76.684 = -1.024 -> 0
        // Blue pixel: Y=41, U=240, V=110 -> yf=25, uf=112, vf=-18.
        //   r = 1.164 * 25 + 1.596 * (-18) = 29.1 - 28.728 = 0.372 -> 0
        //   g = 1.164 * 25 - 0.391 * 112 - 0.813 * (-18) = 29.1 - 43.792 + 14.634 = -0.058 -> 0
        //   b = 1.164 * 25 + 2.018 * 112 = 29.1 + 226.016 = 255.116 -> 255
        // A 2x2 frame: the top row is two red pixels, the bottom row two blue pixels.
        let out = rgba_from_yuyv(&[81, 90, 81, 240, 41, 240, 41, 110], 2, 2)
            .expect("a whole yuyv buffer converts");
        // The floating-point BT.601 studio-swing matrix rounds saturated red to 254 and blue to 255.
        let expected = [254u8, 0, 0, 254, 0, 0, 0, 0, 255, 0, 0, 255];
        for (pixel, expected) in out.chunks_exact(4).zip(expected.chunks_exact(3).cycle()) {
            for (channel, expected) in pixel[..3].iter().zip(expected) {
                assert!(
                    i32::from(*channel).abs_diff(i32::from(*expected)) <= 2,
                    "channel {channel} deviates from {expected}"
                );
            }
            assert_eq!(pixel[3], 255);
        }
    }

    #[test]
    fn an_odd_or_short_yuyv_buffer_is_refused() {
        assert_eq!(rgba_from_yuyv(&[0; 8], 3, 1), None);
        assert_eq!(rgba_from_yuyv(&[0; 3], 2, 1), None);
    }

    #[test]
    fn nv12_shares_chroma_across_each_two_by_two_block() {
        // 2x2 frame: four Y bytes (white top row, black bottom row) plus one U and one V byte
        // for the single 2x2 chroma block; with U=V=128 the matrix reduces to 1.164 * (Y - 16).
        let out = rgba_from_nv12(&[235, 235, 16, 16, 128, 128], 2, 2)
            .expect("a whole nv12 buffer converts");
        assert_eq!(
            out,
            vec![255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 255, 0, 0, 0, 255,]
        );
        // Kills a mutation of the `pixels + pixels / 2` NV12 length check.
        assert_eq!(rgba_from_nv12(&[235; 5], 2, 2), None);
        // Kills the removal of the even-width or even-height NV12 requirement.
        assert_eq!(rgba_from_nv12(&[0; 6], 3, 2), None);
        assert_eq!(rgba_from_nv12(&[0; 6], 2, 3), None);
    }

    #[test]
    fn bgr_is_reversed_to_rgb_with_opaque_alpha() {
        let out = rgba_from_bgr(&[3, 2, 1, 6, 5, 4], 2, 1).expect("a whole bgr buffer converts");
        assert_eq!(out, vec![1, 2, 3, 255, 4, 5, 6, 255]);
        // Kills a mutation of the BGR length check.
        assert_eq!(rgba_from_bgr(&[3, 2, 1], 2, 1), None);
    }

    #[test]
    fn into_helpers_reuse_existing_buffer() {
        let mut out = vec![0xAAu8; 64];
        // Shrinks the oversized buffer and overwrites every byte.
        assert!(rgba_from_yuyv_into(&[235, 128, 16, 128], 2, 1, &mut out));
        assert_eq!(out, vec![255, 255, 255, 255, 0, 0, 0, 255]);
        // Grows the buffer and overwrites it completely, leaving no stale tail.
        assert!(rgba_from_yuyv_into(
            &[235, 128, 16, 128, 235, 128, 16, 128],
            4,
            1,
            &mut out
        ));
        assert_eq!(out.len(), 16);
        assert_eq!(
            out,
            vec![
                255, 255, 255, 255, 0, 0, 0, 255,
                255, 255, 255, 255, 0, 0, 0, 255,
            ]
        );
        // Shrinking again drops the trailing pixels instead of keeping stale bytes.
        assert!(rgba_from_yuyv_into(&[235, 128, 16, 128], 2, 1, &mut out));
        assert_eq!(out.len(), 8);
        assert_eq!(out, vec![255, 255, 255, 255, 0, 0, 0, 255]);
    }
}
