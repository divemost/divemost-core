//! Print/measure linearization workflow: generate a target chart (TIFF of
//! patches), import measured densities from CSV, compute a per-channel
//! 256-entry LUT (monotonic, endpoints fixed at 0->0 and 255->255), written
//! as `.lut` files loadable by `curves.rs`.

use crate::error::{Error, Result};
use crate::raster::{Plane, Raster};
use crate::color::ColorProfile;

/// One measurement row: patch index -> measured density percent (0..=100).
pub type Measurements = Vec<(usize, f32)>;

/// Cap on measurement rows (DoS guard).
pub const MAX_MEASUREMENT_ROWS: usize = 4096;

/// Generate a target chart raster: `patches` per channel strip, each patch
/// a solid ramp value. Deterministic. Dimensions u64-checked.
pub fn target_chart(patch_values: &[u8], channels: usize, patch_px: u32) -> Result<Raster> {
    let n = patch_values.len();
    let w = (patch_px as u64)
        .checked_mul(n as u64)
        .ok_or_else(|| Error::Render("chart width overflow".into()))?;
    if w > u32::MAX as u64 || patch_px as u64 > u32::MAX as u64 {
        return Err(Error::Render("chart dims exceed u32".into()));
    }
    let w = w as u32;
    let h = patch_px;
    let npix = (w as u64)
        .checked_mul(h as u64)
        .ok_or_else(|| Error::Render("chart pixel overflow".into()))?;
    if npix > (1u64 << 32) {
        return Err(Error::Render("chart pixel count cap exceeded".into()));
    }
    let planes = (0..channels)
        .map(|c| Plane {
            name: ["C", "M", "Y", "K"].get(c).copied().unwrap_or("S").to_string(),
            data: {
                let mut d = vec![0u8; npix as usize];
                for (i, v) in patch_values.iter().enumerate() {
                    for y in 0..h {
                        for x in 0..patch_px {
                            d[((y * w) + x + (i as u32) * patch_px) as usize] = *v;
                        }
                    }
                }
                d
            },
        })
        .collect();
    Ok(Raster {
        width: w,
        height: h,
        profile: ColorProfile::Cmyk,
        planes,
    })
}

/// Parse a measurement CSV: lines `patch_index,density_percent`.
/// Header line (non-numeric first field) is skipped. Typed errors on junk.
pub fn parse_measurements_csv(text: &str) -> Result<Measurements> {
    let mut out = Vec::new();
    for (ln, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split(',');
        let (Some(a), Some(b)) = (it.next(), it.next()) else {
            return Err(Error::Decode(format!("measurements line {}: expected idx,density", ln + 1)));
        };
        let idx: usize = a.trim().parse().map_err(|_| Error::Decode(format!("measurements line {}: bad index '{a}'", ln + 1)))?;
        let dens: f32 = b.trim().parse().map_err(|_| Error::Decode(format!("measurements line {}: bad density '{b}'", ln + 1)))?;
        if !(0.0..=100.0).contains(&dens) {
            return Err(Error::Decode(format!("measurements line {}: density {dens} out of range", ln + 1)));
        }
        out.push((idx, dens));
        if out.len() > MAX_MEASUREMENT_ROWS {
            return Err(Error::Decode(format!(
                "measurement row cap {MAX_MEASUREMENT_ROWS} exceeded"
            )));
        }
    }
    Ok(out)
}

