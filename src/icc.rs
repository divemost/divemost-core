//! Pure-Rust ICC engine (rip-icc, in-crate): ICC v2/v4 profile parsing and
//! transform building. MVP coverage: header + tag table, RGB matrix/TRC
//! profiles (rXYZ/gXYZ/bXYZ + rTRC/gTRC/bTRC, curv and para), A2B0/B2A0
//! CLUTs (mft1/mft2) with tetrahedral interpolation, rendering intents,
//! and an ICC writer for matrix/TRC profiles. Full v4/DeviceLink is Phase 3.
//! All code here is original pure Rust; this crate is GPL-3.0-only and its
//! dependencies are MIT/Apache-compatible.

use std::collections::HashMap;

use crate::color::Transform;
use crate::error::{Error, Result};

/// ICC rendering intents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderingIntent {
    #[default]
    Perceptual = 0,
    RelativeColorimetric = 1,
    Saturation = 2,
    AbsoluteColorimetric = 3,
}

impl RenderingIntent {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::RelativeColorimetric,
            2 => Self::Saturation,
            3 => Self::AbsoluteColorimetric,
            _ => Self::Perceptual,
        }
    }
}

const SIG_XYZ: u32 = u32::from_be_bytes(*b"XYZ ");
const SIG_CURV: u32 = u32::from_be_bytes(*b"curv");
const SIG_PARA: u32 = u32::from_be_bytes(*b"para");
const SIG_MFT1: u32 = u32::from_be_bytes(*b"mft1");
const SIG_MFT2: u32 = u32::from_be_bytes(*b"mft2");
const SIG_A2B0: u32 = u32::from_be_bytes(*b"A2B0");
const SIG_B2A0: u32 = u32::from_be_bytes(*b"B2A0");
const SIG_RGB: u32 = u32::from_be_bytes(*b"RGB ");
const SIG_CMYK: u32 = u32::from_be_bytes(*b"CMYK");

fn s15f16(b: &[u8]) -> f64 {
    i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64 / 65536.0
}

fn read_u32(b: &[u8], off: usize) -> Result<u32> {
    b.get(off..off + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| Error::Color("truncated ICC data".into()))
}

fn read_u16(b: &[u8], off: usize) -> Result<u16> {
    b.get(off..off + 2)
        .map(|s| u16::from_be_bytes([s[0], s[1]]))
        .ok_or_else(|| Error::Color("truncated ICC data".into()))
}

fn read_sig(b: &[u8], off: usize) -> Result<u32> {
    read_u32(b, off)
}

/// Parsed ICC profile: header fields plus raw tag data.
#[derive(Debug, Clone)]
pub struct IccProfile {
    pub version: u32,
    pub device_class: u32,
    pub color_space: u32,
    pub pcs: u32,
    pub intent: u32,
    pub tags: HashMap<u32, Vec<u8>>,
}

const SIG_LINK: u32 = u32::from_be_bytes(*b"link");

impl IccProfile {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 132 {
            return Err(Error::Color("ICC profile too small".into()));
        }
        if read_sig(bytes, 36)? != u32::from_be_bytes(*b"acsp") {
            return Err(Error::Color("missing 'acsp' signature".into()));
        }
        let version = read_u32(bytes, 8)?;
        let device_class = read_u32(bytes, 12)?;
        let color_space = read_u32(bytes, 16)?;
        let pcs = read_u32(bytes, 20)?;
        let intent = read_u32(bytes, 64)?;
        let count = read_u32(bytes, 128)? as usize;
        let mut tags = HashMap::new();
        for i in 0..count {
            let base = 132 + i * 12;
            let sig = read_u32(bytes, base)?;
            let off = read_u32(bytes, base + 4)? as usize;
            let size = read_u32(bytes, base + 8)? as usize;
            let data = bytes
                .get(off..off + size)
                .ok_or_else(|| Error::Color("tag data out of bounds".into()))?
                .to_vec();
            tags.insert(sig, data);
        }
        Ok(Self {
            version,
            device_class,
            color_space,
            pcs,
            intent,
            tags,
        })
    }

    pub fn is_devicelink(&self) -> bool {
        self.device_class == SIG_LINK
    }

    pub fn channel_count(&self) -> usize {
        match self.color_space {
            SIG_RGB => 3,
            SIG_CMYK => 4,
            // N-channel: derive from B2A0/A2B0 CLUT output/input channel byte.
            _ => {
                for tag in [SIG_B2A0, SIG_A2B0] {
                    if let Some(d) = self.tags.get(&tag) {
                        if d.len() > 9 {
                            return d[9] as usize; // mft1/mft2 outChan (B2A0) or inChan (A2B0)
                        }
                    }
                }
                0
            }
        }
    }

    fn xyz_tag(&self, sig: u32) -> Option<[f64; 3]> {
        let d = self.tags.get(&sig)?;
        if read_sig(d, 0).ok()? != SIG_XYZ || d.len() < 20 {
            return None;
        }
        Some([s15f16(&d[8..12]), s15f16(&d[12..16]), s15f16(&d[16..20])])
    }

    /// TRC curve as a lookup of 256 entries (linearized 0..1), or None.
    fn trc(&self, sig: u32) -> Option<Vec<f64>> {
        let d = self.tags.get(&sig)?;
        match read_sig(d, 0).ok()? {
            SIG_CURV => {
                let count = read_u32(d, 8).ok()?;
                if count == 0 {
                    return Some((0..=255).map(|i| i as f64 / 255.0).collect());
                }
                if count == 1 {
                    let g = u16::from_be_bytes([d[12], d[13]]) as f64 / 256.0;
                    return Some((0..=255).map(|i| (i as f64 / 255.0).powf(g)).collect());
                }
                let vals: Vec<f64> = (0..count)
                    .map(|i| read_u16(d, 12 + i as usize * 2).map(|v| v as f64 / 65535.0))
                    .collect::<Result<_>>()
                    .ok()?;
                // resample to 256
                Some(
                    (0..=255)
                        .map(|i| {
                            let x = i as f64 / 255.0 * (count - 1) as f64;
                            let j = (x.floor() as usize).min(count as usize - 2);
                            let t = x - j as f64;
                            vals[j] * (1.0 - t) + vals[j + 1] * t
                        })
                        .collect(),
                )
            }
            SIG_PARA => {
                let ftype = read_u16(d, 8).ok()?;
                let g = s15f16(d.get(12..16)?);
                let (a, b, c, dd) = match ftype {
                    0 => (1.0, 0.0, 0.0, 0.0),
                    1 => (s15f16(d.get(16..20)?), s15f16(d.get(20..24)?), 0.0, 0.0),
                    2 => (
                        s15f16(d.get(16..20)?),
                        s15f16(d.get(20..24)?),
                        s15f16(d.get(24..28)?),
                        0.0,
                    ),
                    3 => (
                        s15f16(d.get(16..20)?),
                        s15f16(d.get(20..24)?),
                        s15f16(d.get(24..28)?),
                        s15f16(d.get(28..32)?),
                    ),
                    4 => (
                        s15f16(d.get(16..20)?),
                        s15f16(d.get(20..24)?),
                        s15f16(d.get(24..28)?),
                        s15f16(d.get(28..32)?),
                    ),
                    _ => return None,
                };
                let f = move |x: f64| -> f64 {
                    match ftype {
                        0 => x.powf(g),
                        1 => {
                            if x >= -b / a { (a * x + b).powf(g) } else { 0.0 }
                        }
                        2 => {
                            if x >= -b / a {
                                (a * x + b).powf(g) + c
                            } else {
                                c
                            }
                        }
                        3 => {
                            if x >= dd {
                                (a * x + b).powf(g) + c
                            } else {
                                c
                            }
                        }
                        4 => {
                            if x >= dd {
                                (a * x + b).powf(g) + c
                            } else {
                                // ICC spec: below-threshold segment is c*x + d
                                c * x + dd
                            }
                        }
                        _ => x,
                    }
                };
                Some((0..=255).map(|i| f(i as f64 / 255.0)).collect())
            }
            _ => None,
        }
    }

    /// RGB -> XYZ matrix (rows rXYZ, gXYZ, bXYZ), if this is a matrix profile.
    fn rgb_matrix(&self) -> Option<[[f64; 3]; 3]> {
        let r = self.xyz_tag(u32::from_be_bytes(*b"rXYZ"))?;
        let g = self.xyz_tag(u32::from_be_bytes(*b"gXYZ"))?;
        let b = self.xyz_tag(u32::from_be_bytes(*b"bXYZ"))?;
        Some([r, g, b])
    }

    fn rgb_trcs(&self) -> Option<[Vec<f64>; 3]> {
        Some([
            self.trc(u32::from_be_bytes(*b"rTRC"))?,
            self.trc(u32::from_be_bytes(*b"gTRC"))?,
            self.trc(u32::from_be_bytes(*b"bTRC"))?,
        ])
    }
}

