//! Output writers: 8-bit multi-channel TIFF, packed 1-bit TIFF, raw plane
//! dump, and PNG preview. All writes are atomic (.part file + rename) and
//! byte-reproducible (no timestamps in the raster bytes).

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::raster::Raster;

/// Output container format, inferred from the file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutFormat {
    Tiff8,
    Tiff1,
    Png,
    Jpeg,
    Raw,
}

impl OutFormat {
    pub fn for_path(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("png") => OutFormat::Png,
            Some("jpg") | Some("jpeg") => OutFormat::Jpeg,
            Some("raw") | Some("rip") => OutFormat::Raw,
            Some("tif") | Some("tiff") => OutFormat::Tiff8,
            _ => OutFormat::Tiff8,
        }
    }
}

/// Write the raster to `path` atomically in the requested encoding.
pub fn write_output(path: &Path, raster: &Raster, one_bit: bool) -> Result<()> {
    write_output_depth(path, raster, if one_bit { BitDepth::One } else { BitDepth::Eight })
}

/// Write the raster atomically at the given bit depth (8/1-bit LE, 16-bit BE).
pub fn write_output_depth(path: &Path, raster: &Raster, depth: BitDepth) -> Result<()> {
    let part = PartGuard::new(part_path(path));
    match depth {
        BitDepth::One => write_tiff_1bit(&part.0, raster)?,
        BitDepth::Eight => write_tiff_8bit(&part.0, raster)?,
        BitDepth::Sixteen => write_tiff_16bit(&part.0, raster)?,
    }
    let part = part.disarm();
    std::fs::rename(&part, path)?;
    Ok(())
}

/// Write in any supported format (chosen by extension), always atomic.
pub fn write_any(path: &Path, raster: &Raster, one_bit: bool) -> Result<()> {
    match OutFormat::for_path(path) {
        OutFormat::Tiff8 | OutFormat::Tiff1 => write_output(path, raster, one_bit),
        OutFormat::Png => write_png_preview_atomic(path, raster),
        OutFormat::Jpeg => write_jpeg_atomic(path, raster),
        OutFormat::Raw => write_raw_atomic(path, raster),
    }
}

/// JPEG preview output (RGB, quality 90), atomic + byte-deterministic.
pub fn write_jpeg_atomic(path: &Path, raster: &Raster) -> Result<()> {
    let part = PartGuard::new(part_path(path));
    let rgb = raster.to_rgb8();
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 90);
        enc.encode(&rgb, raster.width, raster.height, image::ExtendedColorType::Rgb8)
            .map_err(|e| Error::Render(e.to_string()))?;
    }
    let mut f = std::fs::File::create(&part.0)?;
    f.write_all(&buf)?;
    drop(f);
    let part = part.disarm();
    std::fs::rename(&part, path)?;
    Ok(())
}

/// Numbered output paths for multi-page jobs written as separate files:
/// `<dir>/<stem>_0001.<ext>` … `<dir>/<stem>_NNNN.<ext>` (1-based, 4 digits).
pub fn numbered_paths(dir: &Path, stem: &str, ext: &str, n: usize) -> Vec<PathBuf> {
    (1..=n)
        .map(|i| dir.join(format!("{stem}_{i:04}.{ext}")))
        .collect()
}

pub fn write_raw_atomic(path: &Path, raster: &Raster) -> Result<()> {
    let part = PartGuard::new(part_path(path));
    raster
        .write_raw(&part.0)
        .map_err(|e| crate::error::Error::Io(std::io::Error::other(e.to_string())))?;
    let part = part.disarm();
    std::fs::rename(&part, path)?;
    Ok(())
}

pub fn write_png_preview_atomic(path: &Path, raster: &Raster) -> Result<()> {
    let part = PartGuard::new(part_path(path));
    let rgb = raster.to_rgb8();
    image::save_buffer_with_format(
        &part.0,
        &rgb,
        raster.width,
        raster.height,
        image::ColorType::Rgb8,
        image::ImageFormat::Png,
    )
    .map_err(|e| crate::error::Error::Render(e.to_string()))?;
    let part = part.disarm();
    std::fs::rename(&part, path)?;
    Ok(())
}

/// Multi-page TIFF with PackBits-compressed strips (TIFF compression 32773).
/// Same layout as `write_tiff_multipage_depth` but each strip is
/// `compress::packbits_encode` of the interleaved page data.
pub fn write_tiff_multipage_packbits(path: &Path, rasters: &[&Raster], depth: BitDepth) -> Result<()> {
    let be = depth.is_big_endian();
    let part = PartGuard::new(part_path(path));
    let mut f = std::fs::File::create(&part.0)?;
    f.write_all(if be { b"MM" } else { b"II" })?;
    w16(&mut f, 42, be)?;
    w32(&mut f, 8, be)?;
    let ifd_size = IFD_SIZE;
    let mut offsets = Vec::with_capacity(rasters.len());
    let mut off = 8u64;
    for r in rasters {
        offsets.push(off);
        let raw = encode_page_data(r, depth)?;
        let comp = crate::compress::packbits_encode(&raw).len() as u64;
        off = off
            .checked_add(ifd_size)
            .and_then(|o| o.checked_add(comp))
            .and_then(|o| o.checked_add(2 * r.planes.len() as u64))
            .and_then(|o| o.checked_add(desc_len(r) as u64))
            .ok_or_else(|| Error::Render("TIFF offset overflow".into()))?;
        if off > u32::MAX as u64 {
            return Err(Error::Render("multi-page TIFF exceeds 4GB".into()));
        }
    }
    for (i, r) in rasters.iter().enumerate() {
        let data_offset = offsets[i] as u32 + ifd_size as u32;
        let bits = depth.bits();
        let samples = r.planes.len() as u16;
        let comp = crate::compress::packbits_encode(&encode_page_data(r, depth)?);
        let data_len = comp.len() as u32;
        let extra_offset = data_offset + data_len;
        let desc_offset = extra_offset + 2 * r.planes.len() as u32;
        let next = rasters.get(i + 1).map(|_| offsets[i + 1] as u32).unwrap_or(0);
        write_ifd(&mut f, r.width, r.height, bits, samples, 5, 32773, data_offset, data_len, extra_offset, desc_offset, desc_len(r), next, be)?;
        f.write_all(&comp)?;
        write_tiff_trailer(&mut f, r, be)?;
    }
    drop(f);
    let part = part.disarm();
    std::fs::rename(&part, path)?;
    Ok(())
}

