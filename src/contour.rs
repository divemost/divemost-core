//! Cut-contour extraction from PDF (ISO 19593 Processing Steps style).
//!
//! Honest scope: we detect a cut contour by a dedicated spot color space
//! name (default: CutContour / Cut / KissCut, case-insensitive) selected in
//! the content stream (`/Name cs ... scn`), then capture the path points
//! (m/l) until the path is stroked (S/s) or painted. We also report whether
//! an ISO 19593 /ProcessingSteps entry is present in the page dict (detection
//! only — full PS metadata parsing is out of scope).

use crate::error::{Error, Result};
use crate::pdf::{self, Document, Obj, Page};

/// Default spot names treated as cut contours.
pub const DEFAULT_CUT_NAMES: [&str; 3] = ["CutContour", "Cut", "KissCut"];

/// One closed/open polyline in PDF points.
#[derive(Debug, Clone, PartialEq)]
pub struct Contour {
    pub points: Vec<(f64, f64)>,
    pub closed: bool,
}

/// True when the page dict carries an ISO 19593 /ProcessingSteps entry.
pub fn has_processing_steps(page: &Page, doc: &Document) -> bool {
    let check = |o: &Obj| -> bool {
        matches!(o, Obj::Dict(d) if d.contains_key("ProcessingSteps"))
            || matches!(o, Obj::Array(a) if a.iter().any(|x| matches!(x, Obj::Dict(d) if d.contains_key("ProcessingSteps"))))
    };
    // check page dict via resources/extra keys we stored
    page.resources.values().any(|o| {
        if let Obj::Dict(d) = o {
            d.values().any(check)
        } else {
            false
        }
    }) || doc
        .objects
        .get(&(page.obj_num, 0))
        .map(|o| {
            matches!(o, Obj::Dict(d) if d.contains_key("ProcessingSteps"))
        })
        .unwrap_or(false)
}

/// Extract cut contours from a page's decoded content stream.
/// Tokenizes numbers/names/operators; tracks the active color space name and
/// collects m/l points while it is a cut name.
pub fn extract_cut_contours(content: &[u8], cut_names: &[&str]) -> Result<Vec<Contour>> {
    let text = String::from_utf8_lossy(content);
    let toks: Vec<&str> = text.split_whitespace().collect();
    let mut contours = Vec::new();
    let mut cs_name: Option<String> = None;
    let mut cur: Vec<(f64, f64)> = Vec::new();
    let mut nums: Vec<f64> = Vec::new();
    let mut saw_h = false;
    let is_cut = |n: &str| cut_names.iter().any(|c| n.eq_ignore_ascii_case(c));
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i];
        if let Some(name) = t.strip_prefix('/') {
            // could be a cs name if followed later by 'cs'
            if i + 1 < toks.len() && toks[i + 1] == "cs" {
                cs_name = Some(name.to_string());
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Ok(v) = t.parse::<f64>() {
            nums.push(v);
            i += 1;
            continue;
        }
        match t {
            "m" if nums.len() >= 2 => {
                cur.push((nums[nums.len() - 2], nums[nums.len() - 1]));
            }
            "l" if nums.len() >= 2 => {
                cur.push((nums[nums.len() - 2], nums[nums.len() - 1]));
            }
            "re" if nums.len() >= 4 => {
                let (x, y, w, h) = (nums[nums.len() - 4], nums[nums.len() - 3], nums[nums.len() - 2], nums[nums.len() - 1]);
                cur.push((x, y));
                cur.push((x + w, y));
                cur.push((x + w, y + h));
                cur.push((x, y + h));
            }
            "h" => {
                saw_h = true;
            }
            "S" | "s" | "f" | "F" | "B" | "b" => {
                if cs_name.as_deref().map(is_cut).unwrap_or(false) && cur.len() >= 2 {
                    contours.push(Contour {
                        points: std::mem::take(&mut cur),
                        closed: saw_h || matches!(t, "s" | "f" | "F" | "B" | "b"),
                    });
                } else {
                    cur.clear();
                }
                saw_h = false;
            }
            "n" => {
                cur.clear();
                saw_h = false;
            }
            _ => {}
        }
        if !matches!(t, "h") {
            saw_h = false;
        }
        nums.clear();
        i += 1;
    }
    Ok(contours)
}

/// Extract cut contours from a parsed PDF page (decodes its content lazily).
pub fn extract_from_page(page: &Page, doc: &Document) -> Result<Vec<Contour>> {
    let content = pdf::page_contents(&doc.objects, page)?;
    extract_cut_contours(&content, &DEFAULT_CUT_NAMES)
}

pub fn ensure_nonempty(c: &[Contour]) -> Result<()> {
    if c.is_empty() {
        return Err(Error::Render("no cut contours found".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_cut_path_and_ignores_normal_art() {
        let content = b"/CS0 cs 0 0 1 scn 10 10 m 90 10 l 90 90 l S\n/CutContour cs 1 scn 20 20 m 80 20 l 80 80 l 20 80 l h S\n";
        let cs = extract_cut_contours(content, &DEFAULT_CUT_NAMES).unwrap();
        assert_eq!(cs.len(), 1, "only the CutContour path");
        assert_eq!(cs[0].points.len(), 4);
        assert!(cs[0].closed);
        assert_eq!(cs[0].points[0], (20.0, 20.0));
    }

    #[test]
    fn synthetic_pdf_cut_path_end_to_end() {
        let content = b"/Cut cs 1 scn 0 0 m 100 0 l 100 50 l S";
        let bytes = pdf::tests::sample_pdf(content);
        let doc = pdf::parse_pdf(&bytes).unwrap();
        let page = &doc.pages[0];
        let cs = extract_from_page(page, &doc).unwrap();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].points, vec![(0.0, 0.0), (100.0, 0.0), (100.0, 50.0)]);
        assert!(!cs[0].closed);
    }
}
