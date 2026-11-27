//! Input decoding: turns raster files (JPEG / PNG / TIFF), SVG (via resvg)
//! and PDF (incl. PDF-based .ai) into RGB pages, extracting the embedded ICC
//! profile where the format carries one. Legacy PostScript AI and EPS/PS are
//! explicit typed errors (planned stage).
//!
//! Hard limits (file size, pixel count) are enforced BEFORE decoding so a
//! hostile file cannot exhaust memory in the decoder.

use std::path::Path;

use image::ImageDecoder;

use crate::error::{Error, Result};

/// DPI used when rasterizing PDF/SVG pages in `load_page` (CLI render uses its own).
pub const ASSUMED_PDF_DPI: f64 = 150.0;

/// True if the bytes carry a `%PDF` header within the first 1024 bytes.
/// Per the Adobe spec the PDF header must appear within the first 1024
/// bytes; modern (CS and later) `.ai` files are PDF-based and match this.
pub fn is_pdf_bytes(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(1024)];
    head.windows(4).any(|w| w == b"%PDF")
}

/// Shared loader for PDF and PDF-based AI: parse and rasterize page 1.
fn load_pdf_first_page(bytes: &[u8], max_file_bytes: u64, max_pixels: u64) -> Result<Page> {
    if bytes.len() as u64 > max_file_bytes {
        return Err(Error::Input("file too large".into()));
    }
    let doc = crate::pdf::parse_pdf(bytes)?;
    let page = doc
        .pages
        .first()
        .ok_or_else(|| Error::Decode("PDF has no pages".into()))?;
    let rendered =
        crate::render::rasterize_pdf_page(page, &doc.objects, ASSUMED_PDF_DPI, max_pixels)?;
    let pixels = rendered.width as u64 * rendered.height as u64;
    if pixels > max_pixels {
        return Err(Error::Input(format!(
            "image too large: {pixels} pixels > {max_pixels} limit"
        )));
    }
    Ok(rendered)
}

/// A decoded page image in RGB.
#[derive(Debug, Clone)]
pub struct Page {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    /// Resolution in DPI if the file declares it.
    pub dpi: Option<(f32, f32)>,
    /// Embedded ICC profile bytes, if the file carried one
    /// (PNG iCCP / JPEG APP2 ICC_PROFILE, surfaced by the image crate).
    pub icc_profile: Option<Vec<u8>>,
}

/// Decode with explicit safety limits. Checks file size and, after reading
/// the header, the pixel count, before any bulk decode happens.
pub fn load_page_with_limits(
    path: &Path,
    max_file_bytes: u64,
    max_pixels: u64,
) -> Result<Page> {
    let meta = std::fs::metadata(path)?;
    let size = meta.len();
    if size > max_file_bytes {
        return Err(Error::Input(format!(
            "file too large: {size} bytes > {max_file_bytes} limit"
        )));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => {
            let bytes = std::fs::read(path)?;
            load_pdf_first_page(&bytes, max_file_bytes, max_pixels)
        }
        // Modern Adobe Illustrator files (CS+) are PDF-based: the header is
        // %PDF within the first 1024 bytes. Route those to the PDF engine.
        "ai" => {
            let bytes = std::fs::read(path)?;
            if bytes.len() as u64 > max_file_bytes {
                return Err(Error::Input("file too large".into()));
            }
            if is_pdf_bytes(&bytes) {
                load_pdf_first_page(&bytes, max_file_bytes, max_pixels)
            } else {
                Err(Error::Input(
                    "legacy (PostScript-based) .ai file: the EPS/PS subset is a planned stage, not yet supported"
                        .into(),
                ))
            }
        }
        "eps" | "ps" => Err(Error::Input(
            "EPS/PostScript input is a planned stage, not yet supported".into(),
        )),
        "svg" => {
            let bytes = std::fs::read(path)?;
            if bytes.len() as u64 > max_file_bytes {
                return Err(Error::Input("file too large".into()));
            }
            crate::svg::rasterize_svg(&bytes, ASSUMED_PDF_DPI, max_pixels)
        }
        "jpg" | "jpeg" | "png" | "tif" | "tiff" => {
            let file = std::fs::File::open(path)?;
            let reader = image::ImageReader::new(std::io::BufReader::new(file))
                .with_guessed_format()
                .map_err(|e| Error::Decode(e.to_string()))?;
            let mut decoder = reader.into_decoder().map_err(|e| Error::Decode(e.to_string()))?;
            let (w, h) = decoder.dimensions();
            let pixels = w as u64 * h as u64;
            if pixels > max_pixels {
                return Err(Error::Input(format!(
                    "image too large: {pixels} pixels > {max_pixels} limit"
                )));
            }
            let icc_profile = decoder.icc_profile().ok().flatten();
            let img = image::DynamicImage::from_decoder(decoder)
                .map_err(|e| Error::Decode(e.to_string()))?;
            let rgb = img.to_rgb8();
            let (width, height) = rgb.dimensions();
            Ok(Page {
                width,
                height,
                rgb: rgb.into_raw(),
                dpi: png_phys_dpi(path).map(|(x, y)| (x as f32, y as f32)),
                icc_profile,
            })
        }
        other => Err(Error::Input(format!("unsupported input format: {other}"))),
    }
}

/// Decode with unlimited (but still panic-free) limits. Kept for compatibility.
pub fn load_page(path: &Path) -> anyhow::Result<Page> {
    Ok(load_page_with_limits(path, u64::MAX, u64::MAX)?)
}