/// Write a multi-page TIFF: one IFD per raster, chained via next-IFD offsets.
pub fn write_tiff_multipage(path: &Path, rasters: &[&Raster], one_bit: bool) -> Result<()> {
    write_tiff_multipage_depth(path, rasters, if one_bit { BitDepth::One } else { BitDepth::Eight })
}

/// Multi-page TIFF at the given bit depth (16-bit = big-endian MM + u16 samples).
pub fn write_tiff_multipage_depth(path: &Path, rasters: &[&Raster], depth: BitDepth) -> Result<()> {
    let be = depth.is_big_endian();
    let part = PartGuard::new(part_path(path));
    let mut f = std::fs::File::create(&part.0)?;
    f.write_all(if be { b"MM" } else { b"II" })?;
    w16(&mut f, 42, be)?;
    w32(&mut f, 8, be)?;
    // compute per-page block sizes in u64; TIFF offsets are u32, so reject > 4GB
    let ifd_size = IFD_SIZE;
    let mut offsets = Vec::with_capacity(rasters.len());
    let mut off = 8u64;
    for r in rasters {
        offsets.push(off);
        let row_bytes = page_data_len(r, depth)?;
        off = off
            .checked_add(ifd_size)
            .and_then(|o| o.checked_add(row_bytes))
            .and_then(|o| o.checked_add(2 * r.planes.len() as u64))
            .and_then(|o| o.checked_add(desc_len(r) as u64))
            .ok_or_else(|| Error::Render("TIFF offset overflow".into()))?;
        if off > u32::MAX as u64 {
            return Err(Error::Render("multi-page TIFF exceeds 4GB".into()));
        }
    }
    for (i, r) in rasters.iter().enumerate() {
        let data_offset = offsets[i] as u32 + ifd_size as u32;
        let bits = depth.bits();
        let samples = r.planes.len() as u16;
        let data_len = page_data_len(r, depth)? as u32;
        let extra_offset = data_offset + data_len;
        let desc_offset = extra_offset + 2 * r.planes.len() as u32;
        let next = rasters.get(i + 1).map(|_| offsets[i + 1] as u32).unwrap_or(0);
        write_ifd(&mut f, r.width, r.height, bits, samples, 5, 1, data_offset, data_len, extra_offset, desc_offset, desc_len(r), next, be)?;
        f.write_all(&encode_page_data(r, depth)?)?;
        write_tiff_trailer(&mut f, r, be)?;
    }
    drop(f);
    let part = part.disarm();
    std::fs::rename(&part, path)?;
    Ok(())
}

fn desc_len(r: &Raster) -> u32 {
    r.planes.iter().map(|p| p.name.len() + 1).sum::<usize>() as u32
}

/// Byte length of one page's strip data at the given bit depth (u64-checked).
fn page_data_len(r: &Raster, depth: BitDepth) -> Result<u64> {
    let npix = (r.width as u64)
        .checked_mul(r.height as u64)
        .ok_or_else(|| Error::Render("tiff: pixel count overflow".into()))?;
    let n = r.planes.len() as u64;
    match depth {
        BitDepth::One => {
            let row_bytes = (r.width as u64).div_ceil(8);
            row_bytes
                .checked_mul(r.height as u64)
                .and_then(|v| v.checked_mul(n))
                .ok_or_else(|| Error::Render("tiff: data length overflow".into()))
        }
        BitDepth::Eight => npix
            .checked_mul(n)
            .ok_or_else(|| Error::Render("tiff: data length overflow".into())),
        BitDepth::Sixteen => npix
            .checked_mul(n)
            .and_then(|v| v.checked_mul(2))
            .ok_or_else(|| Error::Render("tiff: data length overflow".into())),
    }
}

/// Encode one page's strip data at the given bit depth.
fn encode_page_data(r: &Raster, depth: BitDepth) -> Result<Vec<u8>> {
    match depth {
        BitDepth::One => {
            let mut v = Vec::new();
            for plane in &r.planes {
                v.extend_from_slice(&pack_plane_1bit(plane, r.width, r.height)?);
            }
            Ok(v)
        }
        BitDepth::Eight => interleave_planes_8bit(r),
        BitDepth::Sixteen => interleave_planes_16bit(r),
    }
}

