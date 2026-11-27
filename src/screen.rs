//! Screening: AM (rotated ordered screens with configurable dot shapes and
//! per-channel angles), FM/stochastic (deterministic in-code blue-noise LUT,
//! seeded — no external asset) and Floyd–Steinberg error diffusion.

use crate::raster::{Plane, Raster};

/// Screening method selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScreenMethod {
    #[default]
    Am,
    Fm,
    Fs,
}

impl ScreenMethod {
    pub fn parse(s: &str) -> Self {
        match s {
            "fm" => ScreenMethod::Fm,
            "fs" => ScreenMethod::Fs,
            _ => ScreenMethod::Am,
        }
    }
}

/// AM dot shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DotShape {
    #[default]
    Round,
    Square,
    Elliptical,
}

impl DotShape {
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "square" => DotShape::Square,
            "elliptical" | "ellipse" => DotShape::Elliptical,
            _ => DotShape::Round,
        }
    }
    /// Threshold 0..=255 for a dot cell at normalized position (fx, fy) in 0..1.
    fn threshold(self, fx: f32, fy: f32) -> u8 {
        match self {
            DotShape::Square => 128,
            DotShape::Round => {
                let dx = (fx - 0.5) * 2.0;
                let dy = (fy - 0.5) * 2.0;
                let d = (dx * dx + dy * dy).sqrt();
                ((1.0 - d).clamp(0.0, 1.0) * 255.0).round() as u8
            }
            DotShape::Elliptical => {
                let dx = (fx - 0.5) * 2.0;
                let dy = (fy - 0.5) * 2.0 * 1.4; // taller than wide
                let d = (dx * dx + dy * dy).sqrt();
                ((1.0 - d).clamp(0.0, 1.0) * 255.0).round() as u8
            }
        }
    }
}

/// Deterministic xorshift64* PRNG (no external asset, byte-stable).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }
}

/// Blue-noise threshold LUT, generated deterministically in-code: white noise
/// from a seeded PRNG relaxed by a few high-pass passes (void-and-cluster
/// style approximation). Values 0..=255, size N x N.
pub fn blue_noise_lut(n: usize, seed: u64) -> Vec<u8> {
    // cap the LUT dimension so n*n can never overflow or balloon memory
    let n = n.clamp(1, 1024);
    let mut rng = Rng::new(seed);
    let total = n.checked_mul(n).unwrap_or(1024 * 1024);
    let mut lut = vec![0u8; total];
    let mut order: Vec<usize> = (0..total).collect();
    for i in (1..order.len()).rev() {
        let j = (rng.next_u64() as usize) % (i + 1);
        order.swap(i, j);
    }
    for (rank, &idx) in order.iter().enumerate() {
        lut[idx] = (rank as u32 * 255 / (total - 1).max(1) as u32) as u8;
    }
    // A few deterministic relaxation passes: push values away from the local
    // average to approximate blue noise (keeps byte-stability via fixed seed).
    for _ in 0..4 {
        let prev = lut.clone();
        for y in 0..n {
            for x in 0..n {
                let mut sum = 0u32;
                let mut cnt = 0u32;
                for dy in -1i64..=1 {
                    for dx in -1i64..=1 {
                        let xx = (x as i64 + dx).rem_euclid(n as i64) as usize;
                        let yy = (y as i64 + dy).rem_euclid(n as i64) as usize;
                        sum += prev[yy * n + xx] as u32;
                        cnt += 1;
                    }
                }
                let avg = sum / cnt;
                let v = prev[y * n + x] as u32;
                let adj = if v > avg { v + (v - avg) / 8 } else { v.saturating_sub((avg - v) / 8) };
                lut[y * n + x] = adj.min(255) as u8;
            }
        }
    }
    lut
}

/// FM/stochastic halftone of a full raster using a blue-noise LUT.
pub fn halftone_raster_fm(raster: &Raster, lut: &[u8], lut_n: usize) -> Raster {
    let mut out = raster.clone();
    let w = raster.width as usize;
    if w == 0 {
        return out; // degenerate raster: nothing to threshold
    }
    // guard: a truncated/corrupt LUT falls back to a flat 50% threshold
    // instead of panicking on an out-of-bounds index
    let lut_ok = lut_n > 0 && lut.len() >= lut_n.saturating_mul(lut_n);
    for plane in &mut out.planes {
        for (i, v) in plane.data.iter_mut().enumerate() {
            let x = i % w;
            let y = i / w;
            let t = if lut_ok {
                lut[(y % lut_n) * lut_n + (x % lut_n)]
            } else {
                128
            };
            *v = if *v >= t { 255 } else { 0 };
        }
    }
    out
}

