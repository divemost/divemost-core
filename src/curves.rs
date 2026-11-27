//! Per-channel ink linearization curves + standalone (ICC-independent) GCR.
//!
//! Each output channel has a 256-entry u8 LUT applied to its plane BEFORE
//! screening. LUTs come from `.lut` files (one raw byte per entry) in a
//! curves directory; the built-in defaults are embedded identity LUTs via
//! `include_bytes!` (assets/curves/<channel>.lut). This module is fully
//! independent of icc.rs — profiles do not derive these curves.
//!
//! GCR (gray component replacement) is reimplemented here as a curve-based
//! black generation: `gcr_curve(percent)` builds a 256-entry curve mapping
//! the gray component `min(C,M,Y)` to added K, keeping `gcr_percent` config
//! behavior compatible with the previous direct math (within quantization).

use std::path::Path;

use crate::raster::Raster;

/// Embedded default identity LUTs per channel (C M Y K).
pub const DEFAULT_LUTS: [(&str, &[u8]); 4] = [
    ("C", include_bytes!("../assets/curves/c.lut").as_slice()),
    ("M", include_bytes!("../assets/curves/m.lut").as_slice()),
    ("Y", include_bytes!("../assets/curves/y.lut").as_slice()),
    ("K", include_bytes!("../assets/curves/k.lut").as_slice()),
];

/// A set of per-channel LUTs, keyed by plane name (case-insensitive).
#[derive(Debug, Clone)]
pub struct CurveSet {
    pub luts: Vec<(String, [u8; 256])>,
}

impl Default for CurveSet {
    fn default() -> Self {
        Self::identity()
    }
}

impl CurveSet {
    /// Identity curves for the embedded default channels.
    pub fn identity() -> Self {
        Self {
            luts: DEFAULT_LUTS
                .iter()
                .map(|(n, b)| {
                    let mut lut = [0u8; 256];
                    lut.copy_from_slice(b);
                    (n.to_string(), lut)
                })
                .collect(),
        }
    }

    /// Load curves from a directory of `<channel>.lut` files (256 raw bytes
    /// each). Missing/invalid files fall back to identity for that channel.
    pub fn load_dir(dir: &Path) -> Self {
        let mut set = Self::identity();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()).map(|x| x.eq_ignore_ascii_case("lut")).unwrap_or(false) {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        if let Ok(bytes) = std::fs::read(&p) {
                            if bytes.len() == 256 {
                                let mut lut = [0u8; 256];
                                lut.copy_from_slice(&bytes);
                                if let Some(slot) = set.luts.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(stem)) {
                                    slot.1 = lut;
                                } else {
                                    set.luts.push((stem.to_uppercase(), lut));
                                }
                            }
                        }
                    }
                }
            }
        }
        set
    }

    /// Look up the LUT for a plane name (case-insensitive); identity if unknown.
    pub fn lut_for(&self, plane: &str) -> [u8; 256] {
        self.luts
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(plane))
            .map(|(_, l)| *l)
            .unwrap_or_else(identity_lut)
    }

    /// Apply the per-channel LUTs to a raster in place (BEFORE screening).
    pub fn apply(&self, raster: &mut Raster) {
        for plane in &mut raster.planes {
            let lut = self.lut_for(&plane.name);
            for b in &mut plane.data {
                *b = lut[*b as usize];
            }
        }
    }
}

/// The 256-entry identity LUT.
fn identity_lut() -> [u8; 256] {
    let mut l = [0u8; 256];
    for (i, b) in l.iter_mut().enumerate() {
        *b = i as u8;
    }
    l
}

/// Build the GCR curve for `gcr_percent` (0..=100): maps gray component g
/// (= min(C,M,Y), 0..=255) to the amount of black added, 0..=255.
pub fn gcr_curve(gcr_percent: u32) -> [u8; 256] {
    let p = gcr_percent.min(100) as f32 / 100.0;
    let mut lut = [0u8; 256];
    for (i, b) in lut.iter_mut().enumerate() {
        *b = (i as f32 * p).round().min(255.0) as u8;
    }
    lut
}

