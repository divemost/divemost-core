//! Rotary (cylindrical) printing: object templates, circumference->Y mapping
//! with stitch overlap, wrap-around artwork, multi-pass rotation angles.
//! Used by render/printstream for cylindrical jobs (bottles, tumblers).

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// A rotary object template.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RotaryTemplate {
    pub name: String,
    /// Object diameter in mm.
    pub diameter_mm: f64,
    /// Printable length along the axis in mm.
    pub length_mm: f64,
    /// Taper: diameter difference end-to-end in mm (0 = straight).
    pub taper_mm: f64,
    /// Stitch overlap in mm (artwork wraps past 360° by this much).
    pub stitch_overlap_mm: f64,
}

impl Default for RotaryTemplate {
    fn default() -> Self {
        Self {
            name: "tumbler".into(),
            diameter_mm: 80.0,
            length_mm: 150.0,
            taper_mm: 0.0,
            stitch_overlap_mm: 2.0,
        }
    }
}

impl RotaryTemplate {
    /// Circumference = pi * d — the wrap-around length in mm.
    pub fn circumference_mm(&self) -> f64 {
        PI * self.diameter_mm
    }

    /// Map an axial position (mm along the object) to a print Y in mm,
    /// accounting for taper (diameter shrinks linearly along the length).
    pub fn y_to_angle(&self, y_mm: f64) -> f64 {
        let d = self.diameter_mm - self.taper_mm * (y_mm / self.length_mm.max(1e-9)).clamp(0.0, 1.0);
        // angle in degrees around the cylinder: arc length = r * theta
        (y_mm / (PI * d)) * 360.0
    }

    /// Wrap-around: artwork X in mm maps modulo circumference + stitch overlap.
    pub fn wrap_x(&self, x_mm: f64) -> f64 {
        let c = self.circumference_mm() + self.stitch_overlap_mm;
        x_mm.rem_euclid(c)
    }

    /// Multi-pass rotation: pass k rotates the object by k * step degrees so
    /// passes interleave (step = 360 / passes).
    pub fn pass_angle(&self, pass_index: u32, passes: u32) -> f64 {
        let p = passes.max(1) as f64;
        360.0 * (pass_index as f64 % p) / p
    }

    /// Validate the template: all dims finite, taper >= 0 and smaller than
    /// the diameter (so the far end stays positive), stitch overlap >= 0.
    pub fn validate(&self) -> Result<()> {
        if !(self.diameter_mm > 0.0 && self.diameter_mm.is_finite()) {
            return Err(Error::Render("rotary: bad diameter".into()));
        }
        if !(self.length_mm > 0.0 && self.length_mm.is_finite()) {
            return Err(Error::Render("rotary: bad length".into()));
        }
        if !self.taper_mm.is_finite() || self.taper_mm < 0.0 {
            return Err(Error::Render(format!("rotary: bad taper {}", self.taper_mm)));
        }
        if self.diameter_mm - self.taper_mm <= 0.0 {
            return Err(Error::Render("rotary: taper >= diameter (far end <= 0)".into()));
        }
        if !self.stitch_overlap_mm.is_finite() || self.stitch_overlap_mm < 0.0 {
            return Err(Error::Render(format!("rotary: bad stitch overlap {}", self.stitch_overlap_mm)));
        }
        Ok(())
    }
}

/// Select a template by name from a list; unknown = typed error.
pub fn select_template<'a>(templates: &'a [RotaryTemplate], name: &str) -> Result<&'a RotaryTemplate> {
    templates
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| Error::Input(format!("unknown rotary template '{name}'")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circumference_and_mapping_golden() {
        let t = RotaryTemplate { diameter_mm: 80.0, length_mm: 150.0, taper_mm: 0.0, stitch_overlap_mm: 2.0, name: "t".into() };
        let c = t.circumference_mm();
        assert!((c - PI * 80.0).abs() < 1e-9);
        // half circumference -> 180 degrees
        let a = t.y_to_angle(c / 2.0);
        assert!((a - 180.0).abs() < 1e-6, "half wrap = 180deg: {a}");
        // wrap-around with 2mm stitch: period = circumference + overlap
        let p = c + t.stitch_overlap_mm;
        assert!((t.wrap_x(p + 3.0) - 3.0).abs() < 1e-9, "wraps past circumference+overlap");
        assert!((t.wrap_x(-1.0) - (p - 1.0)).abs() < 1e-9, "negative wraps euclidean");
        // multi-pass angles interleave
        assert_eq!(t.pass_angle(0, 4), 0.0);
        assert_eq!(t.pass_angle(1, 4), 90.0);
        assert_eq!(t.pass_angle(3, 4), 270.0);
        // taper changes angle density
        let tap = RotaryTemplate { taper_mm: 20.0, ..t.clone() };
        assert!(tap.y_to_angle(150.0) > t.y_to_angle(150.0), "tapered end has smaller diameter -> more degrees");
    }

    #[test]
    fn template_selection_and_validation() {
        let ts = vec![RotaryTemplate { name: "bottle".into(), diameter_mm: 60.0, length_mm: 200.0, ..Default::default() }];
        assert_eq!(select_template(&ts, "BOTTLE").unwrap().diameter_mm, 60.0);
        assert!(select_template(&ts, "mug").is_err());
        assert!(RotaryTemplate { diameter_mm: -1.0, ..Default::default() }.validate().is_err());
    }
}

#[cfg(test)]
mod r10_tests {
    use super::*;

    #[test]
    fn validate_rejects_bad_taper_and_overlap() {
        assert!(RotaryTemplate { taper_mm: f64::NAN, ..Default::default() }.validate().is_err(), "NaN taper");
        assert!(RotaryTemplate { taper_mm: -1.0, ..Default::default() }.validate().is_err(), "negative taper");
        assert!(RotaryTemplate { diameter_mm: 80.0, taper_mm: 80.0, ..Default::default() }.validate().is_err(), "taper >= diameter");
        assert!(RotaryTemplate { stitch_overlap_mm: -0.5, ..Default::default() }.validate().is_err(), "negative overlap");
        assert!(RotaryTemplate { stitch_overlap_mm: f64::INFINITY, ..Default::default() }.validate().is_err());
        assert!(RotaryTemplate::default().validate().is_ok());
    }
}