/// Compute the single-page TIFF layout offsets from the strip data length:
/// (data_offset, extra_offset, desc_offset), all u64-checked and < 4GB.
/// `ctx` is the error-message prefix (e.g. "tiff8").
fn tiff_offsets(data_len: u64, n_planes: usize, desc_len: u32, ctx: &str) -> Result<(u32, u32, u32)> {
    let ifd_size = 8 + IFD_SIZE;
    let data_offset = ifd_size;
    let extra_offset = data_offset
        .checked_add(data_len)
        .ok_or_else(|| Error::Render(format!("{ctx}: offset overflow")))?;
    let desc_offset = extra_offset
        .checked_add(2 * n_planes as u64)
        .ok_or_else(|| Error::Render(format!("{ctx}: offset overflow")))?;
    let total = desc_offset
        .checked_add(desc_len as u64)
        .ok_or_else(|| Error::Render(format!("{ctx}: offset overflow")))?;
    if total > u32::MAX as u64 {
        return Err(Error::Render("single-page TIFF exceeds 4GB".into()));
    }
    Ok((data_offset as u32, extra_offset as u32, desc_offset as u32))
}

/// Pack one plane into 1-bit rows (MSB-first, rows padded to a byte boundary).
fn pack_plane_1bit(plane: &crate::raster::Plane, w: u32, h: u32) -> Result<Vec<u8>> {
    let npix = (w as u64)
        .checked_mul(h as u64)
        .ok_or_else(|| Error::Render("1bit: pixel count overflow".into()))?;
    if plane.data.len() as u64 != npix {
        return Err(Error::Render(format!(
            "1bit: plane '{}' has {} bytes, expected {npix}",
            plane.name,
            plane.data.len()
        )));
    }
    let row_bytes = (w as usize).div_ceil(8);
    let mut strip = vec![0u8; row_bytes * h as usize];
    for (i, &v) in plane.data.iter().enumerate() {
        if v >= 128 {
            let x = i % w as usize;
            let y = i / w as usize;
            strip[y * row_bytes + x / 8] |= 0x80 >> (x % 8);
        }
    }
    Ok(strip)
}

/// Interleave all planes chunky (pixel-major) into a 16-bit buffer.
/// u8 -> u16 mapping is v * 257 (0 -> 0, 255 -> 65535). Big-endian bytes.
fn interleave_planes_16bit(raster: &Raster) -> Result<Vec<u8>> {
    let npix = (raster.width as u64)
        .checked_mul(raster.height as u64)
        .ok_or_else(|| Error::Render("16bit: pixel count overflow".into()))?;
    if npix > usize::MAX as u64 / 2 {
        return Err(Error::Render("16bit: raster exceeds address space".into()));
    }
    let n = raster.planes.len();
    for plane in &raster.planes {
        if plane.data.len() as u64 != npix {
            return Err(Error::Render(format!(
                "16bit: plane '{}' has {} bytes, expected {npix}",
                plane.name,
                plane.data.len()
            )));
        }
    }
    let mut buf = vec![0u8; npix as usize * n * 2];
    for (ch, plane) in raster.planes.iter().enumerate() {
        for j in 0..npix as usize {
            let v = (plane.data[j] as u16) * 257;
            buf[(j * n + ch) * 2..(j * n + ch) * 2 + 2].copy_from_slice(&v.to_be_bytes());
        }
    }
    Ok(buf)
}

/// Interleave all planes chunky (pixel-major) into one 8-bit buffer.
fn interleave_planes_8bit(raster: &Raster) -> Result<Vec<u8>> {
    let npix = (raster.width as u64)
        .checked_mul(raster.height as u64)
        .ok_or_else(|| Error::Render("8bit: pixel count overflow".into()))?;
    if npix > usize::MAX as u64 {
        return Err(Error::Render("8bit: raster exceeds address space".into()));
    }
    let n = raster.planes.len();
    let mut buf = vec![0u8; npix as usize * n];
    for (ch, plane) in raster.planes.iter().enumerate() {
        if plane.data.len() as u64 != npix {
            return Err(Error::Render(format!(
                "8bit: plane '{}' has {} bytes, expected {npix}",
                plane.name,
                plane.data.len()
            )));
        }
        for j in 0..npix as usize {
            buf[j * n + ch] = plane.data[j];
        }
    }
    Ok(buf)
}

/// Streaming multi-page TIFF writer: pages are appended one at a time, so a
/// VDP job with thousands of records never holds all pages in memory.
/// Offsets are u64-checked and > 4GB is rejected (TIFF offsets are u32).
pub struct TiffMultiWriter {
    f: std::fs::File,
    /// The `.part` path; the guard removes it on error/Drop, finish disarms.
    guard: PartGuard,
    dest: PathBuf,
    depth: BitDepth,
    count: usize,
    prev_ifd: u64,
}

impl TiffMultiWriter {
    pub fn create(path: &Path, depth: BitDepth) -> Result<Self> {
        let raw = part_path(path);
        let guard = PartGuard::new(raw.clone());
        let be = depth.is_big_endian();
        let mut f = std::fs::File::create(&raw)?;
        f.write_all(if be { b"MM" } else { b"II" })?;
        w16(&mut f, 42, be)?;
        w32(&mut f, 8, be)?;
        Ok(Self {
            f,
            guard,
            dest: path.to_path_buf(),
            depth,
            count: 0,
            prev_ifd: 0,
        })
    }

    pub fn page_count(&self) -> usize {
        self.count
    }

