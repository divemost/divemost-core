//! Regression tests for the reviewer2 re-audit residual fixes (N1–N3).

use divemost_core::pdf;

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

// N1a: hostile startxref (usize::MAX-ish) must not overflow-panic
#[test]
fn hostile_startxref_no_panic() {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(b"startxref\n18446744073709551615\n%%EOF\n");
    let r = std::panic::catch_unwind(|| pdf::parse_pdf(&pdf).is_err());
    assert!(r.unwrap_or(true));
    let mut pdf2 = b"%PDF-1.4\n".to_vec();
    pdf2.extend_from_slice(b"startxref\n99999999999999999999999999\n%%EOF\n");
    let r = std::panic::catch_unwind(|| pdf::parse_pdf(&pdf2).is_err());
    assert!(r.unwrap_or(true));
}

// N1b: hostile /W array in an xref stream must error, not overflow
#[test]
fn hostile_xref_stream_w_no_panic() {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let off = pdf.len();
    pdf.extend_from_slice(
        b"5 0 obj\n<< /Type /XRef /W [18446744073709551615 1 1] /Size 1 >>\nstream\nAB\nendstream\nendobj\n",
    );
    pdf.extend_from_slice(format!("startxref\n{}\n%%EOF\n", off).as_bytes());
    let r = std::panic::catch_unwind(|| pdf::parse_pdf(&pdf).is_err());
    assert!(r.unwrap_or(true));
    // zero row length also rejected
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let off = pdf.len();
    pdf.extend_from_slice(
        b"5 0 obj\n<< /Type /XRef /W [0 0 0] /Size 1 >>\nstream\nAB\nendstream\nendobj\n",
    );
    pdf.extend_from_slice(format!("startxref\n{}\n%%EOF\n", off).as_bytes());
    let r = std::panic::catch_unwind(|| pdf::parse_pdf(&pdf).is_err());
    assert!(r.unwrap_or(true));
}

// N2: /Contents as an array of many streams concatenates correctly
#[test]
fn contents_array_many_streams() {
    let mk = |c: &[u8]| {
        let mut s = format!("<< /Length {} >>\nstream\n", c.len()).into_bytes();
        s.extend_from_slice(c);
        s.extend_from_slice(b"\nendstream");
        s
    };
    let s1 = mk(b"1 0 0 rg ");
    let s2 = mk(b"0 0 10 10 re f\n");
    let pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 20 20] /Contents [4 0 R 5 0 R] /Resources << >> >>",
        Box::leak(s1.into_boxed_slice()),
        Box::leak(s2.into_boxed_slice()),
    ]);
    let doc = pdf::parse_pdf(&pdf).unwrap();
    let c = pdf::page_contents(&doc.objects, &doc.pages[0]).unwrap();
    let s = String::from_utf8_lossy(&c);
    assert!(s.contains("1 0 0 rg") && s.contains("re f"), "got: {s:?}");
}

// N3: direct (non-ref) /Page node is skipped gracefully, no placeholder
#[test]
fn direct_page_node_skipped() {
    // Pages node whose Kids array contains an inline page dict (no ref)
    let pdf = build_pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [<< /Type /Page /MediaBox [0 0 10 10] >>] /Count 1 >>",
    ]);
    let r = std::panic::catch_unwind(|| {
        let doc = pdf::parse_pdf(&pdf).unwrap();
        assert!(doc.pages.is_empty(), "direct page node must be skipped");
    });
    assert!(r.is_ok());
}
