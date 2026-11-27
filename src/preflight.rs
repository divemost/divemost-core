//! PDF/X-style preflight validation: output-intent ICC present, page boxes
//! sane, fonts embedded (flagged), image resolution vs target dpi,
//! transparency present (warning). `hrip validate in.pdf` prints a report.

use std::path::Path;

use serde::Serialize;

use crate::error::{Error, Result};
use crate::pdf::{self, Document, Obj, Page};

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub severity: &'static str, // "error" | "warning"
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub file_ok: bool,
    pub checks: Vec<Check>,
}

impl Report {
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into())
    }
    pub fn to_text(&self) -> String {
        let mut s = format!("preflight: {}\n", if self.file_ok { "PASS" } else { "FAIL" });
        for c in &self.checks {
            s.push_str(&format!("[{}] {} {}: {}\n", c.severity.to_uppercase(), c.name, if c.ok { "ok" } else { "FAIL" }, c.detail));
        }
        s
    }
}

fn page_has_output_intent(doc: &Document, page: &Page) -> bool {
    // OutputIntents live on the catalog (/OutputIntents array with /DestOutputProfile)
    if let Some(Obj::Dict(root)) = doc.objects.get(&(doc.root, 0)) {
        if let Some(Obj::Array(intents)) = root.get("OutputIntents") {
            for it in intents {
                // resolve indirect refs before inspecting
                let resolved = match it {
                    Obj::Ref(n, g) => doc.objects.get(&(*n, *g)).cloned().unwrap_or(Obj::Null),
                    other => other.clone(),
                };
                if let Obj::Dict(d) = resolved {
                    if let Some(Obj::Ref(..)) = d.get("DestOutputProfile") {
                        return true;
                    }
                }
            }
        }
    }
    // also accept a page-level /OutputIntents
    doc.objects.get(&(page.obj_num, 0)).map(|o| {
        matches!(o, Obj::Dict(d) if d.contains_key("OutputIntents"))
    }).unwrap_or(false)
}

fn boxes_sane(page: &Page) -> Result<String> {
    let mb = page.media_box;
    let cb = page.crop_box;
    if mb[2] <= mb[0] || mb[3] <= mb[1] {
        return Err(Error::Decode("degenerate MediaBox".into()));
    }
    if cb[2] <= cb[0] || cb[3] <= cb[1] {
        return Err(Error::Decode("degenerate CropBox".into()));
    }
    Ok(format!("MediaBox {:.0}x{:.0}pt CropBox {:.0}x{:.0}pt", mb[2] - mb[0], mb[3] - mb[1], cb[2] - cb[0], cb[3] - cb[1]))
}