/// A parsed mft1/mft2 CLUT tag.
struct Clut {
    in_chan: usize,
    out_chan: usize,
    grid: u8,
    input_tables: Vec<Vec<f64>>, // in_chan x 256
    clut: Vec<f64>,              // grid^in_chan * out_chan, normalized
    output_tables: Vec<Vec<f64>>,
}

impl Clut {
    fn parse(d: &[u8]) -> Result<Self> {
        let sig = read_sig(d, 0)?;
        let sixteen_bit = sig == SIG_MFT2;
        if sig != SIG_MFT1 && sig != SIG_MFT2 {
            return Err(Error::Color("not an mft1/mft2 tag".into()));
        }
        let in_chan = *d.get(8).ok_or_else(|| Error::Color("truncated clut header".into()))? as usize;
        let out_chan = *d.get(9).ok_or_else(|| Error::Color("truncated clut header".into()))? as usize;
        let grid = *d.get(10).ok_or_else(|| Error::Color("truncated clut header".into()))?;
        if in_chan == 0 || in_chan > 16 || out_chan == 0 || out_chan > 16 {
            return Err(Error::Color("clut channel count out of range".into()));
        }
        if grid < 2 {
            return Err(Error::Color("clut grid points out of range".into()));
        }
        // layout: [0..4 sig][4..8 reserved][8 in][9 out][10 grid][11 pad]
        //         matrix 9 * s15Fixed16 (36 bytes) at 12..48
        //         input tables 256 * in_chan * (2 or 1 bytes) at 48
        //         clut grid^in * out_chan * (2 or 1)
        //         output tables 256 * out_chan * (2 or 1)
        let bps = if sixteen_bit { 2 } else { 1 };
        let mut pos = 48usize;
        let read_table = |pos: &mut usize| -> Result<Vec<f64>> {
            let mut t = Vec::with_capacity(256);
            for _ in 0..256 {
                let v = if sixteen_bit {
                    read_u16(d, *pos)? as f64 / 65535.0
                } else {
                    *d.get(*pos).ok_or_else(|| Error::Color("clut oob".into()))? as f64 / 255.0
                };
                *pos += bps;
                t.push(v);
            }
            Ok(t)
        };
        let mut input_tables = Vec::with_capacity(in_chan);
        for _ in 0..in_chan {
            input_tables.push(read_table(&mut pos)?);
        }
        let ncell = (grid as usize)
            .checked_pow(in_chan as u32)
            .and_then(|n| n.checked_mul(out_chan))
            .ok_or_else(|| Error::Color("clut size overflow".into()))?;
        if ncell > 1 << 24 {
            return Err(Error::Color("clut too large".into()));
        }
        // reject CLUTs that claim more cells than the tag actually holds
        if ncell.checked_mul(bps).is_none_or(|need| need > d.len().saturating_sub(pos)) {
            return Err(Error::Color("clut exceeds tag bytes".into()));
        }
        let mut clut = Vec::with_capacity(ncell);
        for _ in 0..ncell {
            let v = if sixteen_bit {
                read_u16(d, pos)? as f64 / 65535.0
            } else {
                *d.get(pos).ok_or_else(|| Error::Color("clut oob".into()))? as f64 / 255.0
            };
            pos += bps;
            clut.push(v);
        }
        let mut output_tables = Vec::with_capacity(out_chan);
        for _ in 0..out_chan {
            output_tables.push(read_table(&mut pos)?);
        }
        Ok(Self {
            in_chan,
            out_chan,
            grid,
            input_tables,
            clut,
            output_tables,
        })
    }

