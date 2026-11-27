//! Render stage: DPI-aware resizing of the decoded page to the target
//! resolution using Lanczos3, band iteration for band-friendly single-pass
//! output, and a pure-Rust PDF content-stream rasterizer (scanline fill).

use crate::error::{Error, Result};
use crate::input::Page;
use crate::pdf::{self, Obj, Page as PdfPage};

/// Assumed input DPI when the file does not declare one.
pub const ASSUMED_INPUT_DPI: f32 = 300.0;

/// Resize the page so its effective resolution becomes `target_dpi`.
/// If the input DPI already matches (or is unknown and assumed equal),
/// the page is returned unchanged.
pub fn resize_for_dpi(page: &Page, target_dpi: u32) -> Result<Page> {
    let input_dpi = page.dpi.map(|(x, _)| x).unwrap_or(ASSUMED_INPUT_DPI);
    if input_dpi <= 0.0 {
        return Err(Error::Render("invalid input dpi".into()));
    }
    let ratio = target_dpi as f32 / input_dpi;
    if (ratio - 1.0).abs() < 1e-3 {
        return Ok(page.clone());
    }
    let w = ((page.width as f32 * ratio).round() as u32).max(1);
    let h = ((page.height as f32 * ratio).round() as u32).max(1);
    let img = image::RgbImage::from_raw(page.width, page.height, page.rgb.clone())
        .ok_or_else(|| Error::Render("page buffer size mismatch".into()))?;
    let resized = image::imageops::resize(&img, w, h, image::imageops::FilterType::Lanczos3);
    Ok(Page {
        width: w,
        height: h,
        rgb: resized.into_raw(),
        dpi: Some((target_dpi as f32, target_dpi as f32)),
        icc_profile: page.icc_profile.clone(),
    })
}

/// Iterate band row-ranges of `height` pixels with the given band height.
pub fn bands(height: u32, band_height: u32) -> Vec<(u32, u32)> {
    let bh = band_height.max(1);
    let mut out = Vec::new();
    let mut y = 0;
    while y < height {
        let end = (y + bh).min(height);
        out.push((y, end));
        y = end;
    }
    out
}

/// Internal memory accounting: peak live bytes seen so far.
#[derive(Default)]
pub struct MemAccount {
    pub peak_bytes: u64,
}

impl MemAccount {
    /// Account `bytes` of live memory; typed error when the cap is exceeded.
    pub fn alloc(&mut self, bytes: u64, cap: u64) -> Result<()> {
        self.peak_bytes = self.peak_bytes.max(bytes);
        if bytes > cap {
            return Err(Error::Render(format!(
                "memory cap exceeded: {bytes} bytes > {cap} cap"
            )));
        }
        Ok(())
    }
}

/// Banded render, streaming: resize once, then color-transform one band at a
/// time and hand each band raster to `sink`. Never holds a full-page raster —
/// only one band is live at a time (plus the resized RGB page).
pub fn render_banded_stream(
    page: &Page,
    target_dpi: u32,
    band_height: u32,
    transform: &dyn crate::color::Transform,
    mem_cap: u64,
    sink: &mut dyn FnMut(u32, &crate::raster::Raster) -> Result<()>,
) -> Result<MemAccount> {
    let full = resize_for_dpi(page, target_dpi)?;
    // MemAccount.peak_bytes = the largest single live allocation seen (the
    // resized RGB page, then each band in turn); bands are freed per iteration.
    let mut acct = MemAccount::default();
    acct.alloc(
        (full.width as u64)
            .checked_mul(full.height as u64)
            .and_then(|n| n.checked_mul(3))
            .ok_or_else(|| Error::Render("banded: page bytes overflow".into()))?,
        mem_cap,
    )?;
    let channels = transform.channels();
    for (y0, y1) in bands(full.height, band_height) {
        let bh = y1 - y0;
        let band_bytes = (full.width as u64)
            .checked_mul(bh as u64)
            .and_then(|n| n.checked_mul(channels as u64))
            .ok_or_else(|| Error::Render("banded: band bytes overflow".into()))?;
        acct.alloc(band_bytes, mem_cap)?;
        // u64-checked slice offsets before narrowing to usize
        let row0 = (y0 as u64)
            .checked_mul(full.width as u64)
            .and_then(|n| n.checked_mul(3))
            .ok_or_else(|| Error::Render("banded: slice offset overflow".into()))?;
        let row1 = (y1 as u64)
            .checked_mul(full.width as u64)
            .and_then(|n| n.checked_mul(3))
            .ok_or_else(|| Error::Render("banded: slice offset overflow".into()))?;
        if row1 > full.rgb.len() as u64 {
            return Err(Error::Render("banded: slice out of range".into()));
        }
        let sub = Page {
            width: full.width,
            height: bh,
            rgb: full.rgb[row0 as usize..row1 as usize].to_vec(),
            dpi: full.dpi,
            icc_profile: full.icc_profile.clone(),
        };
        let ch = crate::raster::ChannelRaster::from_page_with(&sub, transform).map_err(|e| Error::Render(e.to_string()))?;
        sink(y0, &ch.into_raster())?;
    }
    Ok(acct)
}