/// Scan page resources for fonts and images; returns (fonts_unembedded, min_image_dpi, has_transparency).
fn scan_resources(_doc: &Document, page: &Page, _target_dpi: u32) -> (Vec<String>, Option<f32>, bool) {
    let mut unembedded = Vec::new();
    let mut min_dpi: Option<f32> = None;
    let mut has_trans = false;
    let mut scan_dict = |d: &std::collections::HashMap<String, Obj>| {
        for (k, v) in d {
            match (k.as_str(), v) {
                ("Font", Obj::Dict(fd)) => {
                    for (fk, fv) in fd {
                        if let Obj::Dict(f) = fv {
                            let base = f.get("BaseFont").and_then(|b| match b { Obj::Name(n) => Some(n.clone()), _ => None }).unwrap_or_else(|| fk.clone());
                            let embedded = f.get("FontDescriptor").map(|d| matches!(d, Obj::Dict(dd) if dd.keys().any(|x| x.starts_with("FontFile")))).unwrap_or(false)
                                || f.keys().any(|x| x.starts_with("FontFile"));
                            if !embedded {
                                unembedded.push(base);
                            }
                        }
                    }
                }
                ("XObject", Obj::Dict(xd)) => {
                    for xv in xd.values() {
                        if let Obj::Dict(x) = xv {
                            if x.get("Subtype").and_then(|s| match s { Obj::Name(n) => Some(n.as_str()), _ => None }) == Some("Image") {
                                if let (Some(Obj::Num(w)), Some(Obj::Num(h))) = (x.get("Width"), x.get("Height")) {
                                    // image pixel size vs page points: assume full-page placement
                                    let pts = page.crop_box;
                                    let pw = pts[2] - pts[0];
                                    let ph = pts[3] - pts[1];
                                    let dpi = (w * 72.0 / pw).min(h * 72.0 / ph) as f32;
                                    min_dpi = Some(min_dpi.map_or(dpi, |m: f32| m.min(dpi)));
                                }
                                if x.contains_key("SMask") {
                                    has_trans = true;
                                }
                            }
                            if x.get("Subtype").and_then(|s| match s { Obj::Name(n) => Some(n.as_str()), _ => None }) == Some("Form") {
                                if let Some(Obj::Dict(g)) = x.get("Group") {
                                    if g.contains_key("S") {
                                        has_trans = true;
                                    }
                                }
                            }
                        }
                    }
                }
                ("ExtGState", Obj::Dict(ed)) => {
                    for ev in ed.values() {
                        if let Obj::Dict(e) = ev {
                            if e.contains_key("SMask") || e.contains_key("BM") {
                                has_trans = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    };
    // resources may be inline dict or ref
    match page.resources.get("Resources") {
        Some(o) => {
            if let Obj::Dict(d) = o {
                scan_dict(d);
            }
        }
        None => {
            // resources stored flat on the page dict
            scan_dict(&page.resources);
        }
    }
    (unembedded, min_dpi, has_trans)
}

/// Run preflight on a parsed PDF. `target_dpi` used for image-resolution check.
pub fn validate(doc: &Document, target_dpi: u32) -> Report {
    let mut checks = Vec::new();
    let oi = doc.pages.first().map(|p| page_has_output_intent(doc, p)).unwrap_or(false);
    checks.push(Check {
        name: "output_intent_icc",
        ok: oi,
        severity: "error",
        detail: if oi { "DestOutputProfile present".into() } else { "no /OutputIntents DestOutputProfile in catalog".into() },
    });
    if let Some(p) = doc.pages.first() {
        match boxes_sane(p) {
            Ok(d) => checks.push(Check { name: "page_boxes", ok: true, severity: "error", detail: d }),
            Err(e) => checks.push(Check { name: "page_boxes", ok: false, severity: "error", detail: e.to_string() }),
        }
        let (unembedded, min_dpi, has_trans) = scan_resources(doc, p, target_dpi);
        checks.push(Check {
            name: "fonts_embedded",
            ok: unembedded.is_empty(),
            severity: "error",
            detail: if unembedded.is_empty() { "all fonts embedded".into() } else { format!("not embedded: {}", unembedded.join(", ")) },
        });
        let dpi_ok = min_dpi.is_none_or(|d| d >= target_dpi as f32 * 0.5);
        checks.push(Check {
            name: "image_resolution",
            ok: dpi_ok,
            severity: "warning",
            detail: match min_dpi {
                Some(d) => format!("min image dpi {d:.0} vs target {target_dpi}"),
                None => "no images".into(),
            },
        });
        checks.push(Check {
            name: "transparency",
            ok: true,
            severity: "warning",
            detail: if has_trans { "transparency present (flattened by RIP)".into() } else { "none".into() },
        });
    }
    let file_ok = checks.iter().all(|c| c.ok || c.severity == "warning");
    Report { file_ok, checks }
}

/// Validate a PDF file from disk.
pub fn validate_file(path: &Path, target_dpi: u32) -> Result<Report> {
    let bytes = std::fs::read(path)?;
    let doc = pdf::parse_pdf(&bytes)?;
    Ok(validate(&doc, target_dpi))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn good_pdf_fails_only_on_missing_output_intent() {
        let bytes = pdf::tests::sample_pdf(b"0 0 1 rg 10 10 80 30 re f");
        let doc = pdf::parse_pdf(&bytes).unwrap();
        let r = validate(&doc, 300);
        let oi = r.checks.iter().find(|c| c.name == "output_intent_icc").unwrap();
        assert!(!oi.ok, "sample PDF has no output intent -> error");
        assert!(!r.file_ok);
        let boxes = r.checks.iter().find(|c| c.name == "page_boxes").unwrap();
        assert!(boxes.ok);
        // text report renders
        assert!(r.to_text().contains("preflight: FAIL"));
        assert!(r.to_json().contains("output_intent_icc"));
    }

    #[test]
    fn pdf_with_output_intent_passes() {
        // build a PDF whose catalog has /OutputIntents with a DestOutputProfile ref
        let objects: Vec<&[u8]> = vec![
            b"<< /Type /Catalog /Pages 2 0 R /OutputIntents [5 0 R] >>",
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /CropBox [0 0 100 50] /Contents 4 0 R /Resources << >> >>",
            b"<< /Length 8 >>\nstream\n0 0 1 rg\nendstream",
            b"<< /Type /OutputIntent /DestOutputProfile 6 0 R >>",
            b"<< /Length 4 >>\nstream\nICCB\nendstream",
        ];
        let bytes = pdf::tests::build_pdf(&objects);
        let doc = pdf::parse_pdf(&bytes).unwrap();
        let r = validate(&doc, 150);
        let oi = r.checks.iter().find(|c| c.name == "output_intent_icc").unwrap();
        assert!(oi.ok, "output intent detected");
        assert!(r.file_ok, "warnings don't fail: {}", r.to_text());
    }
}