    pub fn add_page(&mut self, r: &Raster) -> Result<()> {
        use std::io::{Seek, SeekFrom};
        let ifd_off = self.f.seek(SeekFrom::End(0))?;
        let ifd_size = IFD_SIZE;
        let data = match self.depth {
            BitDepth::One => {
                let mut v = Vec::new();
                for plane in &r.planes {
                    v.extend_from_slice(&pack_plane_1bit(plane, r.width, r.height)?);
                }
                v
            }
            BitDepth::Eight => interleave_planes_8bit(r)?,
            BitDepth::Sixteen => interleave_planes_16bit(r)?,
        };
        let bits = self.depth.bits();
        let n = r.planes.len();
        let data_offset = ifd_off + ifd_size;
        let extra_offset = data_offset + data.len() as u64;
        let desc_offset = extra_offset + 2 * n as u64;
        let total = desc_offset + desc_len(r) as u64;
        if total > u32::MAX as u64 {
            return Err(Error::Render("multi-page TIFF exceeds 4GB".into()));
        }
        // IFD with next=0 placeholder; patched after the next page is written
        write_ifd(
            &mut self.f,
            r.width,
            r.height,
            bits,
            n as u16,
            5,
            1,
            data_offset as u32,
            data.len() as u32,
            extra_offset as u32,
            desc_offset as u32,
            desc_len(r),
            0,
            self.depth.is_big_endian(),
        )?;
        self.f.write_all(&data)?;
        write_tiff_trailer(&mut self.f, r, self.depth.is_big_endian())?;
        // patch previous IFD's next-IFD pointer to this page's IFD
        if self.prev_ifd != 0 {
            let be = self.depth.is_big_endian();
            let next_field = self.prev_ifd + 2 + 12 * 12;
            self.f.seek(SeekFrom::Start(next_field))?;
            w32(&mut self.f, ifd_off as u32, be)?;
            self.f.seek(SeekFrom::End(0))?;
        }
        self.prev_ifd = ifd_off;
        self.count += 1;
        Ok(())
    }

    /// Finish: close and atomically rename into place.
    pub fn finish(self) -> Result<()> {
        drop(self.f);
        let part = self.guard.disarm();
        std::fs::rename(&part, &self.dest)?;
        Ok(())
    }
}

fn part_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".part");
    PathBuf::from(p)
}

/// Guard that removes the leftover `.part` file on error mid-stream or on
/// Drop-before-finish; disarmed by a successful rename.
struct PartGuard(PathBuf);

impl PartGuard {
    fn new(part: PathBuf) -> Self {
        Self(part)
    }
    fn disarm(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal classic little-endian TIFF writer. Supports 8-bit multi-sample
// (PhotometricInterpretation::Separated) and packed 1-bit single/multi
// channel. Deterministic byte layout: header + IFD + pixel data.
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
/// Output bit depth. 16-bit output uses a big-endian ("MM") TIFF with u16
/// samples; 8-bit and 1-bit use little-endian ("II").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitDepth {
    One,
    Eight,
    Sixteen,
}

impl BitDepth {
    pub fn bits(self) -> u16 {
        match self {
            BitDepth::One => 1,
            BitDepth::Eight => 8,
            BitDepth::Sixteen => 16,
        }
    }
    pub fn is_big_endian(self) -> bool {
        matches!(self, BitDepth::Sixteen)
    }
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => BitDepth::One,
            16 => BitDepth::Sixteen,
            _ => BitDepth::Eight,
        }
    }
}

/// IFD with 12 entries (incl. SampleFormat) + next-IFD pointer.
pub const IFD_SIZE: u64 = 2 + 12 * 12 + 4;

fn w16(w: &mut impl Write, v: u16, be: bool) -> Result<()> {
    w.write_all(&if be { v.to_be_bytes() } else { v.to_le_bytes() })
        .map_err(Error::Io)
}

fn w32(w: &mut impl Write, v: u32, be: bool) -> Result<()> {
    w.write_all(&if be { v.to_be_bytes() } else { v.to_le_bytes() })
        .map_err(Error::Io)
}