    /// Tetrahedral interpolation of the CLUT at normalized input `x` (len in_chan).
    fn eval(&self, x: &[f64]) -> Vec<f64> {
        let g = self.grid as usize;
        let in_chan = self.in_chan;
        // scale to grid coordinates
        let mut coords = Vec::with_capacity(in_chan);
        for (i, &v) in x.iter().enumerate() {
            let t = self.input_tables[i][((v.clamp(0.0, 1.0) * 255.0).round() as usize).min(255)];
            coords.push(t * (g - 1) as f64);
        }
        // find cell corner indices
        let mut lo = vec![0usize; in_chan];
        let mut frac = vec![0.0f64; in_chan];
        for i in 0..in_chan {
            let c = coords[i];
            lo[i] = (c.floor() as usize).min(g - 2);
            frac[i] = (c - lo[i] as f64).clamp(0.0, 1.0);
        }
        // tetrahedral: order channels by descending fraction
        let mut order: Vec<usize> = (0..in_chan).collect();
        order.sort_by(|&a, &b| frac[b].partial_cmp(&frac[a]).unwrap_or(std::cmp::Ordering::Equal));
        // vertices of the simplex
        let mut simplex: Vec<Vec<usize>> = Vec::new();
        let mut cur = lo.clone();
        simplex.push(cur.clone());
        for &ch in &order {
            cur[ch] += 1;
            simplex.push(cur.clone());
        }
        // barycentric weights (channels sorted by descending fraction):
        // w0 = 1 - f0, wk = f_{k-1} - f_k, w_last = f_last
        let mut w = vec![0.0f64; in_chan + 1];
        w[0] = 1.0 - frac[order[0]];
        for k in 1..in_chan {
            w[k] = frac[order[k - 1]] - frac[order[k]];
        }
        w[in_chan] = frac[order[in_chan - 1]];
        let mut out = vec![0.0f64; self.out_chan];
        for (vi, vertex) in simplex.iter().enumerate() {
            // linear index into clut (row-major over in_chan dims, last dim fastest)
            let mut idx = 0usize;
            for &c in vertex.iter() {
                idx = idx * g + c;
            }
            for (o, out_v) in out.iter_mut().enumerate() {
                *out_v += w[vi] * self.clut[idx * self.out_chan + o];
            }
        }
        // output tables
        for (o, out_v) in out.iter_mut().enumerate() {
            let v = (*out_v).clamp(0.0, 1.0);
            *out_v = self.output_tables[o][((v * 255.0).round() as usize).min(255)];
        }
        out
    }
}

// sRGB D65 matrix and Lab conversion (PCS is D50 in ICC; approximate with
// Bradford adaptation — sufficient for MVP).
fn rgb_to_xyz_d65(r: f64, g: f64, b: f64) -> [f64; 3] {
    // sRGB linear -> XYZ(D65)
    [
        0.4124 * r + 0.3576 * g + 0.1805 * b,
        0.2126 * r + 0.7152 * g + 0.0722 * b,
        0.0193 * r + 0.1192 * g + 0.9505 * b,
    ]
}

fn xyz_d65_to_d50(xyz: [f64; 3]) -> [f64; 3] {
    // Bradford adaptation D65 -> D50
    let m = [
        [0.9555766, -0.0230393, 0.0631636],
        [-0.0282895, 1.0099416, 0.0210077],
        [0.0122982, -0.0204830, 1.3299098],
    ];
    [
        m[0][0] * xyz[0] + m[0][1] * xyz[1] + m[0][2] * xyz[2],
        m[1][0] * xyz[0] + m[1][1] * xyz[1] + m[1][2] * xyz[2],
        m[2][0] * xyz[0] + m[2][1] * xyz[1] + m[2][2] * xyz[2],
    ]
}

fn xyz_to_lab(xyz: [f64; 3]) -> [f64; 3] {
    let wp = [0.9642, 1.0, 0.8249]; // D50
    let f = |t: f64| {
        if t > 0.008856 {
            t.powf(1.0 / 3.0)
        } else {
            7.787 * t + 16.0 / 116.0
        }
    };
    let (fx, fy, fz) = (f(xyz[0] / wp[0]), f(xyz[1] / wp[1]), f(xyz[2] / wp[2]));
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

/// A named spot (brand) ink: an extra output plane beyond CMYK with a tint
/// scale applied to its values.
#[derive(Debug, Clone, PartialEq)]
pub struct SpotInk {
    pub name: String,
    /// Tint multiplier 0..=1 applied to the plane values.
    pub tint: f64,
}

/// An ICC-backed RGB -> N-channel transform built from a parsed profile.
pub struct IccTransform {
    profile: IccProfile,
    channels: usize,
    names: Vec<String>,
    spots: Vec<SpotInk>,
    intent: RenderingIntent,
}

impl IccTransform {
    pub fn from_profile_bytes(profile: &[u8], intent: RenderingIntent) -> Result<Self> {
        let p = IccProfile::parse(profile)?;
        let channels = if p.is_devicelink() {
            // DeviceLink: output channel count comes from A2B0's out_chan.
            p.tags
                .get(&SIG_A2B0)
                .and_then(|d| d.get(9).copied())
                .map(|n| n as usize)
                .ok_or_else(|| Error::Color("DeviceLink without A2B0".into()))?
        } else {
            p.channel_count()
        };
        if channels == 0 || channels > 16 {
            return Err(Error::Color(format!(
                "unsupported output channel count: {channels}"
            )));
        }
        let names = default_channel_names(channels);
        Ok(Self {
            profile: p,
            channels,
            names,
            spots: Vec::new(),
            intent,
        })
    }

    pub fn from_profile_path(path: &std::path::Path, intent: RenderingIntent) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        Self::from_profile_bytes(&bytes, intent)
    }

    pub fn intent(&self) -> RenderingIntent {
        self.intent
    }

    /// Attach named spot inks to the extra channels (index 4+).
    pub fn with_spots(mut self, spots: Vec<SpotInk>) -> Self {
        for (i, spot) in spots.iter().enumerate() {
            if 4 + i < self.names.len() {
                self.names[4 + i] = spot.name.clone();
            }
        }
        self.spots = spots;
        self
    }

    pub fn spots(&self) -> &[SpotInk] {
        &self.spots
    }

    /// Apply spot tint scaling to a raw output pixel.
    fn apply_spots(&self, px: Vec<u8>) -> Vec<u8> {
        let mut px = px;
        for (i, spot) in self.spots.iter().enumerate() {
            let ch = 4 + i;
            if ch < px.len() {
                px[ch] = (px[ch] as f64 * spot.tint.clamp(0.0, 1.0)).round() as u8;
            }
        }
        px
    }
}

impl Transform for IccTransform {
    fn channels(&self) -> usize {
        self.channels
    }