/// Banded render collecting all bands into one raster (for golden tests).
/// Band boundaries are byte-identical to single-pass because the color
/// transform is strictly per-pixel.
pub fn render_banded(
    page: &Page,
    target_dpi: u32,
    band_height: u32,
    transform: &dyn crate::color::Transform,
    mem_cap: u64,
) -> Result<crate::raster::Raster> {
    let full = resize_for_dpi(page, target_dpi)?;
    let channels = transform.channels();
    let names = transform.channel_names().to_vec();
    let mut planes: Vec<crate::raster::Plane> = names
        .iter()
        .map(|n| crate::raster::Plane { name: n.clone(), data: Vec::new() })
        .collect();
    let mut acct = MemAccount::default();
    for (y0, y1) in bands(full.height, band_height) {
        let bh = y1 - y0;
        let band_bytes = (full.width as u64) * (bh as u64) * (channels as u64);
        acct.alloc(band_bytes, mem_cap)?;
        let row0 = (y0 as u64)
            .checked_mul(full.width as u64)
            .and_then(|n| n.checked_mul(3))
            .ok_or_else(|| Error::Render("banded: slice offset overflow".into()))?;
        let row1 = (y1 as u64)
            .checked_mul(full.width as u64)
            .and_then(|n| n.checked_mul(3))
            .ok_or_else(|| Error::Render("banded: slice offset overflow".into()))?;
        if row1 > full.rgb.len() as u64 {
            return Err(Error::Render("banded: slice out of range".into()));
        }
        let sub = Page {
            width: full.width,
            height: bh,
            rgb: full.rgb[row0 as usize..row1 as usize].to_vec(),
            dpi: full.dpi,
            icc_profile: full.icc_profile.clone(),
        };
        let band = crate::raster::ChannelRaster::from_page_with(&sub, transform).map_err(|e| Error::Render(e.to_string()))?.into_raster();
        for (p, bp) in planes.iter_mut().zip(band.planes.iter()) {
            p.data.extend_from_slice(&bp.data);
        }
    }
    Ok(crate::raster::Raster {
        width: full.width,
        height: full.height,
        profile: crate::color::ColorProfile::Cmyk,
        planes,
    })
}

// ---------------------------------------------------------------------------
// PDF rasterizer: interprets a content stream and scanline-fills paths into
// an RGB Page at the target DPI. Supported: q/Q cm w, color ops (rg/g/k/K),
// paths m/l/c/re/h, fills (f/F/f*/B/B*) nonzero+evenodd, strokes (S), text
// BT/ET/Tf/Td/Tj/TJ with WinAnsi standard-14 fonts (simple placement),
// image XObjects (DCTDecode via image crate, FlateDecode raw RGB).
// Limitations: no transparency groups (flattened source-over only via alpha
// ignore), no shading patterns, glyph widths approximated at 0.5 em.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct GState {
    ctm: [f64; 6],
    fill: [f64; 4], // RGB in [0..3] when !fill_cmyk, else CMYK
    fill_cmyk: bool,
    stroke: [f64; 4],
    stroke_cmyk: bool,
    line_width: f64,
    text_size: f64,
    text_pos: [f64; 2],
}

impl Default for GState {
    fn default() -> Self {
        Self {
            ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            fill: [0.0; 4],
            fill_cmyk: false,
            stroke: [0.0; 4],
            stroke_cmyk: false,
            line_width: 1.0,
            text_size: 12.0,
            text_pos: [0.0, 0.0],
        }
    }
}


fn mul(a: [f64; 6], b: [f64; 6]) -> [f64; 6] {
    [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
    ]
}

fn apply(ctm: &[f64; 6], x: f64, y: f64) -> (f64, f64) {
    (ctm[0] * x + ctm[2] * y + ctm[4], ctm[1] * x + ctm[3] * y + ctm[5])
}

