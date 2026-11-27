//! Variable data printing (VDP): per-record merge of text / 1D barcode /
//! QR-style / image zones into a cached static base raster, optionally in
//! parallel with rayon. CSV records via the `csv` crate; parse failures are
//! typed `Error::Input`.

use std::collections::HashMap;
use std::path::Path;

use crate::error::{Error, Result};
use crate::raster::Raster;

/// A rectangular variable-data zone in pixel coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableZone {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub field: String,
}

/// Stamp every zone with mid-gray in all planes so rendered output shows
/// where variable content would be merged per record.
pub fn apply_zones(raster: &mut Raster, zones: &[VariableZone]) {
    for z in zones {
        fill_zone_rect(raster, z, 128);
    }
}

/// Fill a zone rect with `value` in all planes. Saturating arithmetic:
/// hostile zone coords can't overflow.
fn fill_zone_rect(raster: &mut Raster, z: &VariableZone, value: u8) {
    let y1 = z.y.saturating_add(z.height).min(raster.height);
    let x1 = z.x.saturating_add(z.width).min(raster.width);
    for y in z.y.min(raster.height)..y1 {
        for x in z.x.min(raster.width)..x1 {
            let i = (y * raster.width + x) as usize;
            for plane in &mut raster.planes {
                plane.data[i] = value;
            }
        }
    }
}

/// Variable zone content type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneKind {
    Text,
    Barcode1D,
    Qr,
    Image,
}

/// A variable zone with a content type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdpZone {
    pub zone: VariableZone,
    pub kind: ZoneKind,
}

/// CSV parse result: headers (in file order) + records.
pub type CsvData = (Vec<String>, Vec<HashMap<String, String>>);

/// Parse a CSV file into (headers, records). Pre-checks the file size against
/// `max_file_bytes` and caps the record count at `max_records` — both typed
/// `Error::Input`. Malformed CSV is also a typed error.
pub fn read_csv_records_with_headers(
    path: &Path,
    max_file_bytes: u64,
    max_records: usize,
) -> Result<CsvData> {
    let size = std::fs::metadata(path)?.len();
    if size > max_file_bytes {
        return Err(Error::Input(format!(
            "csv too large: {size} bytes > {max_file_bytes} limit"
        )));
    }
    let mut rdr = csv::Reader::from_path(path).map_err(|e| Error::Input(format!("csv open: {e}")))?;
    let headers: Vec<String> = rdr
        .headers()
        .map_err(|e| Error::Input(format!("csv headers: {e}")))?
        .iter()
        .map(|h| h.to_string())
        .collect();
    let mut out = Vec::new();
    for rec in rdr.records() {
        if out.len() >= max_records {
            return Err(Error::Input(format!(
                "csv record count exceeds cap {max_records}"
            )));
        }
        let rec = rec.map_err(|e| Error::Input(format!("csv record: {e}")))?;
        let mut map = HashMap::new();
        for (i, h) in headers.iter().enumerate() {
            map.insert(h.clone(), rec.get(i).unwrap_or("").to_string());
        }
        out.push(map);
    }
    Ok((headers, out))
}

/// Back-compat wrapper: records only, with generous default limits.
pub fn read_csv_records(path: &Path) -> Result<Vec<HashMap<String, String>>> {
    let (_, recs) = read_csv_records_with_headers(path, u64::MAX, usize::MAX)?;
    Ok(recs)
}

/// FNV-1a hash of file bytes — key for the static-art cache.
pub fn file_hash(path: &Path) -> Result<u64> {
    let bytes = std::fs::read(path)?;
    Ok(hash_bytes(&bytes))
}

pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Static-art cache: base raster keyed by content hash. Only re-rendered
/// when the source file changes.
pub struct StaticCache {
    pub key: Option<u64>,
    pub base: Option<Raster>,
}

impl StaticCache {
    pub fn new() -> Self {
        Self { key: None, base: None }
    }
    /// Return the cached base for `key`, or store `base` if the key changed.
    pub fn get_or_store(&mut self, key: u64, base: Raster) -> Raster {
        if self.key != Some(key) {
            self.key = Some(key);
            self.base = Some(base);
        }
        self.base.clone().expect("base stored")
    }
}

impl Default for StaticCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Merge one record into the base raster: clone base, render each zone.
pub fn render_record(base: &Raster, zones: &[VdpZone], record: &HashMap<String, String>) -> Raster {
    let mut out = base.clone();
    for z in zones {
        let val = record.get(&z.zone.field).cloned().unwrap_or_default();
        render_zone(&mut out, z, &val);
    }
    out
}