    fn channel_names(&self) -> Vec<String> {
        self.names.clone()
    }

    fn transform_pixel(&self, r: u8, g: u8, b: u8) -> Vec<u8> {
        // DeviceLink: A2B0 is a direct device->device transform; feed the
        // normalized RGB straight into the CLUT.
        if self.profile.is_devicelink() {
            if let Some(a2b0) = self.profile.tags.get(&SIG_A2B0) {
                if let Ok(clut) = Clut::parse(a2b0) {
                    let v = clut.eval(&[
                        r as f64 / 255.0,
                        g as f64 / 255.0,
                        b as f64 / 255.0,
                    ]);
                    return self.apply_spots(
                        v.iter().map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8).collect(),
                    );
                }
            }
        }
        // input: sRGB -> linear -> XYZ(D65) -> XYZ(D50) -> Lab (PCS)
        let lin = [
            srgb_decode(r as f64 / 255.0),
            srgb_decode(g as f64 / 255.0),
            srgb_decode(b as f64 / 255.0),
        ];
        let xyz65 = rgb_to_xyz_d65(lin[0], lin[1], lin[2]);
        let lab = xyz_to_lab(xyz_d65_to_d50(xyz65));

        if self.profile.color_space == SIG_RGB {
            // Matrix/TRC output profile: Lab -> XYZ(D50) -> XYZ(D65) -> linear RGB
            // -> inverse TRC -> output RGB. Approximate via direct matrix path:
            // treat PCS Lab as input to B2A0 if present, else invert matrix.
            if let Some(b2a0) = self.profile.tags.get(&SIG_B2A0) {
                if let Ok(clut) = Clut::parse(b2a0) {
                    let v = clut.eval(&[lab[0] / 100.0, (lab[1] + 128.0) / 255.0, (lab[2] + 128.0) / 255.0]);
                    return self.apply_spots(v.iter().map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8).collect());
                }
            }
            if let (Some(m), Some(trcs)) = (self.profile.rgb_matrix(), self.profile.rgb_trcs()) {
                // invert 3x3
                if let Some(inv) = invert3(m) {
                    let xyz50 = lab_to_xyz(lab);
                    let xyz65 = xyz_d50_to_d65(xyz50);
                    let mut lin_out = [0.0; 3];
                    for i in 0..3 {
                        lin_out[i] = inv[i][0] * xyz65[0] + inv[i][1] * xyz65[1] + inv[i][2] * xyz65[2];
                    }
                    return self.apply_spots((0..3)
                        .map(|i| {
                            let v = lin_out[i].clamp(0.0, 1.0);
                            // inverse TRC: find x such that trc(x) == v
                            let x = trcs[i]
                                .iter()
                                .enumerate()
                                .min_by(|a, b| {
                                    (a.1 - v)
                                        .abs()
                                        .partial_cmp(&(b.1 - v).abs())
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                })
                                .map(|(i, _)| i as f64 / 255.0)
                                .unwrap_or(0.0);
                            (srgb_encode(x) * 255.0).round() as u8
                        })
                        .collect());
                }
            }
            return self.apply_spots(vec![r, g, b]);
        }

        // N-channel output: use B2A0 (PCS -> device) when present.
        if let Some(b2a0) = self.profile.tags.get(&SIG_B2A0) {
            if let Ok(clut) = Clut::parse(b2a0) {
                let v = clut.eval(&[
                    lab[0] / 100.0,
                    (lab[1] + 128.0) / 255.0,
                    (lab[2] + 128.0) / 255.0,
                ]);
                return self.apply_spots(
                    v.iter()
                        .map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8)
                        .collect(),
                );
            }
        }
        // Fallback: naive CMYK of the input.
        let cmyk = crate::color::rgb_to_cmyk(r, g, b);
        let mut out = vec![0u8; self.channels];
        for (i, v) in cmyk.iter().enumerate() {
            if i < self.channels {
                out[i] = *v;
            }
        }
        for v in out.iter_mut().skip(4) {
            *v = cmyk[3] / 2;
        }
        self.apply_spots(out)
    }
}

fn srgb_decode(v: f64) -> f64 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn srgb_encode(v: f64) -> f64 {
    if v <= 0.0031308 {
        12.92 * v
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

fn xyz_d50_to_d65(xyz: [f64; 3]) -> [f64; 3] {
    let m = [
        [1.0478112, 0.0228866, -0.0501270],
        [0.0295424, 0.9904844, -0.0170491],
        [-0.0092345, 0.0150436, 0.7521316],
    ];
    [
        m[0][0] * xyz[0] + m[0][1] * xyz[1] + m[0][2] * xyz[2],
        m[1][0] * xyz[0] + m[1][1] * xyz[1] + m[1][2] * xyz[2],
        m[2][0] * xyz[0] + m[2][1] * xyz[1] + m[2][2] * xyz[2],
    ]
}

fn lab_to_xyz(lab: [f64; 3]) -> [f64; 3] {
    let wp = [0.9642, 1.0, 0.8249];
    let finv = |t: f64| {
        let t3 = t * t * t;
        if t3 > 0.008856 {
            t3
        } else {
            (t - 16.0 / 116.0) / 7.787
        }
    };
    let fy = (lab[0] + 16.0) / 116.0;
    let fx = fy + lab[1] / 500.0;
    let fz = fy - lab[2] / 200.0;
    [finv(fx) * wp[0], finv(fy) * wp[1], finv(fz) * wp[2]]
}

fn invert3(m: [[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if det.abs() < 1e-12 {
        return None;
    }
    let inv = 1.0 / det;
    Some([
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) * inv,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * inv,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * inv,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) * inv,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * inv,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * inv,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) * inv,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * inv,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * inv,
        ],
    ])
}

/// Conventional names for the first channels; extras are generic.
fn default_channel_names(channels: usize) -> Vec<String> {
    let base = ["C", "M", "Y", "K", "Lc", "Lm", "Lk", "X8"];
    (0..channels)
        .map(|i| {
            if i < base.len() {
                base[i].to_string()
            } else {
                format!("X{}", i + 1)
            }
        })
        .collect()
}

/// Channel count declared by profile bytes (header color space or CLUT).
pub fn profile_channel_count(profile: &[u8]) -> Result<usize> {
    let p = IccProfile::parse(profile)?;
    let n = p.channel_count();
    if n == 0 {
        return Err(Error::Color("unknown channel count".into()));
    }
    Ok(n)
}