/// Floyd–Steinberg error diffusion per plane (serpentine scan for fewer
/// directional artifacts). Error weights 7/16, 3/16, 5/16, 1/16.
pub fn halftone_raster_fs(raster: &Raster) -> Raster {
    let mut out = raster.clone();
    let w = raster.width as usize;
    let h = raster.height as usize;
    if w == 0 || h == 0 {
        return out;
    }
    for plane in &mut out.planes {
        let mut cur = vec![0i32; w]; // error carried into the current row
        let mut next = vec![0i32; w]; // error accumulated for the next row
        for y in 0..h {
            let ltr = y % 2 == 0;
            let xs: Vec<usize> = if ltr { (0..w).collect() } else { (0..w).rev().collect() };
            for &x in &xs {
                let i = y * w + x;
                let old = plane.data[i] as i32 + cur[x];
                let new = if old >= 128 { 255 } else { 0 };
                let e = old - new;
                plane.data[i] = new as u8;
                // neighbor in scan direction gets 7/16
                let fwd = if ltr { x + 1 } else { x.wrapping_sub(1) };
                if fwd < w {
                    cur[fwd] += e * 7 / 16;
                }
                // next row: behind 3/16, below 5/16, ahead 1/16
                let behind = if ltr { x.wrapping_sub(1) } else { x + 1 };
                if behind < w {
                    next[behind] += e * 3 / 16;
                }
                next[x] += e * 5 / 16;
                if fwd < w {
                    next[fwd] += e / 16;
                }
            }
            std::mem::swap(&mut cur, &mut next);
            next.iter_mut().for_each(|v| *v = 0);
        }
    }
    out
}

/// Dispatch by screening method.
pub fn halftone(raster: &Raster, method: ScreenMethod, dpi: u32, lpi: f32, shape: DotShape, angles: &[f32]) -> Raster {
    match method {
        ScreenMethod::Am => halftone_raster_am_shaped(raster, dpi, lpi, angles, shape),
        ScreenMethod::Fm => halftone_raster_fm(raster, &blue_noise_lut(128, 0xD1CE0D11), 128),
        ScreenMethod::Fs => halftone_raster_fs(raster),
    }
}

/// AM halftone with configurable per-channel angles and dot shape.
pub fn halftone_raster_am_shaped(
    raster: &Raster,
    dpi: u32,
    lpi: f32,
    angles: &[f32],
    shape: DotShape,
) -> Raster {
    let mut out = raster.clone();
    let w = raster.width as usize;
    let cell = if lpi > 0.0 { dpi as f32 / lpi } else { 1.0 };
    // guard: empty angle set falls back to the default offset set
    let default_angles;
    let angles = if angles.is_empty() {
        default_angles = AM_ANGLES;
        &default_angles[..]
    } else {
        angles
    };
    for (pi, plane) in out.planes.iter_mut().enumerate() {
        let angle = angles[pi % angles.len()].to_radians();
        let (sin, cos) = angle.sin_cos();
        for (i, v) in plane.data.iter_mut().enumerate() {
            let x = (i % w) as f32;
            let y = (i / w) as f32;
            let xr = (x * cos + y * sin) / cell;
            let yr = (-x * sin + y * cos) / cell;
            let fx = xr.rem_euclid(1.0);
            let fy = yr.rem_euclid(1.0);
            let t = shape.threshold(fx, fy);
            *v = if *v >= t { 255 } else { 0 };
        }
    }
    out
}

/// 4x4 Bayer threshold matrix, values 0..=15.
const BAYER4: [[u8; 4]; 4] = [
    [0, 8, 2, 10],
    [12, 4, 14, 6],
    [3, 11, 1, 9],
    [15, 7, 13, 5],
];

/// Halftone one plane in place: output is 0 or 255 only.
pub fn halftone_plane(plane: &mut Plane) {
    for v in plane.data.iter_mut() {
        *v = if *v > 127 { 255 } else { 0 };
    }
}

/// AM screen angle set (degrees): C=15, M=75, K=45, Y=0, extras cycle.
pub const AM_ANGLES: [f32; 4] = [15.0, 75.0, 45.0, 0.0];