fn render_zone(raster: &mut Raster, z: &VdpZone, val: &str) {
    let zz = &z.zone;
    // clear zone to white in all planes (saturating zone bounds)
    fill_zone_rect(raster, zz, 0);
    match z.kind {
        ZoneKind::Text => {
            crate::marks::draw_text_5x7(raster, val, zz.x + 2, zz.y + 2, 255);
        }
        ZoneKind::Barcode1D => {
            // deterministic pseudo Code-39-style bars from the value bytes;
            // saturating bounds (a zone with height < 2 must not underflow)
            let bar_y0 = zz.y.saturating_add(2).min(raster.height);
            let bar_y1 = zz.y.saturating_add(zz.height.saturating_sub(2)).min(raster.height);
            let zx1 = zz.x.saturating_add(zz.width); // unclamped for the break check
            let mut x = zz.x.saturating_add(2);
            for (bi, &b) in val.as_bytes().iter().enumerate() {
                let w = 1 + (b as u32 % 3);
                if bi % 2 == 0 && bar_y1 > bar_y0 {
                    for yy in bar_y0..bar_y1 {
                        for xx in x..(x + w).min(raster.width) {
                            let i = (yy * raster.width + xx) as usize;
                            for plane in &mut raster.planes {
                                plane.data[i] = 255;
                            }
                        }
                    }
                }
                x = x.saturating_add(w + 1);
                if x >= zx1 {
                    break;
                }
            }
        }
        ZoneKind::Qr => {
            // deterministic pseudo-QR finder-pattern style block (not a real
            // QR symbol — reported limitation)
            let n = 7u32;
            let ox = zz.x + 2;
            let oy = zz.y + 2;
            for yy in 0..n {
                for xx in 0..n {
                    let edge = xx == 0 || yy == 0 || xx == n - 1 || yy == n - 1;
                    let core = (2..=4).contains(&xx) && (2..=4).contains(&yy);
                    let data = (xx * 31 + yy * 17 + val.len() as u32) % 2 == 0;
                    if edge || core || data {
                        let px = ox + xx;
                        let py = oy + yy;
                        if px < raster.width && py < raster.height {
                            let i = (py * raster.width + px) as usize;
                            for plane in &mut raster.planes {
                                plane.data[i] = 255;
                            }
                        }
                    }
                }
            }
        }
        ZoneKind::Image => {
            // image placeholder: deterministic gradient keyed by the value hash
            let h = hash_bytes(val.as_bytes());
            for y in zz.y..(zz.y + zz.height).min(raster.height) {
                for x in zz.x..(zz.x + zz.width).min(raster.width) {
                    let i = (y * raster.width + x) as usize;
                    let v = ((h >> ((x + y) % 32)) as u8).wrapping_add((x ^ y) as u8);
                    for plane in &mut raster.planes {
                        plane.data[i] = v;
                    }
                }
            }
        }
    }
}

/// Render all records in parallel with rayon. The static base is shared via
/// `Arc` — only the per-record output page (and its zones) is materialized
/// per record, the base raster is cloned once into the cache, not per record
/// by the caller.
pub fn render_records_parallel(
    base: &std::sync::Arc<Raster>,
    zones: &[VdpZone],
    records: &[HashMap<String, String>],
) -> Vec<Raster> {
    records
        .par_iter()
        .map(|rec| render_record(base, zones, rec))
        .collect()
}

use rayon::prelude::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    #[test]
    fn zone_pixels_are_stamped() {
        let mut r = Raster {
            width: 4,
            height: 4,
            profile: ColorProfile::Rgb,
            planes: vec![Plane {
                name: "R".into(),
                data: vec![0; 16],
            }],
        };
        apply_zones(&mut r, &[VariableZone { x: 1, y: 1, width: 2, height: 2, field: "name".into() }]);
        assert_eq!(r.planes[0].data[5], 128);
        assert_eq!(r.planes[0].data[0], 0);
    }
}

