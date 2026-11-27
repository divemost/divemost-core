//! End-to-end pipeline test: PNG -> decode -> CMYK raster -> screen -> PNG.

use divemost_core::{color::ColorProfile, ffi, input, raster::Raster, screen};
use std::path::PathBuf;

fn sample_png() -> PathBuf {
    let path = std::env::temp_dir().join("rip_pipeline_sample.png");
    let img = image::RgbImage::from_fn(8, 8, |x, y| {
        image::Rgb([(x * 32) as u8, (y * 32) as u8, 128])
    });
    img.save(&path).unwrap();
    path
}

#[test]
fn full_pipeline_cmyk_screened() {
    let page = input::load_page(&sample_png()).unwrap();
    assert_eq!((page.width, page.height), (8, 8));

    let raster = Raster::from_page(&page, ColorProfile::Cmyk).unwrap();
    assert_eq!(raster.planes.len(), 4);

    let screened = screen::halftone_raster(&raster);
    for plane in &screened.planes {
        assert!(plane.data.iter().all(|&v| v == 0 || v == 255));
    }

    let rgb = screened.to_rgb8();
    assert_eq!(rgb.len(), 8 * 8 * 3);
}

#[test]
fn c_api_reports_version_and_dimensions() {
    let version = ffi::version_string();
    assert!(!version.is_empty());

    let path = sample_png();
    let c_path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    let mut w = 0u32;
    let mut h = 0u32;
    let mut planes = 0u32;
    let rc = unsafe { ffi::divemost_rip_process(c_path.as_ptr(), true, &mut w, &mut h, &mut planes) };
    assert_eq!(rc, 0);
    assert_eq!((w, h), (8, 8));
    assert_eq!(planes, 4);
}
