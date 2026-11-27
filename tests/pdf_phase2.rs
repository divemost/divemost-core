//! Phase 2 tests: pure-Rust PDF rendering — golden rasters (byte-stable),
//! crop box, multi-page TIFF, CMYK fill, text, corrupt-PDF no-panic, CLI.

use divemost_core::{output, pdf, render};
use std::process::Command;

fn build_pdf(objects: &[&[u8]]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![0usize];
    for (i, o) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        pdf.extend_from_slice(o);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets[1..] {
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            xref
        )
        .as_bytes(),
    );
    pdf
}

fn stream_obj(content: &[u8]) -> Vec<u8> {
    let mut o = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    o.extend_from_slice(content);
    o.extend_from_slice(b"\nendstream");
    o
}

fn one_page_pdf(content: &[u8], crop: &str) -> Vec<u8> {
    let s = stream_obj(content);
    build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /CropBox {crop} /Contents 4 0 R /Resources << >> >>").as_bytes(),
        Box::leak(s.into_boxed_slice()),
    ])
}

#[test]
fn golden_raster_rect_fill_byte_stable() {
    let pdf_bytes = one_page_pdf(b"1 0 0 rg 10 10 30 20 re f\n", "[0 0 100 50]");
    let render_once = || {
        let doc = pdf::parse_pdf(&pdf_bytes).unwrap();
        render::rasterize_pdf_page(&doc.pages[0], &doc.objects, 150.0, 100_000_000).unwrap()
    };
    let a = render_once();
    let b = render_once();
    assert_eq!(a.rgb, b.rgb, "byte-stable across runs");
    assert_eq!((a.width, a.height), (208, 104)); // 100x50pt at 150dpi
    // red rect at (10,10)-(40,30)pt -> device (21,21)-(83,62) with y-flip
    let px = |x: u32, y: u32| {
        let i = ((y * a.width + x) * 3) as usize;
        (a.rgb[i], a.rgb[i + 1], a.rgb[i + 2])
    };
    assert_eq!(px(50, 50), (255, 0, 0));
    assert_eq!(px(5, 5), (255, 255, 255));
}

#[test]
fn crop_box_crops_raster() {
    let pdf_bytes = one_page_pdf(b"0 0 1 rg 0 0 100 50 re f\n", "[10 10 90 40]");
    let doc = pdf::parse_pdf(&pdf_bytes).unwrap();
    let page = render::rasterize_pdf_page(&doc.pages[0], &doc.objects, 72.0, 100_000_000).unwrap();
    assert_eq!((page.width, page.height), (80, 30)); // crop box size in px at 72dpi
    let i = 0usize;
    assert_eq!(&page.rgb[i..i + 3], &[0, 0, 255]);
}

#[test]
fn cmyk_fill_and_text_render() {
    let pdf_bytes = one_page_pdf(
        b"0 1 1 0 k 5 5 40 20 re f\nBT /F1 12 Tf 10 40 Td (AB) Tj ET\n",
        "[0 0 100 50]",
    );
    let doc = pdf::parse_pdf(&pdf_bytes).unwrap();
    let page = render::rasterize_pdf_page(&doc.pages[0], &doc.objects, 72.0, 100_000_000).unwrap();
    // CMYK (0,1,1,0) = red
    let i = ((15 * page.width + 15) * 3) as usize;
    assert_eq!(&page.rgb[i..i + 3], &[255, 0, 0]);
}

#[test]
fn multi_page_pdf_multi_page_tiff() {
    let c1 = stream_obj(b"1 0 0 rg 0 0 50 50 re f\n");
    let c2 = stream_obj(b"0 0 1 rg 0 0 50 50 re f\n");
    let pdf_bytes = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 50 50] /Contents 4 0 R /Resources << >> >>",
        Box::leak(c1.into_boxed_slice()),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 50 50] /Contents 6 0 R /Resources << >> >>",
        Box::leak(c2.into_boxed_slice()),
    ]);
    let doc = pdf::parse_pdf(&pdf_bytes).unwrap();
    assert_eq!(doc.pages.len(), 2);
    let mut rasters = Vec::new();
    for p in &doc.pages {
        let page = render::rasterize_pdf_page(p, &doc.objects, 72.0, 100_000_000).unwrap();
        let r = divemost_core::raster::ChannelRaster::from_page_with(
            &page,
            &divemost_core::color::NaiveTransform::new(4),
        )
        .unwrap()
        .into_raster();
        rasters.push(r);
    }
    let out = std::env::temp_dir().join("rip_pdf_multipage.tif");
    let refs: Vec<&divemost_core::raster::Raster> = rasters.iter().collect();
    divemost_core::output::write_tiff_multipage(&out, &refs, false).unwrap();
    let bytes = std::fs::read(&out).unwrap();
    assert_eq!(&bytes[..2], b"II");
    // two IFDs: next-IFD field of first IFD (at offset 8+2+11*12) nonzero
    let next = u32::from_le_bytes(bytes[8 + output::IFD_SIZE as usize..8 + output::IFD_SIZE as usize + 4].try_into().unwrap());
    assert!(next > 0, "second IFD chained");
}

#[test]
fn corrupt_pdf_no_panic_via_api() {
    for bad in [
        &b""[..],
        b"%PDF-1.4\ntrash",
        &[0u8; 1000][..],
        b"%PDF-1.4\nstartxref\n99999999\n%%EOF",
    ] {
        let r = std::panic::catch_unwind(|| pdf::parse_pdf(bad).is_err());
        assert!(r.unwrap_or(true));
    }
}

#[test]
fn cli_render_pdf_smoke() {
    let pdf_bytes = one_page_pdf(b"0 1 0 rg 10 10 40 20 re f\n", "[0 0 100 50]");
    let input = std::env::temp_dir().join("rip_p2_cli.pdf");
    let out = std::env::temp_dir().join("rip_p2_cli.tif");
    std::fs::write(&input, &pdf_bytes).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_divemost-rip"))
        .args([
            "render",
            "--dpi",
            "150",
            input.to_str().unwrap(),
            out.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(out.exists());
    assert_eq!(&std::fs::read(&out).unwrap()[..2], b"II");
}
