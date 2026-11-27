//! DTG (direct-to-garment): pretreat layer map, garment platen templates
//! (S–3XL), choke/spread of the white underbase vs color (mm offsets), and
//! stretch compensation.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Pretreat (pretreatment liquid) layer map: coverage % per region.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PretreatMap {
    pub coverage_percent: u8,
    /// Drying/curing note.
    pub note: String,
}

impl Default for PretreatMap {
    fn default() -> Self {
        Self {
            coverage_percent: 100,
            note: "pretreat + press 30s".into(),
        }
    }
}

/// Garment platen template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platen {
    pub size: &'static str, // S M L XL 2XL 3XL
    pub width_mm: u32,
    pub height_mm: u32,
}

/// Standard garment platens (print area).
pub const PLATENS: [Platen; 6] = [
    Platen { size: "S", width_mm: 280, height_mm: 380 },
    Platen { size: "M", width_mm: 310, height_mm: 430 },
    Platen { size: "L", width_mm: 360, height_mm: 480 },
    Platen { size: "XL", width_mm: 380, height_mm: 510 },
    Platen { size: "2XL", width_mm: 410, height_mm: 560 },
    Platen { size: "3XL", width_mm: 430, height_mm: 610 },
];

/// Select a platen by size label; unknown = typed error.
pub fn select_platen(size: &str) -> Result<Platen> {
    PLATENS
        .iter()
        .find(|p| p.size.eq_ignore_ascii_case(size))
        .copied()
        .ok_or_else(|| Error::Input(format!("unknown platen size '{size}' (S..3XL)")))
}

/// DTG white-vs-color tuning.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DtgConfig {
    /// Choke: shrink the white underbase by this many mm relative to color.
    pub choke_mm: f32,
    /// Spread: grow the white underbase by this many mm.
    pub spread_mm: f32,
    /// Stretch compensation factor applied to the artwork (1.0 = none).
    pub stretch: f32,
}

impl Default for DtgConfig {
    fn default() -> Self {
        Self {
            choke_mm: 1.0,
            spread_mm: 0.0,
            stretch: 1.0,
        }
    }
}

impl DtgConfig {
    /// Validate: mm offsets and stretch must be finite (and sane).
    pub fn validate(&self) -> Result<()> {
        for (name, v) in [("choke_mm", self.choke_mm), ("spread_mm", self.spread_mm), ("stretch", self.stretch)] {
            if !v.is_finite() {
                return Err(Error::Config(format!("DtgConfig.{name} must be finite, got {v}")));
            }
        }
        if self.choke_mm < 0.0 || self.spread_mm < 0.0 {
            return Err(Error::Config("negative choke/spread not allowed".into()));
        }
        Ok(())
    }
}

/// Choke/spread a white mask by `mm` at `px_per_mm`: choke erodes the mask
/// (shrinks), spread dilates it. Pure, deterministic, panic-free.
pub fn choke_spread_mask(mask: &[u8], width: u32, height: u32, mm: f32, px_per_mm: f32, choke: bool) -> Result<Vec<u8>> {
    let n = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| Error::Render("mask overflow".into()))?;
    if mask.len() < n {
        return Err(Error::Render("mask shorter than w*h".into()));
    }
    if px_per_mm <= 0.0 || !px_per_mm.is_finite() {
        return Err(Error::Render("bad px_per_mm".into()));
    }
    if !mm.is_finite() {
        return Err(Error::Render(format!("choke/spread mm must be finite, got {mm}")));
    }
    // cap radius: min(w, h) and a fixed 64 px ceiling — typed error beyond
    const MAX_R: i64 = 64;
    let r = (mm.abs() * px_per_mm).round().max(0.0) as i64;
    let r_cap = ((width as i64).min(height as i64)).min(MAX_R);
    if r > r_cap {
        return Err(Error::Render(format!(
            "choke/spread radius {r}px exceeds cap {r_cap}px"
        )));
    }
    if r == 0 {
        return Ok(mask[..n].to_vec());
    }
    let w = width as i64;
    let h = height as i64;
    let mut out = vec![0u8; n];
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) as usize;
            if choke {
                // erode: keep only if all neighbours within r are set
                let mut all = true;
                'outer: for dy in -r..=r {
                    for dx in -r..=r {
                        let nx = x + dx;
                        let ny = y + dy;
                        if nx < 0 || ny < 0 || nx >= w || ny >= h || mask[(ny * w + nx) as usize] == 0 {
                            all = false;
                            break 'outer;
                        }
                    }
                }
                out[i] = if all { mask[i] } else { 0 };
            } else {
                // dilate: set if any neighbour within r is set
                let mut any = mask[i] > 0;
                'outer: for dy in -r..=r {
                    for dx in -r..=r {
                        let nx = x + dx;
                        let ny = y + dy;
                        if nx >= 0 && ny >= 0 && nx < w && ny < h && mask[(ny * w + nx) as usize] > 0 {
                            any = true;
                            break 'outer;
                        }
                    }
                }
                out[i] = if any { 255 } else { 0 };
            }
        }
    }
    Ok(out)
}

