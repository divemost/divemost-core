//! Ordered functional ink layers: Primer, WhiteUnder, process (CMYK…),
//! WhiteOver, Varnish/spots. A `LayerStack` is serialized in the printer env
//! JSON and applied in the render pipeline — each layer maps to plane(s) in
//! the output raster, in stack order. White underbase/overbase masks are
//! derived from CMYK coverage; primer is the first jettable layer.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::raster::{Plane, Raster};

/// Layer kinds in canonical order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LayerKind {
    Primer,
    WhiteUnder,
    Process,
    WhiteOver,
    Varnish,
    Spot(String),
}

impl LayerKind {
    pub fn plane_name(&self) -> String {
        match self {
            LayerKind::Primer => "PRIMER".into(),
            LayerKind::WhiteUnder => "WHITE_UNDER".into(),
            LayerKind::Process => "PROCESS".into(), // expanded to C M Y K …
            LayerKind::WhiteOver => "WHITE_OVER".into(),
            LayerKind::Varnish => "VARNISH".into(),
            LayerKind::Spot(n) => n.to_uppercase(),
        }
    }
    /// Canonical sort rank (Primer first … Varnish last).
    pub fn rank(&self) -> u8 {
        match self {
            LayerKind::Primer => 0,
            LayerKind::WhiteUnder => 1,
            LayerKind::Process => 2,
            LayerKind::WhiteOver => 3,
            LayerKind::Spot(_) => 4,
            LayerKind::Varnish => 5,
        }
    }
}

/// One layer definition (serialized in printer env JSON).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerDef {
    pub kind: LayerKind,
    pub enabled: bool,
    /// Ink density 0..=100 %.
    pub density: u8,
    /// Multi-pass build-up count (varnish/white).
    pub passes: u8,
    /// Gloss (true) vs matte (false) cure for varnish/UV layers.
    pub gloss: bool,
}

impl Default for LayerDef {
    fn default() -> Self {
        Self {
            kind: LayerKind::Process,
            enabled: true,
            density: 100,
            passes: 1,
            gloss: true,
        }
    }
}

/// Ordered stack of layers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LayerStack {
    pub layers: Vec<LayerDef>,
}

impl LayerStack {
    pub fn standard_cmyk() -> Self {
        LayerStack {
            layers: vec![
                LayerDef { kind: LayerKind::Process, ..Default::default() },
            ],
        }
    }
    pub fn uv_white_varnish() -> Self {
        LayerStack {
            layers: vec![
                LayerDef { kind: LayerKind::WhiteUnder, ..Default::default() },
                LayerDef { kind: LayerKind::Process, ..Default::default() },
                LayerDef { kind: LayerKind::WhiteOver, ..Default::default() },
                LayerDef { kind: LayerKind::Varnish, passes: 2, gloss: true, ..Default::default() },
            ],
        }
    }
    /// Enabled layers in stack order.
    pub fn enabled(&self) -> Vec<&LayerDef> {
        self.layers.iter().filter(|l| l.enabled).collect()
    }

    /// Validate a stack loaded from env JSON: layer count <= 16, passes <= 8,
    /// at most one Process layer. Typed errors.
    pub fn validate(&self) -> Result<()> {
        if self.layers.len() > 16 {
            return Err(Error::Config(format!(
                "layer stack has {} layers > 16 cap",
                self.layers.len()
            )));
        }
        let mut process = 0;
        for l in &self.layers {
            if l.passes > 8 {
                return Err(Error::Config(format!(
                    "layer {:?} passes {} > 8 cap",
                    l.kind, l.passes
                )));
            }
            if l.kind == LayerKind::Process {
                process += 1;
            }
        }
        if process > 1 {
            return Err(Error::Config("multiple Process layers not allowed".into()));
        }
        Ok(())
    }
}