#[allow(clippy::too_many_arguments)]
fn write_ifd(
    w: &mut impl Write,
    width: u32,
    height: u32,
    bits: u16,
    samples: u16,
    photometric: u16,
    compression: u16,
    data_offset: u32,
    data_len: u32,
    extra_offset: u32, // offset of ExtraSamples array (u16 x samples, value 0 = unspecified)
    desc_offset: u32,  // offset of ImageDescription ASCII (channel names)
    desc_len: u32,
    next_ifd: u32,
    be: bool,
) -> Result<()> {
    // (File header is written separately by the caller.)
    // IFD: 12 entries, then next-IFD offset.
    let entries: [(u16, u16, u32, u32); 12] = [
        (256, 4, 1, width),          // ImageWidth
        (257, 4, 1, height),         // ImageLength
        (258, 3, 1, bits as u32),    // BitsPerSample
        (259, 3, 1, compression as u32), // Compression (1 = none, 32773 = PackBits)
        (262, 3, 1, photometric as u32), // PhotometricInterpretation
        (270, 2, desc_len, desc_offset), // ImageDescription (channel names)
        (273, 4, 1, data_offset),    // StripOffsets
        (277, 3, 1, samples as u32), // SamplesPerPixel
        (278, 4, 1, height),         // RowsPerStrip
        (279, 4, 1, data_len),       // StripByteCounts
        (338, 3, samples as u32, extra_offset), // ExtraSamples (0 = unspecified, spot planes)
        (339, 3, 1, 1),               // SampleFormat = uint
    ];
    w16(w, entries.len() as u16, be)?;
    for (tag, ty, count, val) in entries {
        w16(w, tag, be)?;
        w16(w, ty, be)?;
        w32(w, count, be)?;
        w32(w, val, be)?;
    }
    w32(w, next_ifd, be)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_tiff_header(
    w: &mut impl Write,
    width: u32,
    height: u32,
    bits: u16,
    samples: u16,
    photometric: u16,
    data_offset: u32,
    data_len: u32,
    extra_offset: u32,
    desc_offset: u32,
    desc_len: u32,
    be: bool,
) -> Result<()> {
    w.write_all(if be { b"MM" } else { b"II" })?;
    w16(w, 42, be)?;
    w32(w, 8, be)?;
    write_ifd(w, width, height, bits, samples, photometric, 1, data_offset, data_len, extra_offset, desc_offset, desc_len, 0, be)
}

/// Append the ExtraSamples array + ImageDescription after the pixel data.
fn write_tiff_trailer(w: &mut impl Write, raster: &Raster, be: bool) -> Result<()> {
    for _ in 0..raster.planes.len() {
        w16(w, 0, be)?; // ExtraSamples = unspecified
    }
    let names = raster
        .planes
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join(",");
    w.write_all(names.as_bytes())?;
    w.write_all(b"\0")?;
    Ok(())
}

/// 8-bit multi-channel TIFF, one strip, interleaved by pixel (chunky).
pub fn write_tiff_8bit(path: &Path, raster: &Raster) -> Result<()> {
    let w = raster.width;
    let h = raster.height;
    let n = raster.planes.len() as u16;
    // u64 checked offset math; TIFF offsets are u32, reject > 4GB
    let npix = (w as u64)
        .checked_mul(h as u64)
        .ok_or_else(|| Error::Render("tiff8: pixel count overflow".into()))?;
    let data_len = npix
        .checked_mul(n as u64)
        .ok_or_else(|| Error::Render("tiff8: data length overflow".into()))?;
    let (data_offset, extra_offset, desc_offset) = tiff_offsets(data_len, raster.planes.len(), desc_len(raster), "tiff8")?;
    let desc_len = desc_len(raster);
    let mut f = std::fs::File::create(path)?;
    write_tiff_header(&mut f, w, h, 8, n, 5, data_offset, data_len as u32, extra_offset, desc_offset, desc_len, false)?; // 5 = Separation
    f.write_all(&interleave_planes_8bit(raster)?)?;
    write_tiff_trailer(&mut f, raster, false)?;
    Ok(())
}

/// Packed 1-bit TIFF, one strip, MSB-first within each byte, per plane
/// written as consecutive strips is avoided: single strip, planes
/// concatenated (row-padded to byte boundary per plane).
pub fn write_tiff_1bit(path: &Path, raster: &Raster) -> Result<()> {
    let w = raster.width;
    let h = raster.height;
    let row_bytes = (w as u64).div_ceil(8);
    let plane_bytes = row_bytes
        .checked_mul(h as u64)
        .ok_or_else(|| Error::Render("tiff1: plane bytes overflow".into()))?;
    let n = raster.planes.len();
    let data_len = plane_bytes
        .checked_mul(n as u64)
        .ok_or_else(|| Error::Render("tiff1: data length overflow".into()))?;
    let (data_offset, extra_offset, desc_offset) = tiff_offsets(data_len, n, desc_len(raster), "tiff1")?;
    let desc_len = desc_len(raster);
    let mut f = std::fs::File::create(path)?;
    write_tiff_header(&mut f, w, h, 1, n as u16, 5, data_offset, data_len as u32, extra_offset, desc_offset, desc_len, false)?;
    for plane in &raster.planes {
        f.write_all(&pack_plane_1bit(plane, w, h)?)?;
    }
    write_tiff_trailer(&mut f, raster, false)?;
    Ok(())
}

/// 16-bit multi-channel TIFF: big-endian ("MM") header, BitsPerSample=16,
/// SampleFormat=uint, u16 samples (u8 value * 257) interleaved per pixel.
pub fn write_tiff_16bit(path: &Path, raster: &Raster) -> Result<()> {
    let w = raster.width;
    let h = raster.height;
    let n = raster.planes.len();
    let data_len = page_data_len(raster, BitDepth::Sixteen)?;
    let (data_offset, extra_offset, desc_offset) = tiff_offsets(data_len, n, desc_len(raster), "tiff16")?;
    let desc_len = desc_len(raster);
    let mut f = std::fs::File::create(path)?;
    write_tiff_header(&mut f, w, h, 16, n as u16, 5, data_offset, data_len as u32, extra_offset, desc_offset, desc_len, true)?;
    f.write_all(&interleave_planes_16bit(raster)?)?;
    write_tiff_trailer(&mut f, raster, true)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn raster4x2() -> Raster {
        Raster {
            width: 4,
            height: 2,
            profile: ColorProfile::Cmyk,
            planes: vec![
                Plane { name: "C".into(), data: vec![10, 20, 30, 40, 50, 60, 70, 80] },
                Plane { name: "M".into(), data: vec![80, 70, 60, 50, 40, 30, 20, 10] },
                Plane { name: "Y".into(), data: vec![0; 8] },
                Plane { name: "K".into(), data: vec![255; 8] },
            ],
        }
    }

    #[test]
    fn tiff8_roundtrip_bit_exact() {
        let path = std::env::temp_dir().join("rip_out_tiff8.tif");
        let r = raster4x2();
        write_output(&path, &r, false).unwrap();
        // 4-sample CMYK is not decodable via the tiff crate's high-level API;
        // verify the raw strip bytes directly (bit-exact).
        let bytes = std::fs::read(&path).unwrap();
        let data_offset = (8 + IFD_SIZE) as usize;
        assert_eq!(&bytes[data_offset..data_offset + 4], &[10, 80, 0, 255]);
        assert_eq!(&bytes[data_offset + 4..data_offset + 8], &[20, 70, 0, 255]);
        assert_eq!(&bytes[data_offset + 24..data_offset + 28], &[70, 20, 0, 255]);
    }

    #[test]
    fn tiff1_packs_bits_msb_first() {
        let path = std::env::temp_dir().join("rip_out_tiff1.tif");
        let mut r = raster4x2();
        r.planes.truncate(1);
        r.planes[0].data = vec![255, 0, 255, 0, 128, 0, 0, 255];
        write_output(&path, &r, true).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // 4px wide -> 1 byte per row; rows: 1010_0000 = 0xA0, then 1001_0000 = 0x90
        let data_offset = (8 + IFD_SIZE) as usize;
        assert_eq!(bytes[data_offset], 0xA0);
        assert_eq!(bytes[data_offset + 1], 0x90); // 1000_0001 -> x=0 and x=3
    }

    #[test]
    fn spot_plane_name_in_tiff_description() {
        let path = std::env::temp_dir().join("rip_out_spot.tif");
        let mut r = raster4x2();
        r.planes.push(Plane {
            name: "PANTONE 186 C".into(),
            data: vec![200u8; 8],
        });
        write_output(&path, &r, false).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("C,M,Y,K,PANTONE 186 C"), "names in TIFF");
        // ExtraSamples tag (338) present with unspecified (0) samples
        assert!(bytes.windows(2).any(|w| w == 338u16.to_le_bytes()));
    }

    #[test]
    fn atomic_write_leaves_no_part_file() {
        let path = std::env::temp_dir().join("rip_out_atomic.tif");
        let r = raster4x2();
        write_output(&path, &r, false).unwrap();
        let mut part = path.as_os_str().to_owned();
        part.push(".part");
        assert!(!PathBuf::from(part).exists());
        assert!(path.exists());
    }
}