/// Curve-based GCR on a CMYK raster (planes C M Y K, first four). For each
/// pixel: g = min(c,m,y) scaled by the curve; k += curve[g]; c,m,y -= curve[g].
/// Independent of any ICC profile.
pub fn apply_gcr_curved(raster: &mut Raster, gcr_percent: u32) {
    if raster.planes.len() < 4 {
        return;
    }
    let curve = gcr_curve(gcr_percent);
    let n = (raster.width as usize) * (raster.height as usize);
    // validate ALL four planes, not just the first
    for p in &raster.planes[..4] {
        if p.data.len() < n {
            return;
        }
    }
    for i in 0..n {
        let c = raster.planes[0].data[i];
        let m = raster.planes[1].data[i];
        let y = raster.planes[2].data[i];
        let g = c.min(m).min(y);
        let add = curve[g as usize];
        raster.planes[0].data[i] = c.saturating_sub(add);
        raster.planes[1].data[i] = m.saturating_sub(add);
        raster.planes[2].data[i] = y.saturating_sub(add);
        raster.planes[3].data[i] = raster.planes[3].data[i].saturating_add(add);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn raster4(data: [u8; 4]) -> Raster {
        Raster {
            width: 2,
            height: 2,
            profile: ColorProfile::Cmyk,
            planes: ["C", "M", "Y", "K"]
                .iter()
                .enumerate()
                .map(|(i, n)| Plane { name: n.to_string(), data: vec![data[i]; 4] })
                .collect(),
        }
    }

    #[test]
    fn identity_lut_is_byte_identical() {
        let mut r = raster4([10, 200, 77, 5]);
        let before = r.clone();
        CurveSet::identity().apply(&mut r);
        assert_eq!(r, before, "identity LUT changes nothing");
    }

    #[test]
    fn known_lut_remaps_values() {
        let mut set = CurveSet::identity();
        let mut lut = [0u8; 256];
        for (i, b) in lut.iter_mut().enumerate() {
            *b = 255 - i as u8; // invert
        }
        set.luts[0].1 = lut; // C channel inverted
        let mut r = raster4([10, 200, 77, 5]);
        set.apply(&mut r);
        assert_eq!(r.planes[0].data[0], 245, "C inverted");
        assert_eq!(r.planes[1].data[0], 200, "M untouched");
    }

    #[test]
    fn gcr_curve_matches_legacy_within_tolerance() {
        // legacy direct math from color.rs vs curve-based, per pixel
        for (c, m, y) in [(0u8, 0, 0), (100, 80, 60), (255, 255, 255), (200, 10, 90)] {
            let mut r = raster4([c, m, y, 0]);
            apply_gcr_curved(&mut r, 100);
            let legacy = crate::color::apply_gcr(c, m, y, 100);
            for (a, b) in r.planes.iter().zip(legacy.iter()) {
                let a = a.data[0] as i32;
                let b = *b as i32;
                assert!((a - b).abs() <= 1, "c={c} m={m} y={y}: curve {a} vs legacy {b}");
            }
        }
    }

    #[test]
    fn curves_apply_per_channel_including_spots() {
        let mut set = CurveSet::identity();
        let lut = [7u8; 256]; // spot channel forced to 7
        set.luts.push(("SPOT1".into(), lut));
        let mut r = Raster {
            width: 1,
            height: 1,
            profile: ColorProfile::Cmyk,
            planes: vec![
                Plane { name: "C".into(), data: vec![100] },
                Plane { name: "spot1".into(), data: vec![200] },
            ],
        };
        set.apply(&mut r);
        assert_eq!(r.planes[0].data[0], 100, "identity for C");
        assert_eq!(r.planes[1].data[0], 7, "spot channel remapped, case-insensitive name");
    }

    #[test]
    fn load_dir_reads_lut_files() {
        let dir = std::env::temp_dir().join(format!("rip_curves_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let inv: Vec<u8> = (0..256u32).map(|i| 255 - i as u8).collect();
        std::fs::write(dir.join("c.lut"), &inv).unwrap();
        std::fs::write(dir.join("bad.lut"), b"short").unwrap(); // ignored
        let set = CurveSet::load_dir(&dir);
        assert_eq!(set.lut_for("c")[10], 245);
        assert_eq!(set.lut_for("m")[10], 10, "missing file stays identity");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod r7_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    #[test]
    fn gcr_validates_all_planes() {
        // K plane too short must abort, not panic
        let mut r = Raster {
            width: 2,
            height: 2,
            profile: ColorProfile::Cmyk,
            planes: vec![
                Plane { name: "C".into(), data: vec![100; 4] },
                Plane { name: "M".into(), data: vec![100; 4] },
                Plane { name: "Y".into(), data: vec![100; 4] },
                Plane { name: "K".into(), data: vec![0; 2] }, // too short
            ],
        };
        apply_gcr_curved(&mut r, 100);
        assert_eq!(r.planes[3].data, vec![0; 2], "untouched when any plane is short");
        assert_eq!(r.planes[0].data, vec![100; 4]);
    }
}