/// Parse the PNG pHYs chunk (pixels per meter) into DPI. Best-effort only;
/// returns None for non-PNG files or missing/invalid chunks. Never panics.
fn png_phys_dpi(path: &Path) -> Option<(u32, u32)> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut pos = 8;
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().ok()?) as usize;
        let tag = &bytes[pos + 4..pos + 8];
        if tag == b"pHYs" && pos + 8 + len <= bytes.len() && len >= 9 {
            let x = u32::from_be_bytes(bytes[pos + 8..pos + 12].try_into().ok()?);
            let y = u32::from_be_bytes(bytes[pos + 12..pos + 16].try_into().ok()?);
            let unit = bytes[pos + 16];
            if unit == 1 {
                // meters -> inches
                return Some(((x as f64 * 0.0254) as u32, (y as f64 * 0.0254) as u32));
            }
            return None;
        }
        pos += 12 + len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_png(path: &std::path::Path) {
        image::RgbImage::from_fn(4, 3, |x, y| image::Rgb([x as u8, y as u8, 7]))
            .save(path)
            .unwrap();
    }

    #[test]
    fn rejects_unknown_extensions() {
        assert!(load_page(Path::new("x.bmp")).is_err());
        assert!(load_page(Path::new("x.eps")).is_err());
        assert!(load_page(Path::new("x.ps")).is_err());
    }

    #[test]
    fn eps_ps_are_typed_errors() {
        let dir = std::env::temp_dir();
        let eps = dir.join("rip_in_test.eps");
        std::fs::write(&eps, b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 10 10\n").unwrap();
        let err = load_page_with_limits(&eps, u64::MAX, u64::MAX).unwrap_err();
        assert!(matches!(err, Error::Input(_)));
        assert!(err.to_string().contains("EPS/PostScript"));
    }

    #[test]
    fn legacy_ai_errors_cleanly() {
        let dir = std::env::temp_dir();
        let ai = dir.join("rip_in_legacy.ai");
        std::fs::write(&ai, b"%!PS-Adobe-3.0\n%%Creator: Adobe Illustrator legacy\n").unwrap();
        let err = load_page_with_limits(&ai, u64::MAX, u64::MAX).unwrap_err();
        assert!(matches!(err, Error::Input(_)));
        assert!(err.to_string().contains("PostScript-based"));
        assert!(!is_pdf_bytes(b"%!PS-Adobe-3.0\n"));
    }

    #[test]
    fn pdf_based_ai_routes_to_pdf_engine() {
        // Build a minimal one-page PDF via the shared test helper in pdf.rs.
        let pdf_bytes = crate::pdf::tests::sample_pdf(b"0 0 1 rg 10 10 80 30 re f");
        assert!(is_pdf_bytes(&pdf_bytes));
        let dir = std::env::temp_dir();
        let ai = dir.join("rip_in_pdf.ai");
        std::fs::write(&ai, &pdf_bytes).unwrap();
        let page = load_page(&ai).unwrap();
        assert!(page.width > 0 && page.height > 0);
        assert_eq!(page.rgb.len(), (page.width * page.height * 3) as usize);
    }

    #[test]
    fn svg_extension_loads_via_resvg() {
        let dir = std::env::temp_dir();
        let svg = dir.join("rip_in_test.svg");
        std::fs::write(
            &svg,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="96" height="48"><rect width="96" height="48" fill="#00ff00"/></svg>"##,
        )
        .unwrap();
        let page = load_page(&svg).unwrap();
        assert_eq!((page.width, page.height), (150, 75)); // ASSUMED_PDF_DPI = 150
        assert_eq!(&page.rgb[0..3], &[0, 255, 0]);
    }

    #[test]
    fn loads_png_page() {
        let path = std::env::temp_dir().join("rip_input_test.png");
        write_png(&path);
        let page = load_page(&path).unwrap();
        assert_eq!((page.width, page.height), (4, 3));
        assert_eq!(page.rgb.len(), 4 * 3 * 3);
        assert!(page.icc_profile.is_none()); // our test PNG has no iCCP
    }

    #[test]
    fn enforces_file_size_limit_before_decode() {
        let path = std::env::temp_dir().join("rip_input_big.png");
        write_png(&path);
        let err = load_page_with_limits(&path, 10, u64::MAX).unwrap_err();
        assert!(matches!(err, Error::Input(_)));
    }

    #[test]
    fn enforces_pixel_limit_before_decode() {
        let path = std::env::temp_dir().join("rip_input_px.png");
        write_png(&path);
        let err = load_page_with_limits(&path, u64::MAX, 5).unwrap_err();
        assert!(matches!(err, Error::Input(_)));
    }

    #[test]
    fn corrupt_input_does_not_panic() {
        let path = std::env::temp_dir().join("rip_input_corrupt.png");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\nGARBAGEGARBAGE").unwrap();
        let res = std::panic::catch_unwind(|| load_page_with_limits(&path, u64::MAX, u64::MAX));
        assert!(res.is_ok());
        assert!(res.unwrap().is_err());
        let path2 = std::env::temp_dir().join("rip_input_corrupt2.png");
        std::fs::write(&path2, b"not an image at all").unwrap();
        assert!(load_page_with_limits(&path2, u64::MAX, u64::MAX).is_err());
    }
}