/// AM halftone a full raster to 1-bit (0/255) per colorant, using the
/// classic rotated-screen angle set and `lpi` lines per inch at `dpi`.
/// Extra channels beyond 4 reuse the Y angle.
pub fn halftone_raster_am(raster: &Raster, dpi: u32, lpi: f32) -> Raster {
    let mut out = raster.clone();
    let w = raster.width as usize;
    let cell = if lpi > 0.0 { dpi as f32 / lpi } else { 1.0 };
    for (pi, plane) in out.planes.iter_mut().enumerate() {
        let angle = AM_ANGLES[pi % 4].to_radians();
        let (sin, cos) = angle.sin_cos();
        for (i, v) in plane.data.iter_mut().enumerate() {
            let x = (i % w) as f32;
            let y = (i / w) as f32;
            // Rotate into screen space.
            let xr = (x * cos + y * sin) / cell;
            let yr = (-x * sin + y * cos) / cell;
            let cx = xr.rem_euclid(4.0) as usize % 4;
            let cy = yr.rem_euclid(4.0) as usize % 4;
            let threshold = (BAYER4[cy][cx] as u16 * 255 / 15) as u8;
            *v = if *v >= threshold { 255 } else { 0 };
        }
    }
    out
}

/// Ordered-dither a full raster to 1-bit per colorant.
pub fn halftone_raster(raster: &Raster) -> Raster {
    let mut out = raster.clone();
    let w = raster.width as usize;
    for plane in &mut out.planes {
        for (i, v) in plane.data.iter_mut().enumerate() {
            let threshold = (BAYER4[(i / w) % 4][i % 4] as u16 * 255 / 15) as u8;
            *v = if *v >= threshold { 255 } else { 0 };
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn am_output_is_binary_and_graded() {
        let raster = Raster {
            width: 16,
            height: 16,
            profile: crate::color::ColorProfile::Cmyk,
            planes: vec![crate::raster::Plane {
                name: "C".into(),
                data: (0..256).map(|i| (i as u8).wrapping_mul(1)).collect(),
            }],
        };
        let screened = halftone_raster_am(&raster, 300, 150.0);
        assert!(screened.planes[0].data.iter().all(|&v| v == 0 || v == 255));
        // Mid-gray should produce a mix of dots, not all-on or all-off.
        let mid = Raster {
            planes: vec![crate::raster::Plane {
                name: "C".into(),
                data: vec![128u8; 256],
            }],
            ..raster.clone()
        };
        let s = halftone_raster_am(&mid, 300, 150.0);
        let on = s.planes[0].data.iter().filter(|&&v| v == 255).count();
        assert!(on > 0 && on < 256);
    }

    #[test]
    fn output_is_binary() {
        let raster = Raster {
            width: 4,
            height: 4,
            profile: crate::color::ColorProfile::Rgb,
            planes: vec![Plane {
                name: "R".into(),
                data: (0..16).map(|i| (i * 17) as u8).collect(),
            }],
        };
        let screened = halftone_raster(&raster);
        assert!(screened.planes[0].data.iter().all(|&v| v == 0 || v == 255));
    }
}

#[cfg(test)]
mod phase4_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn gray_raster(w: u32, h: u32, v: u8) -> Raster {
        Raster {
            width: w,
            height: h,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "K".into(), data: vec![v; (w * h) as usize] }],
        }
    }

    #[test]
    fn am_golden_byte_stable_at_two_lpi() {
        let r = gray_raster(64, 64, 100);
        for lpi in [100.0f32, 175.0] {
            let a = halftone_raster_am_shaped(&r, 300, lpi, &AM_ANGLES, DotShape::Round);
            let b = halftone_raster_am_shaped(&r, 300, lpi, &AM_ANGLES, DotShape::Round);
            assert_eq!(a, b, "lpi {lpi} byte-stable");
            assert!(a.planes[0].data.iter().all(|&v| v == 0 || v == 255));
        }
    }

    #[test]
    fn fm_lut_deterministic_and_binary() {
        let lut1 = blue_noise_lut(64, 42);
        let lut2 = blue_noise_lut(64, 42);
        assert_eq!(lut1, lut2, "seeded LUT deterministic");
        let r = gray_raster(32, 32, 90);
        let s = halftone_raster_fm(&r, &lut1, 64);
        assert!(s.planes[0].data.iter().all(|&v| v == 0 || v == 255));
        let on = s.planes[0].data.iter().filter(|&&v| v == 255).count();
        assert!(on > 0 && on < 32 * 32, "mid gray -> partial dots");
    }

    #[test]
    fn fs_error_diffusion_binary_and_averages() {
        let r = gray_raster(32, 32, 128);
        let s = halftone_raster_fs(&r);
        assert!(s.planes[0].data.iter().all(|&v| v == 0 || v == 255));
        let on = s.planes[0].data.iter().filter(|&&v| v == 255).count() as f32;
        // FS should keep the average close to the input gray
        assert!((on / 1024.0 - 128.0 / 255.0).abs() < 0.1, "on ratio {on}");
    }

    #[test]
    fn dot_shapes_differ() {
        let r = gray_raster(48, 48, 128);
        let round = halftone_raster_am_shaped(&r, 300, 150.0, &AM_ANGLES, DotShape::Round);
        let square = halftone_raster_am_shaped(&r, 300, 150.0, &AM_ANGLES, DotShape::Square);
        let ell = halftone_raster_am_shaped(&r, 300, 150.0, &AM_ANGLES, DotShape::Elliptical);
        assert_ne!(round, square);
        assert_ne!(round, ell);
    }
}