#[cfg(test)]
mod phase6_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn base(w: u32, h: u32) -> Raster {
        Raster {
            width: w,
            height: h,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "K".into(), data: vec![7u8; (w * h) as usize] }],
        }
    }

    fn zones() -> Vec<VdpZone> {
        vec![
            VdpZone { zone: VariableZone { x: 2, y: 2, width: 60, height: 9, field: "name".into() }, kind: ZoneKind::Text },
            VdpZone { zone: VariableZone { x: 2, y: 14, width: 60, height: 10, field: "code".into() }, kind: ZoneKind::Barcode1D },
            VdpZone { zone: VariableZone { x: 70, y: 2, width: 9, height: 9, field: "qr".into() }, kind: ZoneKind::Qr },
        ]
    }

    #[test]
    fn hundred_records_hundred_differing_pages_static_identical() {
        let b = base(90, 30);
        let zs = zones();
        let records: Vec<HashMap<String, String>> = (0..100)
            .map(|i| {
                let mut m = HashMap::new();
                m.insert("name".into(), format!("REC-{i:03}"));
                m.insert("code".into(), format!("{i}"));
                m.insert("qr".into(), format!("q{i}"));
                m
            })
            .collect();
        let pages = render_records_parallel(&std::sync::Arc::new(b.clone()), &zs, &records);
        assert_eq!(pages.len(), 100);
        // all pages differ from each other
        for i in 1..pages.len() {
            assert_ne!(pages[0].planes[0].data, pages[i].planes[0].data, "page {i} differs");
        }
        // static region (row 25..30, outside all zones) identical across pages
        for p in &pages {
            let stat: Vec<u8> = p.planes[0].data[25 * 90..30 * 90].to_vec();
            assert_eq!(stat, vec![7u8; 5 * 90], "static region identical");
        }
    }

    #[test]
    fn csv_parse_and_typed_errors() {
        let dir = std::env::temp_dir().join(format!("rip_p6_csv_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("ok.csv");
        std::fs::write(&good, "name,code\nALPHA,1\nBETA,2\n").unwrap();
        let recs = read_csv_records(&good).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0]["name"], "ALPHA");
        let bad = dir.join("bad.csv");
        std::fs::write(&bad, "name,code\n\"unterminated,1\n").unwrap();
        let err = read_csv_records(&bad).unwrap_err();
        assert!(matches!(err, Error::Input(_)), "typed error: {err}");
        let missing = dir.join("nope.csv");
        assert!(matches!(read_csv_records(&missing).unwrap_err(), Error::Io(_) | Error::Input(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn static_cache_reuses_base() {
        let mut cache = StaticCache::new();
        let b = base(8, 8);
        let k = hash_bytes(b"art");
        let r1 = cache.get_or_store(k, b.clone());
        let r2 = cache.get_or_store(k, base(4, 4)); // same key: must NOT replace
        assert_eq!(r1, r2);
        assert_eq!(r2.width, 8);
    }
}

#[cfg(test)]
mod reviewer_tests {
    use super::*;

    #[test]
    fn oversized_csv_rejected_typed() {
        let dir = std::env::temp_dir().join(format!("rip_rv_csv_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("big.csv");
        std::fs::write(&p, "a,b\n1,2\n").unwrap();
        let err = read_csv_records_with_headers(&p, 2, 100).unwrap_err();
        assert!(matches!(err, Error::Input(_)) && err.to_string().contains("too large"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_count_capped_typed() {
        let dir = std::env::temp_dir().join(format!("rip_rv_cap_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("many.csv");
        let mut s = String::from("a\n");
        for i in 0..50 {
            s.push_str(&format!("{i}\n"));
        }
        std::fs::write(&p, s).unwrap();
        let err = read_csv_records_with_headers(&p, u64::MAX, 10).unwrap_err();
        assert!(matches!(err, Error::Input(_)) && err.to_string().contains("cap"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headers_in_file_order_deterministic() {
        let dir = std::env::temp_dir().join(format!("rip_rv_hdr_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("h.csv");
        std::fs::write(&p, "zeta,alpha,mid\n1,2,3\n").unwrap();
        let (h1, _) = read_csv_records_with_headers(&p, u64::MAX, 100).unwrap();
        let (h2, _) = read_csv_records_with_headers(&p, u64::MAX, 100).unwrap();
        assert_eq!(h1, vec!["zeta", "alpha", "mid"], "file order, not hash order");
        assert_eq!(h1, h2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod round6_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    #[test]
    fn barcode_zone_height_below_2_no_panic() {
        let r = Raster {
            width: 40,
            height: 4,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "K".into(), data: vec![0u8; 160] }],
        };
        let z = VdpZone {
            zone: VariableZone { x: 2, y: 1, width: 30, height: 1, field: "code".into() },
            kind: ZoneKind::Barcode1D,
        };
        let mut rec = HashMap::new();
        rec.insert("code".to_string(), "ABC123".to_string());
        let out = render_record(&r, &[z], &rec);
        assert_eq!((out.width, out.height), (40, 4));
    }
}