// ---------------------------------------------------------------------------
// ICC writer: matrix/TRC RGB (or N-channel) profiles, v2. Used to synthesize
// test profiles without external tools.
// ---------------------------------------------------------------------------

fn f16s15(v: f64) -> [u8; 4] {
    ((v * 65536.0).round() as i32).to_be_bytes()
}

fn tag_xyz(x: f64, y: f64, z: f64) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"XYZ ");
    v.extend_from_slice(&[0; 4]);
    v.extend_from_slice(&f16s15(x));
    v.extend_from_slice(&f16s15(y));
    v.extend_from_slice(&f16s15(z));
    v
}

fn tag_curv_gamma(g: f64) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"curv");
    v.extend_from_slice(&[0; 4]);
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&((g * 256.0).round() as u16).to_be_bytes());
    v
}

/// Write a minimal ICC v2 matrix/TRC output profile for an RGB-like space
/// with the given per-channel TRC gamma (2.2 default). Deterministic bytes.
pub fn write_matrix_trc_profile(gamma: f64) -> Vec<u8> {
    // sRGB primaries, D65 white
    let tags: Vec<(u32, Vec<u8>)> = vec![
        (u32::from_be_bytes(*b"wtpt"), tag_xyz(0.9642, 1.0, 0.8249)),
        (u32::from_be_bytes(*b"rXYZ"), tag_xyz(0.4360, 0.2225, 0.0139)),
        (u32::from_be_bytes(*b"gXYZ"), tag_xyz(0.3851, 0.7169, 0.0971)),
        (u32::from_be_bytes(*b"bXYZ"), tag_xyz(0.1431, 0.0606, 0.7141)),
        (u32::from_be_bytes(*b"rTRC"), tag_curv_gamma(gamma)),
        (u32::from_be_bytes(*b"gTRC"), tag_curv_gamma(gamma)),
        (u32::from_be_bytes(*b"bTRC"), tag_curv_gamma(gamma)),
    ];
    let count = tags.len() as u32;
    let mut header = vec![0u8; 128];
    let total = (132 + tags.len() * 12 + tags.iter().map(|t| t.1.len()).sum::<usize>()) as u32;
    header[0..4].copy_from_slice(&total.to_be_bytes());
    header[8..12].copy_from_slice(&0x0210_0000u32.to_be_bytes()); // v2.1
    header[12..16].copy_from_slice(b"mntr");
    header[16..20].copy_from_slice(b"RGB ");
    header[20..24].copy_from_slice(b"XYZ ");
    header[36..40].copy_from_slice(b"acsp");
    let mut out = header;
    out.extend_from_slice(&count.to_be_bytes());
    let mut data_off = 132 + tags.len() * 12;
    for (sig, data) in &tags {
        out.extend_from_slice(&sig.to_be_bytes());
        out.extend_from_slice(&(data_off as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        data_off += data.len();
    }
    for (_, data) in &tags {
        out.extend_from_slice(data);
    }
    out
}

// ---------------------------------------------------------------------------
// CxF (X-4) spectral import: parse spectral reflectance per patch and convert
// to Lab under D50 via the standard 10nm illuminant table (coarse, MVP).
// ---------------------------------------------------------------------------

/// D50 illuminant, 380..=730 nm in 10 nm steps (CIE 1931 2-deg, 10nm).
pub const D50_10NM: [f64; 36] = [
    29.57, 33.88, 38.19, 42.49, 46.80, 51.03, 52.73, 57.05, 61.36, 61.49, 64.01, 68.21, 70.67,
    72.09, 74.35, 79.05, 80.21, 80.99, 82.75, 87.12, 87.88, 88.69, 89.80, 90.00, 90.98, 92.09,
    93.43, 94.10, 93.16, 93.99, 95.04, 95.79, 94.62, 95.40, 96.06, 96.42,
];
/// CIE 1931 2-deg color matching functions, 380..=730 nm 10nm.
const XBAR: [f64; 36] = [
    0.0014, 0.0042, 0.0143, 0.0435, 0.1344, 0.2839, 0.3483, 0.4771, 0.7721, 1.0480, 1.2064,
    1.3188, 1.3767, 1.3957, 1.3893, 1.3531, 1.3001, 1.2360, 1.1610, 1.0725, 0.9786, 0.8804,
    0.7830, 0.6891, 0.5986, 0.5096, 0.4268, 0.3523, 0.2868, 0.2309, 0.1846, 0.1470, 0.1163,
    0.0913, 0.0560, 0.0300,
];
const YBAR: [f64; 36] = [
    0.0000, 0.0001, 0.0004, 0.0012, 0.0039, 0.0116, 0.0168, 0.0232, 0.0435, 0.0776, 0.1210, 0.1770,
    0.2450, 0.3210, 0.3970, 0.4730, 0.5610, 0.6640, 0.7800, 0.9030, 0.9910, 1.0730, 1.1270,
    1.1790, 1.2290, 1.2870, 1.3470, 1.4000, 1.4470, 1.4850, 1.5210, 1.5540, 1.5830, 1.6070,
    1.6240, 1.6380,
];
const ZBAR: [f64; 36] = [
    0.0065, 0.0201, 0.0679, 0.2074, 0.6409, 1.3856, 1.6230, 1.6692, 1.7471, 1.7826, 1.7721, 1.7441,
    1.6692, 1.5281, 1.2876, 0.9777, 0.7721, 0.6129, 0.5029, 0.4073, 0.3275, 0.2546, 0.1930, 0.1420,
    0.0956, 0.0580, 0.0320, 0.0147, 0.0049, 0.0024, 0.0012, 0.0006, 0.0003, 0.0002, 0.0001,
    0.0000,
];
/// One CxF patch: name + spectral reflectance (380..730nm, 10nm steps).
#[derive(Debug, Clone, PartialEq)]
pub struct CxfPatch {
    pub name: String,
    pub reflectance: Vec<f64>,
    pub lab: [f64; 3],
}

/// Parse a minimal CxF/X-4 document: extracts each <Sample>/<SpectralData>
/// (or <Spectral>) block's reflectance values and its Id/Name.
pub fn parse_cxf(xml: &str) -> Result<Vec<CxfPatch>> {
    let mut patches = Vec::new();
    let mut rest = xml;
    while let Some(pos) = rest.find("<Spectral") {
        let after = &rest[pos..];
        let end = after
            .find("</Spectral")
            .ok_or_else(|| Error::Color("unterminated Spectral tag in CxF".into()))?;
        let block = &after[..end];
        // name: nearest preceding Name= or Id=
        let before = &rest[..pos];
        let name = before
            .rfind("Name=\"")
            .or_else(|| before.rfind("Id=\""))
            .and_then(|i| before[i..].split('"').nth(1))
            .unwrap_or("unnamed")
            .to_string();
        // reflectance values: numbers inside <Values>...</Values> only
        let values = block
            .find("<Values>")
            .and_then(|i| block[i..].find("</Values>").map(|j| &block[i + 8..i + j]))
            .unwrap_or(block);
        let nums: Vec<f64> = values
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter_map(|t| t.trim().parse::<f64>().ok())
            .collect();
        if nums.is_empty() {
            return Err(Error::Color("CxF spectral block has no values".into()));
        }
        let lab = reflectance_to_lab(&nums);
        patches.push(CxfPatch {
            name,
            reflectance: nums,
            lab,
        });
        rest = &after[end..];
    }
    if patches.is_empty() {
        return Err(Error::Color("no spectral data found in CxF".into()));
    }
    Ok(patches)
}

/// Convert spectral reflectance (10nm steps, 380..730) to CIE Lab (D50/2deg).
pub fn reflectance_to_lab(refl: &[f64]) -> [f64; 3] {
    let n = refl.len().min(36);
    let mut x = 0.0;
    let mut y = 0.0;
    let mut z = 0.0;
    for i in 0..n {
        x += XBAR[i] * D50_10NM[i] * refl[i];
        y += YBAR[i] * D50_10NM[i] * refl[i];
        z += ZBAR[i] * D50_10NM[i] * refl[i];
    }
    let k = 100.0 / (YBAR.iter().zip(D50_10NM.iter()).map(|(a, b)| a * b).sum::<f64>());
    xyz_to_lab([x * k, y * k, z * k])
}

/// CIEDE2000 color difference between two Lab values (standard formula).
pub fn ciede2000(l1: f64, a1: f64, b1: f64, l2: f64, a2: f64, b2: f64) -> f64 {
    let avg_l = (l1 + l2) / 2.0;
    let c1 = (a1 * a1 + b1 * b1).sqrt();
    let c2 = (a2 * a2 + b2 * b2).sqrt();
    let avg_c = (c1 + c2) / 2.0;
    let g = 0.5 * (1.0 - (avg_c.powi(7) / (avg_c.powi(7) + 25f64.powi(7))).sqrt());
    let a1p = a1 * (1.0 + g);
    let a2p = a2 * (1.0 + g);
    let c1p = (a1p * a1p + b1 * b1).sqrt();
    let c2p = (a2p * a2p + b2 * b2).sqrt();
    let avg_cp = (c1p + c2p) / 2.0;
    let h1p = if c1p == 0.0 {
        0.0
    } else {
        b1.atan2(a1p).to_degrees().rem_euclid(360.0)
    };
    let h2p = if c2p == 0.0 {
        0.0
    } else {
        b2.atan2(a2p).to_degrees().rem_euclid(360.0)
    };
    let d_lp = l2 - l1;
    let d_cp = c2p - c1p;
    let d_hp = if c1p * c2p == 0.0 {
        0.0
    } else {
        let mut d = h2p - h1p;
        if d.abs() > 180.0 {
            d += if d > 0.0 { -360.0 } else { 360.0 };
        }
        // chroma-weighted: dH' = 2*sqrt(C1'C2')*sin(dh/2)
        2.0 * (c1p * c2p).sqrt() * (d.to_radians() / 2.0).sin()
    };
    let avg_hp = if c1p * c2p == 0.0 {
        h1p + h2p
    } else {
        let s = h1p + h2p;
        if (h1p - h2p).abs() > 180.0 {
            if s < 360.0 {
                (s + 360.0) / 2.0
            } else {
                (s - 360.0) / 2.0
            }
        } else {
            s / 2.0
        }
    };
    let t = 1.0 - 0.17 * (avg_hp - 30.0).to_radians().cos()
        + 0.24 * (2.0 * avg_hp).to_radians().cos()
        + 0.32 * (3.0 * avg_hp + 6.0).to_radians().cos()
        - 0.20 * (4.0 * avg_hp - 63.0).to_radians().cos();
    let d_theta = 30.0 * (-((avg_hp - 275.0) / 25.0).powi(2)).exp();
    let rc = 2.0 * (avg_cp.powi(7) / (avg_cp.powi(7) + 25f64.powi(7))).sqrt();
    let sl = 1.0 + 0.015 * (avg_l - 50.0).powi(2) / (20.0 + (avg_l - 50.0).powi(2)).sqrt();
    let sc = 1.0 + 0.045 * avg_cp;
    let sh = 1.0 + 0.015 * avg_cp * t;
    let rt = -rc * (2.0 * d_theta).to_radians().sin();
    ((d_lp / sl).powi(2) + (d_cp / sc).powi(2) + (d_hp / sh).powi(2)
        + rt * (d_cp / sc) * (d_hp / sh))
    .sqrt()
}

/// Write a minimal ICC v2 DeviceLink profile with an A2B0 mft2 CLUT mapping
/// `in_chan` normalized inputs to `out_chan` outputs via `clut_fn`.
/// Deterministic bytes; used for round-trip tests.
pub fn write_devicelink_profile(
    in_chan: u8,
    out_chan: u8,
    grid: u8,
    clut_fn: &dyn Fn(&[f64]) -> Vec<f64>,
) -> Result<Vec<u8>> {
    if in_chan == 0 || in_chan > 16 || out_chan == 0 || out_chan > 16 || grid < 2 {
        return Err(Error::Color("devicelink clut params out of range".into()));
    }
    // A2B0 mft2 body
    let mut a2b0 = Vec::new();
    a2b0.extend_from_slice(b"mft2");
    a2b0.extend_from_slice(&[0; 4]);
    a2b0.push(in_chan);
    a2b0.push(out_chan);
    a2b0.push(grid);
    a2b0.push(0);
    a2b0.extend_from_slice(&[0u8; 36]); // identity matrix (unused for link eval)
    for i in 0..in_chan as usize * 256 {
        a2b0.extend_from_slice(&(((i % 256) * 257) as u16).to_be_bytes());
    }
    let ncell = (grid as usize)
        .checked_pow(in_chan as u32)
        .ok_or_else(|| Error::Color("devicelink clut size overflow".into()))?;
    if ncell > 1 << 24 {
        return Err(Error::Color("devicelink clut too large".into()));
    }
    for cell in 0..ncell {
        let mut coords = Vec::with_capacity(in_chan as usize);
        let mut c = cell;
        for _ in 0..in_chan {
            coords.push((c % grid as usize) as f64 / (grid as usize - 1).max(1) as f64);
            c /= grid as usize;
        }
        coords.reverse();
        let vals = clut_fn(&coords);
        for v in vals {
            a2b0.extend_from_slice(&((v.clamp(0.0, 1.0) * 65535.0).round() as u16).to_be_bytes());
        }
    }
    for i in 0..out_chan as usize * 256 {
        a2b0.extend_from_slice(&(((i % 256) * 257) as u16).to_be_bytes());
    }
    let tags: Vec<(u32, Vec<u8>)> = vec![(SIG_A2B0, a2b0)];
    let count = tags.len() as u32;
    let mut header = vec![0u8; 128];
    let total = (132 + tags.len() * 12 + tags.iter().map(|t| t.1.len()).sum::<usize>()) as u32;
    header[0..4].copy_from_slice(&total.to_be_bytes());
    header[8..12].copy_from_slice(&0x0210_0000u32.to_be_bytes());
    header[12..16].copy_from_slice(b"link");
    header[16..20].copy_from_slice(b"RGB ");
    header[20..24].copy_from_slice(b"CMYK");
    header[36..40].copy_from_slice(b"acsp");
    let mut out = header;
    out.extend_from_slice(&count.to_be_bytes());
    let mut data_off = 132 + tags.len() * 12;
    for (sig, data) in &tags {
        out.extend_from_slice(&sig.to_be_bytes());
        out.extend_from_slice(&(data_off as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        data_off += data.len();
    }
    for (_, data) in &tags {
        out.extend_from_slice(data);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_written_profile_roundtrip() {
        let bytes = write_matrix_trc_profile(2.2);
        let p = IccProfile::parse(&bytes).unwrap();
        assert_eq!(p.color_space, SIG_RGB);
        assert_eq!(p.channel_count(), 3);
        assert!(p.xyz_tag(u32::from_be_bytes(*b"rXYZ")).is_some());
        assert!(p.trc(u32::from_be_bytes(*b"rTRC")).is_some());
    }

    #[test]
    fn rejects_garbage() {
        assert!(IccProfile::parse(b"").is_err());
        assert!(IccProfile::parse(&[0u8; 200]).is_err()); // no acsp
    }

    #[test]
    fn icc_transform_srgb_identity_red() {
        let bytes = write_matrix_trc_profile(2.2);
        let t = IccTransform::from_profile_bytes(&bytes, RenderingIntent::RelativeColorimetric).unwrap();
        assert_eq!(t.channels(), 3);
        let px = t.transform_pixel(255, 0, 0);
        assert!(px[0] > 200 && px[1] < 60, "red -> {px:?}");
    }

    #[test]
    fn tetrahedral_clut_interpolates() {
        // 3-in 1-out, grid 2: corners 0 and 1 -> linear ramp.
        let mut d = Vec::new();
        d.extend_from_slice(b"mft2");
        d.extend_from_slice(&[0; 4]);
        d.push(3); // in
        d.push(1); // out
        d.push(2); // grid
        d.push(0);
        d.extend_from_slice(&[0u8; 36]); // matrix
        for i in 0..3 * 256 {
            d.extend_from_slice(&(((i % 256) * 257) as u16).to_be_bytes()); // identity input tables
        }
        // clut: 2^3 cells x 1 out; value encodes the corner coordinates
        for i in 0..8 {
            let v = (i % 2) as f64 / 2.0 + ((i / 2) % 2) as f64 / 4.0 + (i / 4) as f64 / 8.0;
            d.extend_from_slice(&((v * 65535.0).round() as u16).to_be_bytes());
        }
        for i in 0..256 {
            d.extend_from_slice(&((i * 257) as u16).to_be_bytes()); // identity output table
        }
        let clut = Clut::parse(&d).unwrap();
        let mid = clut.eval(&[0.5, 0.5, 0.5]);
        // center = average of all 8 corners = 3.5/8 = 0.4375
        assert!((mid[0] - 0.4375).abs() < 0.02, "mid -> {}", mid[0]);
    }

    #[test]
    fn profile_channel_count_rgb() {
        let bytes = write_matrix_trc_profile(2.2);
        assert_eq!(profile_channel_count(&bytes).unwrap(), 3);
        assert!(profile_channel_count(b"nope").is_err());
    }

    #[test]
    fn devicelink_roundtrip() {
        // 3-in, 4-out link: naive CMYK-ish mapping.
        let bytes = write_devicelink_profile(3, 4, 2, &|rgb| {
            let max = rgb.iter().cloned().fold(0.0f64, f64::max);
            vec![1.0 - rgb[0], 1.0 - rgb[1], 1.0 - rgb[2], (1.0 - max).clamp(0.0, 1.0)]
        })
        .unwrap();
        let p = IccProfile::parse(&bytes).unwrap();
        assert!(p.is_devicelink());
        let t = IccTransform::from_profile_bytes(&bytes, RenderingIntent::Perceptual).unwrap();
        assert_eq!(t.channels(), 4);
        let px = t.transform_pixel(255, 0, 0); // red
        assert_eq!(px.len(), 4);
        assert!(px[3] < 32, "red has little K: {px:?}");
        // byte-deterministic
        let bytes2 = write_devicelink_profile(3, 4, 2, &|_| vec![0.5; 4]).unwrap();
        let bytes3 = write_devicelink_profile(3, 4, 2, &|_| vec![0.5; 4]).unwrap();
        assert_eq!(bytes2, bytes3);
    }

    #[test]
    fn spot_inks_rename_and_tint() {
        // 6-channel DeviceLink so there are extra planes to name.
        let bytes = write_devicelink_profile(3, 6, 2, &|_| vec![0.5; 6]).unwrap();
        let t = IccTransform::from_profile_bytes(&bytes, RenderingIntent::RelativeColorimetric)
            .unwrap()
            .with_spots(vec![SpotInk {
                name: "PANTONE 186 C".into(),
                tint: 0.5,
            }]);
        assert_eq!(t.channels(), 6);
        assert_eq!(t.channel_names()[4], "PANTONE 186 C");
        assert_eq!(t.spots().len(), 1);
        // tint scales the spot plane: 0.5 * 0.5 * 255 ~= 64
        let px = t.transform_pixel(128, 128, 128);
        assert_eq!(px[4], 64, "tinted spot: {px:?}");
    }

    #[test]
    fn cxf_parse_synthetic() {
        let xml = r#"<CxF xmlns="http://www.cie.org/CxF">
          <Resources><Measurement><Device/></Measurement></Resources>
          <ColorSpec><SpotColor Id="Spot1" Name="PMS Red">
            <SpectralData><WaveLengths>380 390</WaveLengths><Values>0.05 0.5 0.9</Values></SpectralData>
          </SpotColor></ColorSpec>
        </CxF>"#;
        let patches = parse_cxf(xml).unwrap();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].name, "PMS Red");
        assert_eq!(patches[0].reflectance.len(), 3);
        // Lab of a mid reflectance is finite and in range
        assert!(patches[0].lab[0] >= 0.0 && patches[0].lab[0] <= 100.0);
    }

    #[test]
    fn ciede2000_reference_pairs() {
        // Sharma et al. reference pair -> 2.0425
        let d = ciede2000(50.0, 2.6772, -79.7751, 50.0, 0.0, -82.7485);
        assert!((d - 2.0425).abs() < 0.001, "dE00 = {d}");
        // identical -> 0
        assert!(ciede2000(50.0, 2.5, 0.0, 50.0, 2.5, 0.0).abs() < 1e-9);
    }
}

// ---------------------------------------------------------------------------
// Ink optimization (independent of profile parsing): stronger GCR curve
// generation and spot-to-process conversion under a TAC limit.
// ---------------------------------------------------------------------------

/// Stronger GCR curve than curves::gcr_curve: uses a power curve so mid-tones
/// get more black, reducing CMY ink. `strength` 0..=100. Endpoints fixed.
pub fn gcr_curve_strong(strength: u32) -> [u8; 256] {
    let s = (strength.min(100) as f32 / 100.0) * 1.5; // up to 1.5x aggressive
    let mut lut = [0u8; 256];
    for (i, b) in lut.iter_mut().enumerate() {
        let x = i as f32 / 255.0;
        *b = (255.0 * x.powf(1.0 / (1.0 + s * 0.5))).round().clamp(0.0, 255.0) as u8;
    }
    lut[0] = 0;
    lut[255] = 255;
    lut
}

/// Spot-to-process conversion under TAC: any spot plane (index >= 4) whose
/// per-pixel value plus the process sum would exceed `tac_percent` is
/// converted into the process channels proportionally (K takes the largest
/// share). Process planes C M Y K must be the first four.
pub fn spot_to_process_under_tac(
    raster: &mut crate::raster::Raster,
    tac_percent: u32,
) -> Result<()> {
    if raster.planes.len() < 4 {
        return Err(Error::Color("need >= 4 process planes for spot conversion".into()));
    }
    let n = (raster.width as usize)
        .checked_mul(raster.height as usize)
        .ok_or_else(|| Error::Color("pixel overflow".into()))?;
    for p in &raster.planes {
        if p.data.len() < n {
            return Err(Error::Color(format!("plane '{}' too short", p.name)));
        }
    }
    let max_sum = 255u32 * tac_percent.min(400) / 100;
    for i in 0..n {
        let mut sum: u32 = (0..4).map(|c| raster.planes[c].data[i] as u32).sum();
        for s in 4..raster.planes.len() {
            let sv = raster.planes[s].data[i] as u32;
            if sum + sv > max_sum && sv > 0 {
                // convert: distribute spot into K (60%), C (20%), M (10%), Y (10%)
                let k_add = (sv * 60 / 100).min(255);
                let c_add = (sv * 20 / 100).min(255);
                let m_add = (sv * 10 / 100).min(255);
                let y_add = (sv * 10 / 100).min(255);
                raster.planes[3].data[i] = raster.planes[3].data[i].saturating_add(k_add as u8);
                raster.planes[0].data[i] = raster.planes[0].data[i].saturating_add(c_add as u8);
                raster.planes[1].data[i] = raster.planes[1].data[i].saturating_add(m_add as u8);
                raster.planes[2].data[i] = raster.planes[2].data[i].saturating_add(y_add as u8);
                raster.planes[s].data[i] = 0; // spot consumed
                sum = (0..4).map(|c| raster.planes[c].data[i] as u32).sum();
            }
        }
        // final guard: scale all planes down if still over TAC
        if sum > max_sum && sum > 0 {
            let scale = max_sum as f32 / sum as f32;
            for c in 0..raster.planes.len() {
                raster.planes[c].data[i] = (raster.planes[c].data[i] as f32 * scale).round() as u8;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod ink_opt_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::{Plane, Raster};

    fn raster_with_spot() -> Raster {
        Raster {
            width: 2,
            height: 1,
            profile: ColorProfile::Cmyk,
            planes: vec![
                Plane { name: "C".into(), data: vec![200, 0] },
                Plane { name: "M".into(), data: vec![200, 0] },
                Plane { name: "Y".into(), data: vec![200, 0] },
                Plane { name: "K".into(), data: vec![0, 0] },
                Plane { name: "VARNISH".into(), data: vec![200, 255] },
            ],
        }
    }

    #[test]
    fn tac_never_exceeded_after_spot_conversion() {
        let mut r = raster_with_spot();
        spot_to_process_under_tac(&mut r, 300).unwrap();
        for i in 0..2 {
            let sum: u32 = (0..4).map(|c| r.planes[c].data[i] as u32).sum();
            assert!(sum <= 255 * 300 / 100 + 3, "pixel {i} sum {sum} over TAC");
        }
        assert_eq!(r.planes[4].data[0], 0, "over-TAC spot consumed");
        assert_eq!(r.planes[4].data[1], 255, "under-TAC spot kept");
        assert!(r.planes[3].data[0] > 0, "K received spot share");
    }

    #[test]
    fn strong_gcr_curve_shape() {
        let weak = gcr_curve_strong(0);
        let strong = gcr_curve_strong(100);
        assert_eq!(weak[0], 0);
        assert_eq!(strong[255], 255);
        // strong curve puts MORE black at mid gray than weak
        assert!(strong[128] >= weak[128], "stronger GCR: {} vs {}", strong[128], weak[128]);
        for w in strong.windows(2) {
            assert!(w[1] >= w[0], "monotonic");
        }
    }
}
