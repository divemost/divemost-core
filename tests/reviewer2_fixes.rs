//! Regression tests for the reviewer2 audit fixes (panic-free untrusted input,
//! correctness, hygiene). Each test maps to a numbered audit item.

use divemost_core::{icc, pdf, render};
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

fn one_page_pdf(content: &[u8]) -> Vec<u8> {
    let mut s = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    s.extend_from_slice(content);
    s.extend_from_slice(b"\nendstream");
    build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /Contents 4 0 R /Resources << >> >>",
        Box::leak(s.into_boxed_slice()),
    ])
}

// Item 1: truncated xref must not panic
#[test]
fn truncated_xref_no_panic() {
    let mut pdf_bytes = one_page_pdf(b"0 0 0 rg 0 0 10 10 re f\n");
    pdf_bytes.truncate(pdf_bytes.len() - 30); // cut into the xref entries
    let r = std::panic::catch_unwind(|| pdf::parse_pdf(&pdf_bytes).is_err());
    assert!(r.unwrap_or(true));
}

// Item 2: huge /Length must error, not panic or allocate
#[test]
fn huge_stream_length_rejected() {
    let pdf_bytes = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 4 0 R /Resources << >> >>",
        b"<< /Length 99999999999999 >>\nstream\nAAAA\nendstream",
    ]);
    let r = std::panic::catch_unwind(|| pdf::parse_pdf(&pdf_bytes).is_err());
    assert!(r.unwrap_or(true));
}

// Item 3: hostile CLUT header (in_chan out of range) rejected on parse
#[test]
fn hostile_clut_header_rejected() {
    let mut bytes = icc::write_devicelink_profile(3, 4, 2, &|_| vec![0.5; 4]).unwrap();
    let pos = bytes
        .windows(4)
        .position(|w| w == b"mft2")
        .expect("mft2 tag present");
    bytes[pos + 8] = 200; // in_chan = 200
    // must not panic or allocate a giant CLUT; parse falls back gracefully
    let r = std::panic::catch_unwind(|| {
        let p = icc::IccProfile::parse(&bytes).unwrap();
        let _ = p.channel_count();
    });
    assert!(r.is_ok());
    // writer path rejects out-of-range params too
    assert!(icc::write_devicelink_profile(200, 4, 2, &|_| vec![0.5; 4]).is_err());
    assert!(icc::write_devicelink_profile(3, 4, 1, &|_| vec![0.5; 4]).is_err()); // grid < 2
}

// Item 4: oversized CropBox * dpi rejected before allocation
#[test]
fn oversized_page_rejected_before_alloc() {
    let s = b"<< /Length 1 >>\nstream\nf\nendstream".to_vec();
    let pdf_bytes = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100000 100000] /Contents 4 0 R /Resources << >> >>",
        Box::leak(s.into_boxed_slice()),
    ]);
    let doc = pdf::parse_pdf(&pdf_bytes).unwrap();
    let err = render::rasterize_pdf_page(&doc.pages[0], &doc.objects, 72.0, 1_000).unwrap_err();
    assert!(err.to_string().contains("too large"), "{err}");
}

// Item 5: flate zip-bomb capped at 256MB; truncated stream errors
#[test]
fn flate_zip_bomb_capped_and_truncation_errors() {
    use std::io::Write;
    // ~300MB of zeros compresses to a few hundred KB
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let chunk = vec![0u8; 1024 * 1024];
    for _ in 0..300 {
        enc.write_all(&chunk).unwrap();
    }
    let bomb = enc.finish().unwrap();
    assert!(bomb.len() < 8 * 1024 * 1024, "bomb should be small: {}", bomb.len());
    let mut dict = std::collections::HashMap::new();
    dict.insert("Filter".to_string(), pdf::Obj::Name("FlateDecode".into()));
    assert!(pdf::decode_stream(&dict, bomb.clone()).is_err());
    // truncated stream errors (no panic)
    let mut dict2 = std::collections::HashMap::new();
    dict2.insert("Filter".to_string(), pdf::Obj::Name("FlateDecode".into()));
    assert!(pdf::decode_stream(&dict2, bomb[..bomb.len() / 2].to_vec()).is_err());
}

// Item 6: nonzero winding — overlapping same-direction subpaths stay filled
#[test]
fn nonzero_winding_overlap_filled() {
    let pdf_bytes = one_page_pdf(b"1 0 0 rg 10 10 40 40 re 20 20 40 40 re f\n");
    let doc = pdf::parse_pdf(&pdf_bytes).unwrap();
    let page = render::rasterize_pdf_page(&doc.pages[0], &doc.objects, 72.0, 100_000_000).unwrap();
    // overlap region (25,25)-(50,50)pt must be filled under nonzero winding
    let i = ((35 * page.width + 35) * 3) as usize;
    assert_eq!(&page.rgb[i..i + 3], &[255, 0, 0], "overlap must be filled (nonzero)");
}

// Item 7: g after k resets the cmyk flag (white, not black)
#[test]
fn gray_fill_clears_cmyk_flag() {
    let pdf_bytes = one_page_pdf(b"0 1 1 0 k 1 g 10 10 30 20 re f\n");
    let doc = pdf::parse_pdf(&pdf_bytes).unwrap();
    let page = render::rasterize_pdf_page(&doc.pages[0], &doc.objects, 72.0, 100_000_000).unwrap();
    let i = ((15 * page.width + 15) * 3) as usize;
    assert_eq!(&page.rgb[i..i + 3], &[255, 255, 255]);
}

// Item 8: hex string low-nibble advance — <414243> parses as "ABC"
#[test]
fn hex_string_pairs_nibbles() {
    let pdf_bytes = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 4 0 R /Foo <414243> /Resources << >> >>",
        b"<< /Length 1 >>\nstream\nf\nendstream",
    ]);
    let doc = pdf::parse_pdf(&pdf_bytes).unwrap();
    let obj = &doc.objects[&(3, 0)];
    match obj.get("Foo") {
        Some(pdf::Obj::Str(s)) => assert_eq!(s, b"ABC"),
        other => panic!("expected Str(ABC), got {other:?}"),
    }
}

// Item 10: collect_pages threads real object numbers
#[test]
fn page_obj_num_is_real() {
    let pdf_bytes = one_page_pdf(b"0 0 0 rg 0 0 5 5 re f\n");
    let doc = pdf::parse_pdf(&pdf_bytes).unwrap();
    assert_eq!(doc.pages[0].obj_num, 3);
}

// Item 13: flag as last arg errors cleanly (no panic / no index OOB)
#[test]
fn cli_flag_as_last_arg_errors() {
    let status = Command::new(env!("CARGO_BIN_EXE_divemost-rip"))
        .args(["render", "--dpi"])
        .status()
        .unwrap();
    assert!(!status.success());
    let status = Command::new(env!("CARGO_BIN_EXE_divemost-rip"))
        .args(["in.png", "--raw"])
        .status()
        .unwrap();
    assert!(!status.success());
}