/// Compute a monotonic 256-entry LUT from (patch value -> measured density).
/// Input value v should produce density = v/255*100; the LUT maps desired
/// output input' such that measured(input') = desired. Endpoints fixed:
/// lut[0] = 0, lut[255] = 255. Monotonic non-decreasing by construction.
pub fn compute_lut(patch_values: &[u8], meas: &Measurements) -> Result<[u8; 256]> {
    if patch_values.is_empty() {
        return Err(Error::Color("no patch values".into()));
    }
    // measured curve: input value -> density (linear interp between patches)
    let mut pts: Vec<(f32, f32)> = meas
        .iter()
        .filter_map(|(i, d)| patch_values.get(*i).map(|v| (*v as f32, *d)))
        .collect();
    pts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    if pts.is_empty() {
        return Err(Error::Color("no usable measurements".into()));
    }
    let density_at = |v: f32| -> f32 {
        if v <= pts[0].0 {
            return pts[0].1;
        }
        if v >= pts.last().unwrap().0 {
            return pts.last().unwrap().1;
        }
        for w in pts.windows(2) {
            if v >= w[0].0 && v <= w[1].0 {
                let t = (v - w[0].0) / (w[1].0 - w[0].0).max(1e-6);
                return w[0].1 + t * (w[1].1 - w[0].1);
            }
        }
        pts.last().unwrap().1
    };
    let mut lut = [0u8; 256];
    let mut prev = 0u8;
    for v in 0..=255u32 {
        let desired = v as f32 / 255.0 * 100.0;
        // find input value whose measured density equals desired (bisection)
        let (mut lo, mut hi) = (0.0f32, 255.0f32);
        for _ in 0..24 {
            let mid = (lo + hi) / 2.0;
            if density_at(mid) < desired {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let x = ((lo + hi) / 2.0).round().clamp(0.0, 255.0) as u8;
        lut[v as usize] = x.max(prev); // monotonic
        prev = lut[v as usize];
    }
    lut[0] = 0;
    lut[255] = 255; // fixed endpoints
    Ok(lut)
}

/// Serialize a LUT as raw 256 bytes (the .lut format curves.rs loads).
pub fn lut_bytes(lut: &[u8; 256]) -> Vec<u8> {
    lut.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measurement_csv_to_monotonic_lut() {
        // identity-ish measurements: density follows input exactly
        let values: Vec<u8> = (0..=255).step_by(51).collect();
        let csv: String = values
            .iter()
            .enumerate()
            .map(|(i, v)| format!("{},{:.1}", i, *v as f32 / 255.0 * 100.0))
            .collect::<Vec<_>>()
            .join("\n");
        let meas = parse_measurements_csv(&csv).unwrap();
        let lut = compute_lut(&values, &meas).unwrap();
        assert_eq!(lut[0], 0);
        assert_eq!(lut[255], 255, "endpoint fixed");
        for w in lut.windows(2) {
            assert!(w[1] >= w[0], "monotonic");
        }
        // near-identity: mid maps close to itself
        assert!((lut[128] as i32 - 128).abs() <= 8, "lut[128]={}", lut[128]);
    }

    #[test]
    fn csv_errors_are_typed() {
        assert!(parse_measurements_csv("0,50\nx,50").is_err());
        assert!(parse_measurements_csv("0,150").is_err());
        assert!(parse_measurements_csv("0").is_err());
        assert!(compute_lut(&[], &Vec::new()).is_err());
    }

    #[test]
    fn target_chart_deterministic() {
        let a = target_chart(&[0, 128, 255], 4, 8).unwrap();
        let b = target_chart(&[0, 128, 255], 4, 8).unwrap();
        assert_eq!(a, b);
        assert_eq!((a.width, a.height), (24, 8));
        assert_eq!(a.planes.len(), 4);
    }
}

#[cfg(test)]
mod r9_tests {
    use super::*;

    #[test]
    fn measurement_row_cap_and_chart_dim_cap() {
        let mut csv = String::new();
        for i in 0..5000 {
            csv.push_str(&format!("{i},50.0\n"));
        }
        assert!(parse_measurements_csv(&csv).is_err(), "row cap");
        assert!(target_chart(&vec![0u8; 100_000], 4, 100_000).is_err(), "dim cap");
        assert!(target_chart(&[0, 255], 4, 8).is_ok());
    }
}

// ---------------------------------------------------------------------------
// CLI arg parsing for the hrip-linearize bin (kept in the lib so it is
// unit-testable; the bin is a thin wrapper).
// ---------------------------------------------------------------------------

/// Parsed CLI options for `hrip-linearize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOpts {
    pub cmd: String,
    pub patches: Vec<u8>,
    pub out: std::path::PathBuf,
    pub measurements: Option<std::path::PathBuf>,
}

/// Parse argv (without the binary name). Unknown flags and missing values are
/// typed errors — never index panics.
pub fn parse_cli(args: &[String]) -> Result<CliOpts> {
    let take = |i: usize, flag: &str| -> Result<&str> {
        args.get(i + 1)
            .map(|s| s.as_str())
            .ok_or_else(|| Error::Input(format!("{flag} requires a value")))
    };
    let Some(cmd) = args.first() else {
        return Err(Error::Input("usage: hrip-linearize chart|lut --patches <csv> [--out f] [--measurements f]".into()));
    };
    if cmd != "chart" && cmd != "lut" {
        return Err(Error::Input(format!("unknown subcommand: {cmd}")));
    }
    let mut patches = Vec::new();
    let mut out = std::path::PathBuf::from("chart.tif");
    let mut measurements = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--patches" => {
                let v = take(i, "--patches")?;
                i += 1;
                for p in v.split(',') {
                    let p = p.trim();
                    patches.push(
                        p.parse::<u8>()
                            .map_err(|_| Error::Input(format!("bad patch value '{p}'")))?,
                    );
                }
            }
            "--out" => {
                let v = take(i, "--out")?;
                i += 1;
                out = std::path::PathBuf::from(v);
            }
            "--measurements" => {
                let v = take(i, "--measurements")?;
                i += 1;
                measurements = Some(std::path::PathBuf::from(v));
            }
            other if other.starts_with('-') => return Err(Error::Input(format!("unknown flag: {other}"))),
            _ => {}
        }
        i += 1;
    }
    Ok(CliOpts {
        cmd: cmd.clone(),
        patches,
        out,
        measurements,
    })
}

#[cfg(test)]
mod r9_cli_tests {
    use super::*;

    #[test]
    fn cli_flag_as_last_arg_and_unknown_flag_error() {
        let args = vec!["chart".to_string(), "--patches".to_string()];
        let err = parse_cli(&args).unwrap_err();
        assert!(matches!(err, Error::Input(_)));
        assert!(err.to_string().contains("requires a value"));
        let args = vec!["chart".to_string(), "--bogus".to_string()];
        assert!(parse_cli(&args).unwrap_err().to_string().contains("unknown flag"));
        let args = vec!["frobnicate".to_string()];
        assert!(parse_cli(&args).unwrap_err().to_string().contains("unknown subcommand"));
        let ok = parse_cli(&["lut".to_string(), "--patches".to_string(), "0,128,255".to_string(), "--out".to_string(), "c.lut".to_string()]).unwrap();
        assert_eq!(ok.patches, vec![0, 128, 255]);
        assert_eq!(ok.out, std::path::PathBuf::from("c.lut"));
    }
}