#[cfg(test)]
mod phase5_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn raster(w: u32, h: u32) -> Raster {
        Raster {
            width: w,
            height: h,
            profile: ColorProfile::Cmyk,
            planes: (0..4)
                .map(|c| Plane {
                    name: ["C", "M", "Y", "K"][c].into(),
                    data: (0..(w * h)).map(|i| ((i + c as u32 * 11) * 37 % 251) as u8).collect(),
                })
                .collect(),
        }
    }

    #[test]
    fn png_roundtrip_bit_exact() {
        let dir = std::env::temp_dir().join(format!("rip_p5_png_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.png");
        let r = raster(12, 9);
        write_png_preview_atomic(&p, &r).unwrap();
        let img = image::open(&p).unwrap().to_rgb8();
        assert_eq!((img.width(), img.height()), (12, 9));
        assert_eq!(img.as_raw(), &r.to_rgb8(), "PNG preview round-trip");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jpeg_atomic_and_deterministic() {
        let dir = std::env::temp_dir().join(format!("rip_p5_jpg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.jpg");
        let p2 = dir.join("b.jpg");
        let r = raster(16, 16);
        write_jpeg_atomic(&p, &r).unwrap();
        write_jpeg_atomic(&p2, &r).unwrap();
        let b1 = std::fs::read(&p).unwrap();
        let b2 = std::fs::read(&p2).unwrap();
        assert_eq!(b1, b2, "JPEG byte-deterministic");
        assert!(!dir.join("a.jpg.part").exists(), "atomic: no .part left");
        let img = image::open(&p).unwrap();
        assert_eq!((img.width(), img.height()), (16, 16));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbered_paths_format() {
        let dir = Path::new("/tmp/x");
        let paths = numbered_paths(dir, "job", "tif", 3);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/tmp/x/job_0001.tif"),
                PathBuf::from("/tmp/x/job_0002.tif"),
                PathBuf::from("/tmp/x/job_0003.tif"),
            ]
        );
    }

    #[test]
    fn format_dispatch_by_extension() {
        assert_eq!(OutFormat::for_path(Path::new("a.png")), OutFormat::Png);
        assert_eq!(OutFormat::for_path(Path::new("a.JPG")), OutFormat::Jpeg);
        assert_eq!(OutFormat::for_path(Path::new("a.tif")), OutFormat::Tiff8);
        assert_eq!(OutFormat::for_path(Path::new("a.raw")), OutFormat::Raw);
    }
}

#[cfg(test)]
mod reviewer_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn raster(w: u32, h: u32, planes: usize) -> Raster {
        Raster {
            width: w,
            height: h,
            profile: ColorProfile::Cmyk,
            planes: (0..planes)
                .map(|c| Plane {
                    name: format!("P{c}"),
                    data: vec![7u8; (w * h) as usize],
                })
                .collect(),
        }
    }

    #[test]
    fn streaming_multipage_chains_ifds() {
        let dir = std::env::temp_dir().join(format!("rip_rv_mp_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("m.tif");
        let mut w = TiffMultiWriter::create(&p, BitDepth::Eight).unwrap();
        w.add_page(&raster(8, 8, 4)).unwrap();
        w.add_page(&raster(8, 8, 4)).unwrap();
        w.add_page(&raster(8, 8, 4)).unwrap();
        assert_eq!(w.page_count(), 3);
        w.finish().unwrap();
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(&bytes[..2], b"II");
        // first IFD next-pointer (offset 8+IFD_SIZE) must be nonzero
        let next = u32::from_le_bytes(bytes[8 + 2 + 12 * 12..8 + 2 + 12 * 12 + 4].try_into().unwrap());
        assert!(next > 0);
        assert!(!dir.join("m.tif.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plane_length_mismatch_typed_error() {
        let mut r = raster(8, 8, 2);
        r.planes[1].data.truncate(10); // corrupt plane length
        let err = interleave_planes_8bit(&r).unwrap_err();
        assert!(err.to_string().contains("expected"), "{err}");
        let err = pack_plane_1bit(&r.planes[1], 8, 8).unwrap_err();
        assert!(err.to_string().contains("expected"), "{err}");
    }
}

#[cfg(test)]
mod round6_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    #[test]
    fn forced_error_leaves_no_part_file() {
        let dir = std::env::temp_dir().join(format!("rip_r6_part_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.tif");
        // corrupt plane -> add_page errors mid-stream; Drop must clean .part
        let bad = Raster {
            width: 8,
            height: 8,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "K".into(), data: vec![0u8; 10] }],
        };
        {
            let mut w = TiffMultiWriter::create(&p, BitDepth::Eight).unwrap();
            assert!(w.add_page(&bad).is_err());
            // drop without finish -> guard removes .part
        }
        assert!(!dir.join("x.tif.part").exists(), "no .part left after error+drop");
        assert!(!p.exists());
        // and a plain writer error path
        let p2 = dir.join("y.tif");
        let r = Raster {
            width: 8,
            height: 8,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "K".into(), data: vec![0u8; 10] }],
        };
        assert!(write_output(&p2, &r, false).is_err());
        assert!(!dir.join("y.tif.part").exists(), "no .part after write_output error");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tiff16_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn raster(w: u32, h: u32) -> Raster {
        Raster {
            width: w,
            height: h,
            profile: ColorProfile::Cmyk,
            planes: (0..2)
                .map(|c| Plane {
                    name: ["C", "M"][c].into(),
                    data: (0..(w * h)).map(|i| ((i * 31 + c as u32 * 7) % 256) as u8).collect(),
                })
                .collect(),
        }
    }

    /// Minimal BE TIFF tag reader for assertions.
    fn be_tag(bytes: &[u8], tag: u16) -> Option<u32> {
        assert_eq!(&bytes[..2], b"MM");
        let n = u16::from_be_bytes(bytes[8..10].try_into().unwrap()) as usize;
        for i in 0..n {
            let e = 10 + i * 12;
            let t = u16::from_be_bytes(bytes[e..e + 2].try_into().unwrap());
            if t == tag {
                return Some(u32::from_be_bytes(bytes[e + 8..e + 12].try_into().unwrap()));
            }
        }
        None
    }

    #[test]
    fn tiff16_header_tags_and_mapping() {
        let dir = std::env::temp_dir().join(format!("rip_16_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.tif");
        let r = raster(4, 2);
        write_tiff_16bit(&p, &r).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(&bytes[..2], b"MM", "16-bit is big-endian");
        assert_eq!(be_tag(&bytes, 258), Some(16), "BitsPerSample=16");
        assert_eq!(be_tag(&bytes, 339), Some(1), "SampleFormat=uint");
        assert_eq!(be_tag(&bytes, 256), Some(4));
        assert_eq!(be_tag(&bytes, 277), Some(2));
        // interleaved per pixel across planes: pixel0 = (C=0, M=7); pixel1 C = 31
        let data_off = be_tag(&bytes, 273).unwrap() as usize;
        let s0 = u16::from_be_bytes(bytes[data_off..data_off + 2].try_into().unwrap());
        let s1 = u16::from_be_bytes(bytes[data_off + 2..data_off + 4].try_into().unwrap());
        let s2 = u16::from_be_bytes(bytes[data_off + 4..data_off + 6].try_into().unwrap());
        assert_eq!(s0, 0);
        assert_eq!(s1, 7 * 257);
        assert_eq!(s2, 31 * 257);
        // 255 -> 65535 mapping
        let mut r2 = raster(1, 1);
        r2.planes[0].data = vec![255];
        r2.planes[1].data = vec![255];
        let p2 = dir.join("b.tif");
        write_tiff_16bit(&p2, &r2).unwrap();
        let b2 = std::fs::read(&p2).unwrap();
        let off = be_tag(&b2, 273).unwrap() as usize;
        assert_eq!(&b2[off..off + 2], &65535u16.to_be_bytes(), "255 -> 65535");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tiff16_byte_deterministic_and_atomic() {
        let dir = std::env::temp_dir().join(format!("rip_16d_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let r = raster(8, 8);
        let p1 = dir.join("a.tif");
        let p2 = dir.join("b.tif");
        write_output_depth(&p1, &r, BitDepth::Sixteen).unwrap();
        write_output_depth(&p2, &r, BitDepth::Sixteen).unwrap();
        assert_eq!(std::fs::read(&p1).unwrap(), std::fs::read(&p2).unwrap());
        assert!(!dir.join("a.tif.part").exists(), "atomic, no .part");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multipage_16bit_streaming() {
        let dir = std::env::temp_dir().join(format!("rip_16m_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("m.tif");
        let mut w = TiffMultiWriter::create(&p, BitDepth::Sixteen).unwrap();
        w.add_page(&raster(4, 4)).unwrap();
        w.add_page(&raster(4, 4)).unwrap();
        w.finish().unwrap();
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(&bytes[..2], b"MM");
        assert_eq!(be_tag(&bytes, 258), Some(16));
        let next = u32::from_be_bytes(bytes[8 + 2 + 12 * 12..8 + 2 + 12 * 12 + 4].try_into().unwrap());
        assert!(next > 0, "second IFD chained");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod packbits_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    #[test]
    fn tiff_packbits_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rip_pb_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let r = Raster {
            width: 16,
            height: 8,
            profile: ColorProfile::Cmyk,
            planes: (0..2)
                .map(|c| Plane {
                    name: ["C", "M"][c].into(),
                    data: (0..128u32).map(|i| if i % 3 == 0 { 200 } else { (i + c as u32) as u8 }).collect(),
                })
                .collect(),
        };
        let p = dir.join("pb.tif");
        write_tiff_multipage_packbits(&p, &[&r], BitDepth::Eight).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        // compression tag (259) must be 32773
        let n = u16::from_le_bytes(bytes[8..10].try_into().unwrap()) as usize;
        let mut comp = None;
        let mut strip = None;
        let mut len = None;
        for i in 0..n {
            let e = 10 + i * 12;
            let t = u16::from_le_bytes(bytes[e..e + 2].try_into().unwrap());
            let v = u32::from_le_bytes(bytes[e + 8..e + 12].try_into().unwrap());
            match t {
                259 => comp = Some(v),
                273 => strip = Some(v),
                279 => len = Some(v),
                _ => {}
            }
        }
        assert_eq!(comp, Some(32773));
        let dec = crate::compress::packbits_decode(&bytes[strip.unwrap() as usize..(strip.unwrap() + len.unwrap()) as usize], 16 * 8 * 2).unwrap();
        assert_eq!(dec, interleave_planes_8bit(&r).unwrap(), "decode-back matches raw strip");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Minimal reader for the TIFFs this crate writes (8-bit chunky Separation,
/// or 1-bit packed). Returns a Raster with one plane per sample.
pub fn read_tiff_raster(path: &Path) -> Result<Raster> {
    let data = std::fs::read(path)?;
    let be = match data.get(0..2) {
        Some(b"MM") => true,
        Some(b"II") => false,
        _ => return Err(Error::Decode("not a TIFF".into())),
    };
    let r16 = |off: usize| -> Result<u16> {
        let b = data.get(off..off + 2).ok_or_else(|| Error::Decode("short tiff".into()))?;
        Ok(if be { u16::from_be_bytes([b[0], b[1]]) } else { u16::from_le_bytes([b[0], b[1]]) })
    };
    let r32 = |off: usize| -> Result<u32> {
        let b = data.get(off..off + 4).ok_or_else(|| Error::Decode("short tiff".into()))?;
        Ok(if be { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) })
    };
    let ifd = r32(4)? as usize;
    let n = r16(ifd)? as usize;
    let tag = |id: u16| -> Option<u32> {
        for i in 0..n {
            let e = ifd + 2 + i * 12;
            if r16(e).ok()? == id { return r32(e + 8).ok(); }
        }
        None
    };
    let w = tag(256).ok_or_else(|| Error::Decode("no width".into()))?;
    let h = tag(257).ok_or_else(|| Error::Decode("no height".into()))?;
    let bits = tag(258).unwrap_or(8);
    let samples = tag(277).unwrap_or(1);
    let strip_off = tag(273).ok_or_else(|| Error::Decode("no strip".into()))? as usize;
    let strip_len = tag(279).ok_or_else(|| Error::Decode("no strip len".into()))? as usize;
    let npix = (w as usize) * (h as usize);
    let planes_n = samples as usize;
    let raw = data.get(strip_off..strip_off + strip_len).ok_or_else(|| Error::Decode("strip oob".into()))?;
    let mut planes = Vec::with_capacity(planes_n);
    match bits {
        8 => {
            if raw.len() < npix * planes_n { return Err(Error::Decode("short strip".into())); }
            for ch in 0..planes_n {
                let mut p = vec![0u8; npix];
                for i in 0..npix { p[i] = raw[i * planes_n + ch]; }
                planes.push(crate::raster::Plane { name: format!("ch{ch}"), data: p });
            }
        }
        16 => {
            if raw.len() < npix * planes_n * 2 { return Err(Error::Decode("short strip".into())); }
            for ch in 0..planes_n {
                let mut p = vec![0u8; npix];
                for i in 0..npix {
                    let o = (i * planes_n + ch) * 2;
                    let v = if be { u16::from_be_bytes([raw[o], raw[o + 1]]) } else { u16::from_le_bytes([raw[o], raw[o + 1]]) };
                    p[i] = (v / 257) as u8;
                }
                planes.push(crate::raster::Plane { name: format!("ch{ch}"), data: p });
            }
        }
        1 => {
            let row_bytes = (w as usize).div_ceil(8);
            let per_plane = row_bytes * h as usize;
            if raw.len() < per_plane * planes_n { return Err(Error::Decode("short strip".into())); }
            for ch in 0..planes_n {
                let mut p = vec![0u8; npix];
                let base = ch * per_plane;
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        let byte = raw[base + y * row_bytes + x / 8];
                        if byte & (0x80 >> (x % 8)) != 0 { p[y * w as usize + x] = 255; }
                    }
                }
                planes.push(crate::raster::Plane { name: format!("ch{ch}"), data: p });
            }
        }
        _ => return Err(Error::Decode(format!("unsupported bits {bits}"))),
    }
    Ok(Raster { width: w, height: h, profile: crate::color::ColorProfile::Rgb, planes })
}