/// Rasterize one PDF page to an RGB Page at `dpi`, cropped to CropBox.
pub fn rasterize_pdf_page(
    page: &PdfPage,
    doc_objects: &HashMap<(u32, u32), Obj>,
    dpi: f64,
    max_pixels: u64,
) -> Result<Page> {
    let scale = dpi / 72.0;
    let cb = page.crop_box;
    if cb[2] <= cb[0] || cb[3] <= cb[1] {
        return Err(Error::Render("degenerate crop box".into()));
    }
    let w = ((cb[2] - cb[0]) * scale).round().max(1.0) as u32;
    let h = ((cb[3] - cb[1]) * scale).round().max(1.0) as u32;
    // compute in u64 and enforce the pixel cap BEFORE allocating the buffer
    let npix = (w as u64)
        .checked_mul(h as u64)
        .ok_or_else(|| Error::Render("page pixel count overflow".into()))?;
    if npix > max_pixels {
        return Err(Error::Render(format!(
            "page too large: {npix} pixels > {max_pixels} limit"
        )));
    }
    let buf_len = npix
        .checked_mul(3)
        .ok_or_else(|| Error::Render("buffer size overflow".into()))?;
    if buf_len > usize::MAX as u64 {
        return Err(Error::Render("buffer size exceeds address space".into()));
    }
    let mut rgb = vec![255u8; buf_len as usize];

    // base CTM: scale + flip y + translate crop origin
    let base = [
        scale,
        0.0,
        0.0,
        -scale,
        -cb[0] * scale,
        cb[3] * scale,
    ];

    let mut stack: Vec<GState> = Vec::new();
    let mut gs = GState { ctm: base, ..Default::default() };
    let mut path: Vec<PathSeg> = Vec::new();
    let mut cur: (f64, f64) = (0.0, 0.0);
    let mut start = cur;

    let contents = crate::pdf::page_contents(doc_objects, page)?;
    let tokens = tokenize(&contents);
    let mut operands: Vec<Operand> = Vec::new();
    for tok in tokens {
        match tok {
            Tok::Op(op) => {
                handle_op(
                    &op, &mut operands, &mut gs, &mut stack, &mut path, &mut cur, &mut start,
                    &mut rgb, w, h, page, doc_objects,
                )?;
                operands.clear();
            }
            Tok::Num(n) => operands.push(Operand::Num(n)),
            Tok::Str(s) => operands.push(Operand::Str(s)),
            Tok::Name(n) => operands.push(Operand::Name(n)),
            Tok::Array(a) => operands.push(Operand::Array(a)),
        }
    }
    Ok(Page {
        width: w,
        height: h,
        rgb,
        dpi: Some((dpi as f32, dpi as f32)),
        icc_profile: None,
    })
}

use std::collections::HashMap;

#[derive(Debug, Clone)]
enum PathSeg {
    Move(f64, f64),
    Line(f64, f64),
    Curve(f64, f64, f64, f64, f64, f64),
    Close,
}

#[derive(Debug, Clone)]
enum Operand {
    Num(f64),
    Str(Vec<u8>),
    Name(String),
    Array(Vec<Operand>),
}

enum Tok {
    Num(f64),
    Str(Vec<u8>),
    Name(String),
    Array(Vec<Operand>),
    Op(String),
}

