//! SVG input: parses an SVG document with usvg and rasterizes it at a target
//! DPI with resvg/tiny-skia, producing the same RGB `Page` the raster pipeline
//! consumes. Pure Rust (MIT deps); no platform-specific code.
//!
//! SVG user units are defined at 96 DPI, so the render scale is `dpi / 96`.

use crate::error::{Error, Result};
use crate::input::Page;

/// SVG reference resolution: 1 user unit = 1/96 inch.
pub const SVG_DPI: f64 = 96.0;

/// Rasterize SVG bytes into an RGB page at `dpi`. Enforces `max_pixels`
/// (computed in u64) BEFORE allocating the pixmap. Panic-free on bad input.
pub fn rasterize_svg(bytes: &[u8], dpi: f64, max_pixels: u64) -> Result<Page> {
    let text = std::str::from_utf8(bytes).map_err(|e| Error::Decode(format!("SVG is not UTF-8: {e}")))?;
    let tree = usvg::Tree::from_str(text, &usvg::Options::default())
        .map_err(|e| Error::Decode(format!("SVG parse error: {e}")))?;
    let size = tree.size();
    if !(size.width() > 0.0 && size.height() > 0.0) || !size.width().is_finite() || !size.height().is_finite() {
        return Err(Error::Decode("SVG has no intrinsic size".into()));
    }
    let scale = (dpi / SVG_DPI) as f32;
    let w = (size.width() as f32 * scale).ceil().max(1.0) as u32;
    let h = (size.height() as f32 * scale).ceil().max(1.0) as u32;
    let npix = (w as u64)
        .checked_mul(h as u64)
        .ok_or_else(|| Error::Render("SVG pixel count overflow".into()))?;
    if npix > max_pixels {
        return Err(Error::Input(format!(
            "SVG too large: {npix} pixels > {max_pixels} limit"
        )));
    }
    let mut pixmap = tiny_skia::Pixmap::new(w, h)
        .ok_or_else(|| Error::Render("SVG pixmap allocation failed".into()))?;
    resvg::render(
        &tree,
        usvg::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    // tiny-skia pixels are premultiplied RGBA; convert to straight RGB.
    // Fully transparent background becomes white.
    let src = pixmap.data();
    let mut rgb = vec![255u8; (npix as usize) * 3];
    for i in 0..npix as usize {
        let a = src[i * 4 + 3];
        if a == 255 {
            rgb[i * 3] = src[i * 4];
            rgb[i * 3 + 1] = src[i * 4 + 1];
            rgb[i * 3 + 2] = src[i * 4 + 2];
        } else if a > 0 {
            let inv = 255u32 / a as u32;
            rgb[i * 3] = (src[i * 4] as u32 * inv).min(255) as u8;
            rgb[i * 3 + 1] = (src[i * 4 + 1] as u32 * inv).min(255) as u8;
            rgb[i * 3 + 2] = (src[i * 4 + 2] as u32 * inv).min(255) as u8;
        }
    }
    Ok(Page {
        width: w,
        height: h,
        rgb,
        dpi: Some((dpi as f32, dpi as f32)),
        icc_profile: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="96" height="48">
  <rect x="0" y="0" width="48" height="48" fill="#ff0000"/>
  <circle cx="72" cy="24" r="20" fill="#0000ff"/>
</svg>"##;

    #[test]
    fn svg_golden_raster_byte_stable_at_150dpi() {
        let p1 = rasterize_svg(SAMPLE.as_bytes(), 150.0, 1 << 24).unwrap();
        let p2 = rasterize_svg(SAMPLE.as_bytes(), 150.0, 1 << 24).unwrap();
        assert_eq!(p1.rgb, p2.rgb, "byte-stable across runs");
        // 96x48 user units at 150 dpi -> 150x75 px
        assert_eq!((p1.width, p1.height), (150, 75));
        // left half is the red rect
        let px = |x: u32, y: u32| {
            let i = ((y * p1.width + x) * 3) as usize;
            (p1.rgb[i], p1.rgb[i + 1], p1.rgb[i + 2])
        };
        assert_eq!(px(10, 10), (255, 0, 0));
        // right side near circle center is blue
        let c = px(112, 37);
        assert!(c.2 > 200 && c.0 < 60, "circle is blue: {c:?}");
        // corner outside both shapes is white (transparent -> white)
        assert_eq!(px(149, 0), (255, 255, 255));
    }

    #[test]
    fn svg_rejects_garbage_without_panic() {
        let r = std::panic::catch_unwind(|| rasterize_svg(b"<svg><unclosed", 150.0, 1 << 20));
        assert!(r.is_ok());
        assert!(r.unwrap().is_err());
        assert!(rasterize_svg(b"not utf8 \xff\xfe", 150.0, 1 << 20).is_err());
    }

    #[test]
    fn svg_enforces_pixel_cap() {
        let big = r##"<svg xmlns="http://www.w3.org/2000/svg" width="10000" height="10000"/>"##;
        let err = rasterize_svg(big.as_bytes(), 600.0, 1000).unwrap_err();
        assert!(matches!(err, Error::Input(_)));
    }
}