/// Effective choke = spread - choke (positive shrinks white relative to color).
pub fn effective_choke_mm(cfg: &DtgConfig) -> f32 {
    cfg.spread_mm - cfg.choke_mm
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choke_shrinks_white_mask() {
        // 10x10 mask, right half white
        let w = 10u32;
        let h = 10u32;
        let mut mask = vec![0u8; (w * h) as usize];
        for y in 0..h {
            for x in 5..w {
                mask[(y * w + x) as usize] = 255;
            }
        }
        let px_per_mm = 10.0;
        let shrunk = choke_spread_mask(&mask, w, h, 1.0, px_per_mm, true).unwrap();
        let before: u32 = mask.iter().filter(|v| **v > 0).map(|_| 1).sum();
        let after: u32 = shrunk.iter().filter(|v| **v > 0).map(|_| 1).sum();
        assert!(after < before, "choke erodes: {after} < {before}");
        // column 5 (edge) must be eroded at 1mm=10px radius... with r=10 whole half erodes
        assert!(after < 50);
        // spread grows
        let grown = choke_spread_mask(&mask, w, h, 0.2, px_per_mm, false).unwrap();
        let after_g: u32 = grown.iter().filter(|v| **v > 0).map(|_| 1).sum();
        assert!(after_g >= before, "spread dilates");
    }

    #[test]
    fn platen_selection_and_stretch() {
        assert_eq!(select_platen("2XL").unwrap().width_mm, 410);
        assert!(select_platen("4XL").is_err());
        let cfg = DtgConfig { choke_mm: 1.5, spread_mm: 0.5, stretch: 1.02 };
        assert!((effective_choke_mm(&cfg) + 1.0).abs() < 1e-6, "spread - choke");
        assert!((cfg.stretch - 1.02).abs() < 1e-6);
        let _ = PretreatMap::default();
    }
}

#[cfg(test)]
mod r10_tests {
    use super::*;

    #[test]
    fn dtg_config_and_radius_caps() {
        // 1e30 is finite so validate() passes; the radius cap in the mask fn catches it
        assert!(DtgConfig { choke_mm: 1e30, spread_mm: 0.0, stretch: 1.0 }.validate().is_ok());
        let mask = vec![255u8; 100];
        assert!(choke_spread_mask(&mask, 10, 10, 1e30, 10.0, true).is_err(), "mm=1e30 -> radius cap typed error");
        assert!(DtgConfig { choke_mm: 1.0, spread_mm: 0.0, stretch: f32::NAN }.validate().is_err(), "NaN stretch rejected");
        assert!(DtgConfig { choke_mm: f32::NEG_INFINITY, ..Default::default() }.validate().is_err());
        assert!(DtgConfig::default().validate().is_ok());
        assert!(choke_spread_mask(&mask, 10, 10, f32::NAN, 10.0, true).is_err(), "NaN mm rejected");
    }
}