/// White underbase/overbase control.
#[derive(Debug, Clone, Copy)]
pub struct WhiteConfig {
    /// Coverage threshold 0..=255: pixels with CMYK sum >= threshold get white.
    pub threshold: u8,
    /// White density 0..=100 %.
    pub density: u8,
    /// Overbase (white over the whole image, blocking out) vs underbase (mask only).
    pub overbase: bool,
    /// Highlight-white second pass (extra white where coverage is low).
    pub highlight_pass: bool,
}

impl Default for WhiteConfig {
    fn default() -> Self {
        Self {
            threshold: 1,
            density: 100,
            overbase: false,
            highlight_pass: false,
        }
    }
}

/// Derive a white mask from CMYK coverage: mask = density% where
/// sum(C,M,Y,K) >= threshold, else 0 (or full white when overbase).
pub fn white_mask(planes: &[&[u8]], cfg: &WhiteConfig) -> Vec<u8> {
    let n = planes.first().map(|p| p.len()).unwrap_or(0);
    let mut mask = vec![0u8; n];
    let dens = cfg.density.min(100) as u32 * 255 / 100;
    for (i, m) in mask.iter_mut().enumerate() {
        let sum: u32 = planes.iter().take(4).map(|p| p.get(i).copied().unwrap_or(0) as u32).sum();
        if cfg.overbase || sum >= cfg.threshold as u32 {
            *m = dens as u8;
        }
    }
    mask
}