fn tokenize(data: &[u8]) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        match b {
            b' ' | b'\t' | b'\r' | b'\n' | 0 => i += 1,
            b'%' => {
                while i < data.len() && data[i] != b'\n' && data[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                let mut depth = 1;
                let mut s = Vec::new();
                i += 1;
                while i < data.len() && depth > 0 {
                    match data[i] {
                        b'(' => {
                            depth += 1;
                            s.push(b'(');
                        }
                        b')' => {
                            depth -= 1;
                            if depth > 0 {
                                s.push(b')');
                            }
                        }
                        b'\\' if i + 1 < data.len() => {
                            i += 1;
                            s.push(data[i]);
                        }
                        c => s.push(c),
                    }
                    i += 1;
                }
                out.push(Tok::Str(s));
            }
            b'/' => {
                i += 1;
                let st = i;
                while i < data.len() && !data[i].is_ascii_whitespace() && !b"<>[]()/{}%".contains(&data[i]) {
                    i += 1;
                }
                out.push(Tok::Name(String::from_utf8_lossy(&data[st..i]).to_string()));
            }
            b'[' => {
                i += 1;
                let mut arr = Vec::new();
                loop {
                    while i < data.len() && (data[i].is_ascii_whitespace() || data[i] == 0) {
                        i += 1;
                    }
                    if i >= data.len() || data[i] == b']' {
                        i += 1;
                        break;
                    }
                    if data[i] == b'(' {
                        if let Some(Tok::Str(s)) = tokenize(&data[i..]).into_iter().next() {
                            arr.push(Operand::Str(s));
                            // advance past the string
                            let mut depth = 1;
                            i += 1;
                            while i < data.len() && depth > 0 {
                                if data[i] == b'(' {
                                    depth += 1;
                                } else if data[i] == b')' {
                                    depth -= 1;
                                }
                                i += 1;
                            }
                        }
                    } else if data[i].is_ascii_digit() || data[i] == b'-' || data[i] == b'.' {
                        let st = i;
                        while i < data.len() && (data[i].is_ascii_digit() || data[i] == b'-' || data[i] == b'.') {
                            i += 1;
                        }
                        if let Ok(n) = String::from_utf8_lossy(&data[st..i]).parse::<f64>() {
                            arr.push(Operand::Num(n));
                        }
                    } else {
                        i += 1;
                    }
                }
                out.push(Tok::Array(arr));
            }
            b'<' if data.get(i + 1) == Some(&b'<') => {
                i += 2;
                while i < data.len() && !(data[i] == b'>' && data.get(i + 1) == Some(&b'>')) {
                        i += 1;
                }
                i += 2;
            }
            b'<' => {
                // hex string
                i += 1;
                let mut s = Vec::new();
                let mut hi = 0u8;
                let mut has = false;
                while i < data.len() && data[i] != b'>' {
                    if let Some(d) = (data[i] as char).to_digit(16) {
                        if has {
                            s.push(hi * 16 + d as u8);
                            has = false;
                        } else {
                            hi = d as u8;
                            has = true;
                        }
                    }
                    i += 1;
                }
                i += 1;
                out.push(Tok::Str(s));
            }
            _ if b.is_ascii_alphabetic() || b == b'\'' || b == b'"' || b == b'*' => {
                let st = i;
                while i < data.len() && (data[i].is_ascii_alphabetic() || data[i] == b'*' || data[i] == b'\'') {
                    i += 1;
                }
                out.push(Tok::Op(String::from_utf8_lossy(&data[st..i]).to_string()));
            }
            _ => {
                // number
                let st = i;
                while i < data.len() && (data[i].is_ascii_digit() || data[i] == b'-' || data[i] == b'+' || data[i] == b'.') {
                    i += 1;
                }
                if let Ok(n) = String::from_utf8_lossy(&data[st..i]).parse::<f64>() {
                    out.push(Tok::Num(n));
                } else {
                    i += 1;
                }
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn handle_op(
    op: &str,
    operands: &mut [Operand],
    gs: &mut GState,
    stack: &mut Vec<GState>,
    path: &mut Vec<PathSeg>,
    cur: &mut (f64, f64),
    start: &mut (f64, f64),
    rgb: &mut [u8],
    w: u32,
    h: u32,
    page: &PdfPage,
    objects: &HashMap<(u32, u32), Obj>,
) -> Result<()> {
    let nums = |operands: &[Operand]| -> Vec<f64> {
        operands.iter().filter_map(|o| match o {
            Operand::Num(n) => Some(*n),
            _ => None,
        }).collect()
    };
    match op {
        "q" => stack.push(*gs),
        "Q" => {
            if let Some(s) = stack.pop() {
                *gs = s;
            }
        }
        "cm" => {
            let n = nums(operands);
            if n.len() == 6 {
                gs.ctm = mul([n[0], n[1], n[2], n[3], n[4], n[5]], gs.ctm);
            }
        }
        "w" => {
            if let Some(n) = nums(operands).first() {
                gs.line_width = *n;
            }
        }
        "rg" => {
            let n = nums(operands);
            if n.len() >= 3 {
                gs.fill = [n[0], n[1], n[2], 0.0];
                gs.fill_cmyk = false;
            }
        }
        "g" => {
            if let Some(v) = nums(operands).first() {
                gs.fill = [*v, *v, *v, 0.0];
                gs.fill_cmyk = false;
            }
        }
        "k" => {
            let n = nums(operands);
            if n.len() >= 4 {
                gs.fill = [n[0], n[1], n[2], n[3]];
                gs.fill_cmyk = true;
            }
        }
        "K" => {
            let n = nums(operands);
            if n.len() >= 4 {
                gs.stroke = [n[0], n[1], n[2], n[3]];
                gs.stroke_cmyk = true;
            }
        }
        "RG" => {
            let n = nums(operands);
            if n.len() >= 3 {
                gs.stroke = [n[0], n[1], n[2], 0.0];
                gs.stroke_cmyk = false;
            }
        }
        "G" => {
            if let Some(v) = nums(operands).first() {
                gs.stroke = [*v, *v, *v, 0.0];
                gs.stroke_cmyk = false;
            }
        }
        "m" => {
            let n = nums(operands);
            if n.len() >= 2 {
                *cur = (n[0], n[1]);
                *start = *cur;
                path.push(PathSeg::Move(n[0], n[1]));
            }
        }
        "l" => {
            let n = nums(operands);
            if n.len() >= 2 {
                path.push(PathSeg::Line(n[0], n[1]));
                *cur = (n[0], n[1]);
            }
        }
        "c" => {
            let n = nums(operands);
            if n.len() >= 6 {
                path.push(PathSeg::Curve(n[0], n[1], n[2], n[3], n[4], n[5]));
                *cur = (n[4], n[5]);
            }
        }
        "re" => {
            let n = nums(operands);
            if n.len() >= 4 {
                let (x, y, rw, rh) = (n[0], n[1], n[2], n[3]);
                path.push(PathSeg::Move(x, y));
                path.push(PathSeg::Line(x + rw, y));
                path.push(PathSeg::Line(x + rw, y + rh));
                path.push(PathSeg::Line(x, y + rh));
                path.push(PathSeg::Close);
                *cur = (x, y);
                *start = *cur;
            }
        }
        "h" => path.push(PathSeg::Close),
        "n" => {
            path.clear();
        }
        "f" | "F" | "f*" => {
            fill_path(path, gs, false, rgb, w, h);
            path.clear();
        }
        "B" | "B*" | "b" | "b*" => {
            fill_path(path, gs, op.ends_with('*'), rgb, w, h);
            stroke_path(path, gs, rgb, w, h);
            path.clear();
        }
        "S" | "s" => {
            stroke_path(path, gs, rgb, w, h);
            path.clear();
        }
        "BT" => {
            gs.text_pos = [0.0, 0.0];
        }
        "Tf" => {
            if let Some(Operand::Num(sz)) = operands.last() {
                gs.text_size = *sz;
            }
        }
        "Td" | "TD" => {
            let n = nums(operands);
            if n.len() >= 2 {
                gs.text_pos = [gs.text_pos[0] + n[0], gs.text_pos[1] + n[1]];
            }
        }
        "Tj" | "TJ" => {
            if let Some(Operand::Str(s)) = operands.iter().find(|o| matches!(o, Operand::Str(_))) {
                draw_text(s, gs, rgb, w, h);
            } else if let Some(Operand::Array(a)) = operands.iter().find(|o| matches!(o, Operand::Array(_))) {
                for el in a {
                    if let Operand::Str(s) = el {
                        draw_text(s, gs, rgb, w, h);
                    }
                }
            }
        }
        "Do" => {
            if let Some(Operand::Name(nm)) = operands.first() {
                draw_image_xobject(nm, gs, rgb, w, h, page, objects)?;
            }
            path.clear();
        }
        _ => {} // gs, sh, etc. ignored
    }
    Ok(())
}

fn fill_path(path: &[PathSeg], gs: &GState, evenodd: bool, rgb: &mut [u8], w: u32, h: u32) {
    if path.is_empty() {
        return;
    }
    let (fr, fg, fb) = color_to_rgb(gs.fill, gs.fill_cmyk);
    // flatten path to device-space edges
    let mut edges: Vec<(f64, f64, f64, f64)> = Vec::new();
    let mut cur = (0.0, 0.0);
    let mut sub_start = cur;
    for seg in path {
        match *seg {
            PathSeg::Move(x, y) => {
                cur = (x, y);
                sub_start = cur;
            }
            PathSeg::Line(x, y) => {
                let (x0, y0) = apply(&gs.ctm, cur.0, cur.1);
                let (x1, y1) = apply(&gs.ctm, x, y);
                edges.push((x0, y0, x1, y1));
                cur = (x, y);
            }
            PathSeg::Close => {
                let (x0, y0) = apply(&gs.ctm, cur.0, cur.1);
                let (x1, y1) = apply(&gs.ctm, sub_start.0, sub_start.1);
                if (x0 - x1).abs() > 1e-9 || (y0 - y1).abs() > 1e-9 {
                    edges.push((x0, y0, x1, y1));
                }
                cur = sub_start;
            }
            PathSeg::Curve(x1, y1, x2, y2, x3, y3) => {
                let (ax, ay) = apply(&gs.ctm, cur.0, cur.1);
                let (bx, by) = apply(&gs.ctm, x1, y1);
                let (cx, cy) = apply(&gs.ctm, x2, y2);
                let (dx, dy) = apply(&gs.ctm, x3, y3);
                // flatten bezier into 8 line segments in device space
                let mut last = (ax, ay);
                for i in 1..=8 {
                    let t = i as f64 / 8.0;
                    let mt = 1.0 - t;
                    let px = mt * mt * mt * ax + 3.0 * mt * mt * t * bx + 3.0 * mt * t * t * cx + t * t * t * dx;
                    let py = mt * mt * mt * ay + 3.0 * mt * mt * t * by + 3.0 * mt * t * t * cy + t * t * t * dy;
                    edges.push((last.0, last.1, px, py));
                    last = (px, py);
                }
                cur = (x3, y3);
            }
        }
    }
    scanline_fill(&edges, evenodd, fr, fg, fb, rgb, w, h);
}

fn stroke_path(path: &[PathSeg], gs: &GState, rgb: &mut [u8], w: u32, h: u32) {
    let lw = (gs.line_width * gs.ctm[0].abs().max(gs.ctm[3].abs())).max(1.0);
    let (fr, fg, fb) = color_to_rgb(gs.stroke, gs.stroke_cmyk);
    let mut edges = Vec::new();
    let mut cur = (0.0, 0.0);
    let mut sub_start = cur;
    for seg in path {
        match *seg {
            PathSeg::Move(x, y) => {
                cur = (x, y);
                sub_start = cur;
            }
            PathSeg::Line(x, y) => {
                let (x0, y0) = apply(&gs.ctm, cur.0, cur.1);
                let (x1, y1) = apply(&gs.ctm, x, y);
                edges.push((x0, y0, x1, y1));
                cur = (x, y);
            }
            PathSeg::Close => {
                let (x0, y0) = apply(&gs.ctm, cur.0, cur.1);
                let (x1, y1) = apply(&gs.ctm, sub_start.0, sub_start.1);
                edges.push((x0, y0, x1, y1));
                cur = sub_start;
            }
            PathSeg::Curve(x1, y1, x2, y2, x3, y3) => {
                // flatten the bezier before stroking, same as fill
                let (ax, ay) = apply(&gs.ctm, cur.0, cur.1);
                let (bx, by) = apply(&gs.ctm, x1, y1);
                let (cx, cy) = apply(&gs.ctm, x2, y2);
                let (dx, dy) = apply(&gs.ctm, x3, y3);
                let mut last = (ax, ay);
                for i in 1..=8 {
                    let t = i as f64 / 8.0;
                    let mt = 1.0 - t;
                    let px = mt * mt * mt * ax + 3.0 * mt * mt * t * bx + 3.0 * mt * t * t * cx + t * t * t * dx;
                    let py = mt * mt * mt * ay + 3.0 * mt * mt * t * by + 3.0 * mt * t * t * cy + t * t * t * dy;
                    edges.push((last.0, last.1, px, py));
                    last = (px, py);
                }
                cur = (x3, y3);
            }
        }
    }
    // stroke = fill a band around each edge (cheap: draw thick line via fill of quad)
    for (x0, y0, x1, y1) in edges {
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len = (dx * dx + dy * dy).sqrt().max(1e-9);
        let nx = -dy / len * lw / 2.0;
        let ny = dx / len * lw / 2.0;
        scanline_fill(
            &[(x0 + nx, y0 + ny, x1 + nx, y1 + ny), (x1 + nx, y1 + ny, x1 - nx, y1 - ny), (x1 - nx, y1 - ny, x0 - nx, y0 - ny), (x0 - nx, y0 - ny, x0 + nx, y0 + ny)],
            false, fr, fg, fb, rgb, w, h,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn scanline_fill(
    edges: &[(f64, f64, f64, f64)],
    evenodd: bool,
    fr: u8,
    fg: u8,
    fb: u8,
    rgb: &mut [u8],
    w: u32,
    h: u32,
) {
    let h = h as usize;
    let w = w as usize;
    for y in 0..h {
        let yc = y as f64 + 0.5;
        // crossings with winding direction: +1 when the edge goes downward
        // (y1 > y0 in device space), -1 otherwise
        let mut xs: Vec<(f64, i32)> = Vec::new();
        for &(x0, y0, x1, y1) in edges {
            if (y0 <= yc && y1 > yc) || (y1 <= yc && y0 > yc) {
                let t = (yc - y0) / (y1 - y0);
                let dir = if y1 > y0 { 1 } else { -1 };
                xs.push((x0 + t * (x1 - x0), dir));
            }
        }
        xs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        if evenodd {
            let mut i = 0;
            while i + 1 < xs.len() {
                fill_span(xs[i].0, xs[i + 1].0, y, fr, fg, fb, rgb, w, h);
                i += 2;
            }
        } else {
            // true nonzero winding: fill spans where accumulated winding != 0
            let mut wind = 0i32;
            let mut span_start: Option<f64> = None;
            for (x, dir) in xs {
                let prev = wind;
                wind += dir;
                if prev == 0 && wind != 0 {
                    span_start = Some(x);
                } else if prev != 0 && wind == 0 {
                    if let Some(s) = span_start.take() {
                        fill_span(s, x, y, fr, fg, fb, rgb, w, h);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_span(x0: f64, x1: f64, y: usize, fr: u8, fg: u8, fb: u8, rgb: &mut [u8], w: usize, h: usize) {
    if y >= h {
        return;
    }
    let xa = x0.floor().max(0.0) as usize;
    let xb = x1.ceil().min(w as f64) as usize;
    for x in xa..xb.min(w) {
        let i = (y * w + x) * 3;
        rgb[i] = fr;
        rgb[i + 1] = fg;
        rgb[i + 2] = fb;
    }
}

fn color_to_rgb(c: [f64; 4], cmyk: bool) -> (u8, u8, u8) {
    let clamp = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    if cmyk {
        let (cc, mm, yy, kk) = (c[0], c[1], c[2], c[3]);
        (
            clamp(1.0 - cc.min(1.0 - kk)),
            clamp(1.0 - mm.min(1.0 - kk)),
            clamp(1.0 - yy.min(1.0 - kk)),
        )
    } else {
        (clamp(c[0]), clamp(c[1]), clamp(c[2]))
    }
}

fn draw_text(s: &[u8], gs: &mut GState, rgb: &mut [u8], w: u32, h: u32) {
    // Simple WinAnsi text: draw each glyph as a filled box of 0.5em width,
    // 0.7em tall (limitation: no real glyph outlines — reported).
    let em = gs.text_size;
    let mut x = gs.text_pos[0];
    let y = gs.text_pos[1];
    let (fr, fg, fb) = color_to_rgb(gs.fill, gs.fill_cmyk);
    for &ch in s {
        if ch.is_ascii_graphic() || ch == b' ' {
            let gw = em * 0.5;
            let gh = em * 0.7;
            let (x0, y0) = apply(&gs.ctm, x, y);
            let (x1, y1) = apply(&gs.ctm, x + gw, y - gh);
            if ch != b' ' {
                scanline_fill(
                    &[
                        (x0.min(x1), y0.max(y1), x0.max(x1), y0.max(y1)),
                        (x0.max(x1), y0.max(y1), x0.max(x1), y0.min(y1)),
                        (x0.max(x1), y0.min(y1), x0.min(x1), y0.min(y1)),
                        (x0.min(x1), y0.min(y1), x0.min(x1), y0.max(y1)),
                    ],
                    false, fr, fg, fb, rgb, w, h,
                );
            }
            x += gw;
        }
    }
    gs.text_pos[0] = x;
}

fn draw_image_xobject(
    name: &str,
    gs: &GState,
    rgb: &mut [u8],
    w: u32,
    h: u32,
    page: &PdfPage,
    objects: &HashMap<(u32, u32), Obj>,
) -> Result<()> {
    let xobjs = page
        .resources
        .get("XObject")
        .and_then(|o| match o {
            Obj::Dict(d) => Some(d.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let resolve = |o: &Obj| -> Obj {
        match o {
            Obj::Ref(n, g) => objects.get(&(*n, *g)).cloned().unwrap_or(Obj::Null),
            other => other.clone(),
        }
    };
    let img = resolve(xobjs.get(name).ok_or_else(|| Error::Render("missing XObject".into()))?);
    let (dict, raw) = match &img {
        Obj::Stream(d, r) => (d.clone(), r.clone()),
        _ => return Err(Error::Render("XObject not a stream".into())),
    };
    if dict.get("Subtype").and_then(|s| s.as_name()) != Some("Image") {
        return Ok(());
    }
    let iw = dict.get("Width").and_then(|o| o.as_num()).unwrap_or(0.0) as u32;
    let ih = dict.get("Height").and_then(|o| o.as_num()).unwrap_or(0.0) as u32;
    if iw == 0 || ih == 0 {
        return Ok(());
    }
    let filter = dict.get("Filter").and_then(|f| f.as_name()).unwrap_or("");
    let pixels: Vec<u8> = if filter == "DCTDecode" {
        let dyn_img = image::load_from_memory(&raw).map_err(|e| Error::Decode(e.to_string()))?;
        dyn_img.to_rgb8().into_raw()
    } else {
        let decoded = pdf::decode_stream(&dict, raw)?;
        let bpc = dict.get("BitsPerComponent").and_then(|o| o.as_num()).unwrap_or(8.0) as usize;
        let cs = dict.get("ColorSpace").and_then(|c| match c {
            Obj::Name(n) => Some(n.clone()),
            Obj::Array(a) => a.first().and_then(|x| x.as_name().map(String::from)),
            _ => None,
        });
        match (cs.as_deref(), bpc) {
            (Some("DeviceRGB"), 8) => decoded,
            (Some("DeviceGray"), 8) => decoded.iter().flat_map(|&v| [v, v, v]).collect(),
            // unsupported colorspace/bpc: skip the image rather than dumping
            // raw bytes into the RGB buffer
            _ => return Ok(()),
        }
    };
    // draw image scaled into unit square transformed by CTM
    for py in 0..ih {
        for px in 0..iw {
            let sx = px as f64 / iw as f64;
            let sy = py as f64 / ih as f64;
            let (x_dev, y_dev) = apply(&gs.ctm, sx, 1.0 - sy);
            let (xi, yi) = (x_dev.round() as i64, y_dev.round() as i64);
            if xi >= 0 && yi >= 0 && (xi as u32) < w && (yi as u32) < h {
                let si = ((py * iw + px) * 3) as usize;
                let di = ((yi as u32 * w + xi as u32) * 3) as usize;
                if si + 2 < pixels.len() && di + 2 < rgb.len() {
                    rgb[di] = pixels[si];
                    rgb[di + 1] = pixels[si + 1];
                    rgb[di + 2] = pixels[si + 2];
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(w: u32, h: u32, dpi: Option<(f32, f32)>) -> Page {
        Page {
            width: w,
            height: h,
            rgb: vec![128u8; (w * h * 3) as usize],
            dpi,
            icc_profile: None,
        }
    }

    #[test]
    fn same_dpi_is_noop() {
        let p = page(10, 8, Some((300.0, 300.0)));
        let r = resize_for_dpi(&p, 300).unwrap();
        assert_eq!((r.width, r.height), (10, 8));
    }

    #[test]
    fn double_dpi_doubles_pixels() {
        let p = page(10, 8, Some((300.0, 300.0)));
        let r = resize_for_dpi(&p, 600).unwrap();
        assert_eq!((r.width, r.height), (20, 16));
        assert_eq!(r.rgb.len(), 20 * 16 * 3);
        assert_eq!(r.dpi, Some((600.0, 600.0)));
    }

    #[test]
    fn band_iteration_covers_height() {
        let b = bands(10, 4);
        assert_eq!(b, vec![(0, 4), (4, 8), (8, 10)]);
        assert!(bands(0, 4).is_empty());
    }
}

#[cfg(test)]
mod phase7_tests {
    use super::*;
    use crate::color::NaiveTransform;

    fn page(w: u32, h: u32) -> Page {
        Page {
            width: w,
            height: h,
            rgb: (0..(w * h * 3)).map(|i| (i % 251) as u8).collect(),
            dpi: Some((300.0, 300.0)),
            icc_profile: None,
        }
    }

    #[test]
    fn banded_equals_single_pass_byte_identical() {
        let p = page(64, 40);
        let t = NaiveTransform::new(4);
        let single = crate::raster::ChannelRaster::from_page_with(&p, &t).unwrap().into_raster();
        for bh in [1, 7, 40] {
            let banded = render_banded(&p, 300, bh, &t, 1 << 30).unwrap();
            assert_eq!(banded, single, "band_height {bh} byte-identical");
        }
    }

    #[test]
    fn banded_stream_visits_all_bands_under_cap() {
        let p = page(32, 24);
        let t = NaiveTransform::new(4);
        let mut seen = Vec::new();
        let acct = render_banded_stream(&p, 300, 8, &t, 1 << 20, &mut |y0, band| {
            seen.push((y0, band.height));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, vec![(0, 8), (8, 8), (16, 8)]);
        assert!(acct.peak_bytes <= 1 << 20);
    }

    #[test]
    fn memory_cap_exceeded_is_typed_error() {
        let p = page(64, 64);
        let t = NaiveTransform::new(4);
        // cap smaller than one band's plane bytes
        let err = render_banded(&p, 300, 64, &t, 100).unwrap_err();
        assert!(matches!(err, Error::Render(_)), "typed: {err}");
        assert!(err.to_string().contains("memory cap"));
    }
}