#[cfg(test)]
mod reviewer_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn gray(w: u32, h: u32, v: u8) -> Raster {
        Raster {
            width: w,
            height: h,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "K".into(), data: vec![v; (w * h) as usize] }],
        }
    }

    #[test]
    fn empty_angles_fall_back_no_panic() {
        let r = gray(16, 16, 100);
        let s = halftone_raster_am_shaped(&r, 300, 150.0, &[], DotShape::Round);
        assert!(s.planes[0].data.iter().all(|&v| v == 0 || v == 255));
        // config validation repairs an empty am_angles
        let mut c = crate::config::Config {
            am_angles: vec![],
            ..Default::default()
        };
        c.validate().unwrap();
        assert_eq!(c.am_angles, vec![15.0, 75.0, 45.0, 0.0]);
    }

    #[test]
    fn fm_truncated_lut_falls_back() {
        let r = gray(8, 8, 200);
        let s = halftone_raster_fm(&r, &[0u8; 4], 64); // lut too small
        assert!(s.planes[0].data.iter().all(|&v| v == 255), "200 >= 128 flat threshold");
        let s0 = halftone_raster_fm(&gray(8, 8, 10), &[0u8; 4], 64);
        assert!(s0.planes[0].data.iter().all(|&v| v == 0));
    }

    #[test]
    fn blue_noise_lut_capped() {
        let lut = blue_noise_lut(usize::MAX, 1);
        assert_eq!(lut.len(), 1024 * 1024, "n capped at 1024");
    }
}

#[cfg(test)]
mod round6_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    #[test]
    fn fm_zero_width_no_panic() {
        let r = Raster {
            width: 0,
            height: 4,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "K".into(), data: vec![] }],
        };
        let s = halftone_raster_fm(&r, &blue_noise_lut(8, 1), 8);
        assert_eq!(s.width, 0);
    }
}

/// Multi-pass screening: each pass deposits `1/passes` of the ink, so the
/// per-pass dot amplitude is scaled down by the pass count before halftoning.
pub fn halftone_passes(
    raster: &Raster,
    method: ScreenMethod,
    dpi: u32,
    lpi: f32,
    shape: DotShape,
    angles: &[f32],
    passes: u32,
) -> Raster {
    let p = passes.max(1);
    if p == 1 {
        return halftone(raster, method, dpi, lpi, shape, angles);
    }
    let mut scaled = raster.clone();
    for plane in &mut scaled.planes {
        for v in &mut plane.data {
            *v = (*v as u32 / p).min(255) as u8;
        }
    }
    halftone(&scaled, method, dpi, lpi, shape, angles)
}

#[cfg(test)]
mod passes_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    #[test]
    fn pass_count_scales_amplitude() {
        let r = Raster {
            width: 16,
            height: 16,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "C".into(), data: vec![200u8; 256] }],
        };
        let one = halftone_passes(&r, ScreenMethod::Am, 300, 150.0, DotShape::Round, &AM_ANGLES, 1);
        let two = halftone_passes(&r, ScreenMethod::Am, 300, 150.0, DotShape::Round, &AM_ANGLES, 2);
        // 2-pass deposits half ink per pass -> fewer black pixels than 1-pass
        let black1: u32 = one.planes[0].data.iter().map(|v| *v as u32).sum();
        let black2: u32 = two.planes[0].data.iter().map(|v| *v as u32).sum();
        assert!(black2 <= black1, "scaled amplitude: {black2} <= {black1}");
    }
}
