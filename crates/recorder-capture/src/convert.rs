//! Pixel format conversion to packed RGBA8.

/// Byte order of a source pixel (memory order, first byte first).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // not every layout is used on every platform
pub(crate) enum PixelLayout {
    Rgba,
    Rgbx,
    Bgra,
    Bgrx,
    Argb,
    Xrgb,
    Abgr,
    Xbgr,
    Rgb,
    Bgr,
}

impl PixelLayout {
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            PixelLayout::Rgb | PixelLayout::Bgr => 3,
            _ => 4,
        }
    }

    /// (r, g, b, alpha) byte offsets within a pixel; alpha None = opaque.
    fn offsets(self) -> (usize, usize, usize, Option<usize>) {
        match self {
            PixelLayout::Rgba => (0, 1, 2, Some(3)),
            PixelLayout::Rgbx => (0, 1, 2, None),
            PixelLayout::Bgra => (2, 1, 0, Some(3)),
            PixelLayout::Bgrx => (2, 1, 0, None),
            PixelLayout::Argb => (1, 2, 3, Some(0)),
            PixelLayout::Xrgb => (1, 2, 3, None),
            PixelLayout::Abgr => (3, 2, 1, Some(0)),
            PixelLayout::Xbgr => (3, 2, 1, None),
            PixelLayout::Rgb => (0, 1, 2, None),
            PixelLayout::Bgr => (2, 1, 0, None),
        }
    }
}

/// Convert a (possibly row-padded) image to tightly packed RGBA8.
///
/// `stride` is the number of bytes per source row; 0 means tightly packed.
/// Returns None if `src` is too small for the given geometry.
pub(crate) fn to_rgba(
    src: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    layout: PixelLayout,
) -> Option<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    let bpp = layout.bytes_per_pixel();
    let row_bytes = w * bpp;
    let stride = if stride == 0 { row_bytes } else { stride };
    if stride < row_bytes || h == 0 || w == 0 {
        return None;
    }
    let needed = stride * (h - 1) + row_bytes;
    if src.len() < needed {
        return None;
    }
    let mut out = vec![0u8; w * h * 4];
    if layout == PixelLayout::Rgba {
        for y in 0..h {
            out[y * w * 4..(y + 1) * w * 4]
                .copy_from_slice(&src[y * stride..y * stride + row_bytes]);
        }
        return Some(out);
    }
    let (r, g, b, a) = layout.offsets();
    for y in 0..h {
        let row = &src[y * stride..y * stride + row_bytes];
        let dst = &mut out[y * w * 4..(y + 1) * w * 4];
        for (px, d) in row.chunks_exact(bpp).zip(dst.as_chunks_mut::<4>().0) {
            d[0] = px[r];
            d[1] = px[g];
            d[2] = px[b];
            d[3] = a.map_or(255, |i| px[i]);
        }
    }
    Some(out)
}

/// Alpha-blend a premultiplied ARGB32 (native-endian u32, as X11/XFixes
/// cursors are delivered) image onto an RGBA buffer at (x, y).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn blend_argb_premul(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src: &[u32],
    src_w: u32,
    src_h: u32,
    x: i32,
    y: i32,
) {
    for sy in 0..src_h as i32 {
        let dy = y + sy;
        if dy < 0 || dy >= dst_h as i32 {
            continue;
        }
        for sx in 0..src_w as i32 {
            let dx = x + sx;
            if dx < 0 || dx >= dst_w as i32 {
                continue;
            }
            let Some(&p) = src.get((sy as u32 * src_w + sx as u32) as usize) else {
                continue;
            };
            let a = (p >> 24) & 0xff;
            if a == 0 {
                continue;
            }
            let (r, g, b) = ((p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff);
            let i = ((dy as u32 * dst_w + dx as u32) * 4) as usize;
            let inv = 255 - a;
            dst[i] = (r + (dst[i] as u32 * inv) / 255).min(255) as u8;
            dst[i + 1] = (g + (dst[i + 1] as u32 * inv) / 255).min(255) as u8;
            dst[i + 2] = (b + (dst[i + 2] as u32 * inv) / 255).min(255) as u8;
            dst[i + 3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgrx_to_rgba() {
        let src = [10, 20, 30, 0, 40, 50, 60, 99];
        let out = to_rgba(&src, 2, 1, 0, PixelLayout::Bgrx).unwrap();
        assert_eq!(out, vec![30, 20, 10, 255, 60, 50, 40, 255]);
    }

    #[test]
    fn bgra_keeps_alpha() {
        let out = to_rgba(&[1, 2, 3, 4], 1, 1, 0, PixelLayout::Bgra).unwrap();
        assert_eq!(out, vec![3, 2, 1, 4]);
    }

    #[test]
    fn xrgb_and_abgr() {
        assert_eq!(
            to_rgba(&[9, 1, 2, 3], 1, 1, 0, PixelLayout::Xrgb).unwrap(),
            vec![1, 2, 3, 255]
        );
        assert_eq!(
            to_rgba(&[7, 3, 2, 1], 1, 1, 0, PixelLayout::Abgr).unwrap(),
            vec![1, 2, 3, 7]
        );
    }

    #[test]
    fn rgb24_with_stride() {
        // 1x2 image, 3 bytes per pixel, rows padded to 4 bytes.
        let src = [1, 2, 3, 0xEE, 4, 5, 6, 0xEE];
        let out = to_rgba(&src, 1, 2, 4, PixelLayout::Rgb).unwrap();
        assert_eq!(out, vec![1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn rgba_stride_copy() {
        let src = [1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0];
        let out = to_rgba(&src, 1, 2, 8, PixelLayout::Rgba).unwrap();
        assert_eq!(out, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn too_small_input_rejected() {
        assert!(to_rgba(&[0; 7], 2, 1, 0, PixelLayout::Bgrx).is_none());
        assert!(to_rgba(&[0; 8], 2, 1, 4, PixelLayout::Bgrx).is_none());
    }

    #[test]
    fn cursor_blend() {
        let mut dst = vec![0u8; 2 * 2 * 4];
        // Opaque red pixel and a transparent pixel.
        let cursor = [0xFFFF0000u32, 0x00000000];
        blend_argb_premul(&mut dst, 2, 2, &cursor, 2, 1, 1, 1);
        assert_eq!(&dst[12..16], &[255, 0, 0, 255]);
        assert_eq!(&dst[0..4], &[0, 0, 0, 0]);
    }
}
