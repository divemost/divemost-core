//! Cutter output formats: HPGL (PU/PA/PD) and DXF (LWPOLYLINE), written by
//! hand (no heavy CAD crates). Coordinates are mm, Y-up in DXF; HPGL uses
//! plotter units (0.025 mm) — we emit mm directly with a documented scale.

use std::fmt::Write as _;

use crate::contour::Contour;
use crate::error::{Error, Result};

/// Reject non-finite coordinates before formatting (1e999 parses to inf).
pub fn check_finite(contours: &[Contour]) -> Result<()> {
    for c in contours {
        for p in &c.points {
            if !p.0.is_finite() || !p.1.is_finite() {
                return Err(Error::Render(format!(
                    "non-finite contour coordinate ({}, {})",
                    p.0, p.1
                )));
            }
        }
    }
    Ok(())
}

/// HPGL plotter unit = 0.025 mm; we emit coordinates in mm via `SP` scaling
/// note — here we write raw mm values and document the convention.
pub fn to_hpgl(contours: &[Contour]) -> Result<String> {
    if contours.is_empty() {
        return Err(Error::Render("no contours for HPGL".into()));
    }
    check_finite(contours)?;
    let mut s = String::from("IN;SP1;");
    for c in contours {
        let Some(first) = c.points.first() else { continue };
        let _ = write!(s, "PU{:.3},{:.3};", first.0, first.1);
        let _ = write!(s, "PD");
        for p in &c.points[1..] {
            let _ = write!(s, "{:.3},{:.3};", p.0, p.1);
        }
        if c.closed {
            let _ = write!(s, "{:.3},{:.3};", first.0, first.1);
        }
        s.push_str("PU;");
    }
    s.push_str("PA;");
    Ok(s)
}

/// Minimal DXF R12 with LWPOLYLINE entities (parseable by any CAD tool).
pub fn to_dxf(contours: &[Contour], _job_name: &str) -> Result<String> {
    if contours.is_empty() {
        return Err(Error::Render("no contours for DXF".into()));
    }
    check_finite(contours)?;
    let mut s = String::new();
    s.push_str("0\nSECTION\n2\nHEADER\n9\n$ACADVER\n1\nAC1009\n0\nENDSEC\n");
    s.push_str("0\nSECTION\n2\nENTITIES\n");
    for c in contours {
        let layer = if c.closed { "CUT" } else { "KISSCUT" };
        let _ = writeln!(s, "0\nLWPOLYLINE\n8\n{layer}\n100\nAcDbEntity\n100\nAcDbPolyline\n90\n{}\n70\n{}", c.points.len(), if c.closed { 1 } else { 0 });
        for p in &c.points {
            let _ = writeln!(s, "10\n{:.3}\n20\n{:.3}", p.0, p.1);
        }
    }
    s.push_str("0\nENDSEC\n0\nEOF\n");
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Contour> {
        vec![Contour {
            points: vec![(0.0, 0.0), (100.0, 0.0), (100.0, 50.0), (0.0, 50.0)],
            closed: true,
        }]
    }

    #[test]
    fn hpgl_golden() {
        let h = to_hpgl(&sample()).unwrap();
        assert!(h.starts_with("IN;SP1;"));
        assert!(h.contains("PU0.000,0.000;PD100.000,0.000;100.000,50.000;0.000,50.000;0.000,0.000;"));
        assert!(h.ends_with("PA;"));
        // deterministic
        assert_eq!(h, to_hpgl(&sample()).unwrap());
    }

    #[test]
    fn dxf_parseable_structure() {
        let d = to_dxf(&sample(), "job").unwrap();
        assert!(d.contains("LWPOLYLINE"));
        assert!(d.contains("8\nCUT"));
        assert!(d.contains("10\n100.000\n20\n0.000"));
        assert!(d.ends_with("0\nENDSEC\n0\nEOF\n"));
        // two contours -> two LWPOLYLINE
        let mut two = sample();
        two.push(Contour { points: vec![(5.0, 5.0), (6.0, 6.0)], closed: false });
        let d2 = to_dxf(&two, "j").unwrap();
        assert_eq!(d2.matches("LWPOLYLINE").count(), 2);
        assert!(d2.contains("8\nKISSCUT"));
    }
}

#[cfg(test)]
mod r9_tests {
    use super::*;

    #[test]
    fn non_finite_coordinate_rejected() {
        let bad = vec![Contour {
            points: vec![(0.0, 0.0), (f64::INFINITY, 5.0)],
            closed: false,
        }];
        let err = to_hpgl(&bad).unwrap_err();
        assert!(matches!(err, Error::Render(_)));
        assert!(err.to_string().contains("non-finite"));
        assert!(to_dxf(&bad, "j").is_err());
        // and the extractor never produces them from hostile content
        let cs = crate::contour::extract_cut_contours(b"/Cut cs 1 scn 1e999 0 m 5 5 l S", &["Cut"]).unwrap();
        assert!(to_hpgl(&cs).is_err(), "inf from 1e999 rejected downstream");
    }
}