/// Apply the layer stack to a raster: returns a new raster whose planes are
/// ordered per the stack (primer first, white under, process planes in
/// original order, white over, spots, varnish). Disabled layers are dropped.
/// Multi-pass varnish/white layers are expanded into N planes with increasing
/// coverage (build-up approximation).
pub fn apply_stack(raster: &Raster, stack: &LayerStack, white: &WhiteConfig) -> Result<Raster> {
    let npix = (raster.width as usize)
        .checked_mul(raster.height as usize)
        .ok_or_else(|| Error::Render("pixel overflow".into()))?;
    let mut out: Vec<Plane> = Vec::new();
    for l in stack.enabled() {
        match &l.kind {
            LayerKind::Primer => {
                // primer coverage from artwork alpha ≈ inverse of white coverage;
                // approximate with full-coverage plane at density
                let d = l.density.min(100) as u32 * 255 / 100;
                out.push(Plane {
                    name: "PRIMER".into(),
                    data: vec![d as u8; npix],
                });
            }
            LayerKind::WhiteUnder => {
                let refs: Vec<&[u8]> = raster.planes.iter().map(|p| p.data.as_slice()).collect();
                let mask = white_mask(&refs, white);
                out.push(Plane {
                    name: "WHITE_UNDER".into(),
                    data: mask,
                });
            }
            LayerKind::Process => {
                for p in &raster.planes {
                    out.push(p.clone());
                }
            }
            LayerKind::WhiteOver => {
                let refs: Vec<&[u8]> = raster.planes.iter().map(|p| p.data.as_slice()).collect();
                let mut cfg = *white;
                cfg.overbase = true;
                let mask = white_mask(&refs, &cfg);
                out.push(Plane {
                    name: "WHITE_OVER".into(),
                    data: mask,
                });
            }
            LayerKind::Spot(name) => {
                if let Some(p) = raster.planes.iter().find(|p| p.name.eq_ignore_ascii_case(name)) {
                    out.push(p.clone());
                }
            }
            LayerKind::Varnish => {
                // multi-pass build-up: N planes with increasing coverage
                let passes = l.passes.max(1) as u32;
                let base = raster
                    .planes
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case("varnish"))
                    .cloned()
                    .unwrap_or_else(|| Plane {
                        name: "VARNISH".into(),
                        data: vec![255u8; npix],
                    });
                for k in 1..=passes {
                    let scale = k * 255 / passes;
                    let data = base
                        .data
                        .iter()
                        .map(|v| ((*v as u32 * scale / 255).min(255)) as u8)
                        .collect();
                    out.push(Plane {
                        name: if passes > 1 {
                            format!("VARNISH_P{k}")
                        } else {
                            "VARNISH".into()
                        },
                        data,
                    });
                }
            }
        }
    }
    Ok(Raster {
        width: raster.width,
        height: raster.height,
        profile: raster.profile,
        planes: out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorProfile;

    fn cmyk() -> Raster {
        Raster {
            width: 2,
            height: 1,
            profile: ColorProfile::Cmyk,
            planes: ["C", "M", "Y", "K"]
                .iter()
                .enumerate()
                .map(|(i, n)| Plane {
                    name: n.to_string(),
                    data: vec![if i == 0 { 200 } else { 0 }; 2],
                })
                .collect(),
        }
    }

    #[test]
    fn stack_order_preserved_and_disable_works() {
        let stack = LayerStack {
            layers: vec![
                LayerDef { kind: LayerKind::Primer, ..Default::default() },
                LayerDef { kind: LayerKind::WhiteUnder, ..Default::default() },
                LayerDef { kind: LayerKind::Process, ..Default::default() },
                LayerDef { kind: LayerKind::WhiteOver, enabled: false, ..Default::default() },
                LayerDef { kind: LayerKind::Varnish, passes: 1, ..Default::default() },
            ],
        };
        let r = apply_stack(&cmyk(), &stack, &WhiteConfig::default()).unwrap();
        let names: Vec<&str> = r.planes.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["PRIMER", "WHITE_UNDER", "C", "M", "Y", "K", "VARNISH"], "stack order: {names:?}");
        // primer first, white over disabled
        assert!(!names.contains(&"WHITE_OVER"));
    }

    #[test]
    fn white_mask_golden_and_density_scaling() {
        let c = vec![200u8, 0, 10];
        let m = vec![0u8; 3];
        let y = vec![0u8; 3];
        let k = vec![0u8; 3];
        let cfg = WhiteConfig { threshold: 100, density: 50, overbase: false, highlight_pass: false };
        let mask = white_mask(&[&c, &m, &y, &k], &cfg);
        assert_eq!(mask, vec![127, 0, 0], "only covered pixel gets 50% white (127)");
        let over = WhiteConfig { overbase: true, ..cfg };
        let mask2 = white_mask(&[&c, &m, &y, &k], &over);
        assert_eq!(mask2, vec![127; 3], "overbase whites everything");
    }

    #[test]
    fn varnish_multipass_band_count() {
        let stack = LayerStack {
            layers: vec![
                LayerDef { kind: LayerKind::Process, ..Default::default() },
                LayerDef { kind: LayerKind::Varnish, passes: 3, ..Default::default() },
            ],
        };
        let r = apply_stack(&cmyk(), &stack, &WhiteConfig::default()).unwrap();
        let varnish: Vec<&Plane> = r.planes.iter().filter(|p| p.name.starts_with("VARNISH")).collect();
        assert_eq!(varnish.len(), 3, "3 passes -> 3 varnish planes (bands)");
        // increasing coverage: pass3 >= pass1
        assert!(varnish[2].data[0] >= varnish[0].data[0]);
    }
}

#[cfg(test)]
mod r10_tests {
    use super::*;

    fn stack(layers: Vec<LayerDef>) -> LayerStack {
        LayerStack { layers }
    }

    #[test]
    fn stack_validation_caps() {
        let mut l = LayerDef { kind: LayerKind::Varnish, passes: 255, ..Default::default() };
        assert!(stack(vec![l.clone()]).validate().is_err(), "passes=255 rejected");
        l.passes = 8;
        assert!(stack(vec![l]).validate().is_ok(), "passes=8 ok");
        let many: Vec<LayerDef> = (0..20)
            .map(|i| LayerDef { kind: LayerKind::Spot(format!("S{i}")), ..Default::default() })
            .collect();
        assert!(stack(many).validate().is_err(), "20 layers rejected");
        let double_proc = stack(vec![
            LayerDef { kind: LayerKind::Process, ..Default::default() },
            LayerDef { kind: LayerKind::Process, ..Default::default() },
        ]);
        assert!(double_proc.validate().is_err(), "double Process rejected");
    }
}
