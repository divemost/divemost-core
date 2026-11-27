//! Print stream over TCP port 9100 (raw/JetDirect-style) and to `.prn` files.
//!
//! Layout: a PJL header block (text lines) followed by framed, PackBits-
//! compressed raster bands. The PJL command lines are CONFIGURABLE
//! (`Config::print_commands`, placeholders `{dpi}` `{width}` `{height}`
//! `{channels}` `{tac}` `{media}` `{mode}` `{job}` `{band}` `{plane}`) with
//! sane GENERIC defaults — the defaults are NOT claimed to be Mutoh PM
//! syntax; fill real Mutoh commands from a driver capture via the config.
//!
//! Binary framing (after the PJL block, which ends with a UEL line):
//!   u32 band_count
//!   per band: u32 band_index, u32 plane_count,
//!             per plane: u8 name_len, name bytes, u32 raw_len, packbits(raw)
//! All integers little-endian. Byte-deterministic (no timestamps).

use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};

use crate::compress::{packbits_decode_prefix, packbits_encode};
use crate::error::{Error, Result};
use crate::raster::Raster;

/// PJL universal exit language sequence (UEL).
pub const UEL: &[u8] = b"\x1b%-12345X@PJL EOJ\r\n";

/// Stream container format: generic PJL (default) or Mutoh PM (`\x07Mutoh_PM`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintFormat {
    Pjl,
    MutohPm,
}

impl PrintFormat {
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "mutoh_pm" | "mutoh" => PrintFormat::MutohPm,
            _ => PrintFormat::Pjl,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            PrintFormat::Pjl => "pjl",
            PrintFormat::MutohPm => "mutoh_pm",
        }
    }
}

// ---------------------------------------------------------------------------
// Brand-agnostic format registry. Adding a printer brand = one new builder fn
// registered here + a `brand` entry in the printer env JSON; the pipeline
// (render -> printstream -> send) never changes.
// ---------------------------------------------------------------------------

/// A stream builder: raster + options -> stream bytes.
pub type StreamBuilder = fn(&Raster, &PrintStreamOptions) -> Result<Vec<u8>>;

/// Registry of known stream formats: name -> builder.
pub fn stream_registry() -> Vec<(&'static str, StreamBuilder)> {
    vec![
        ("pjl", build_print_stream_pjl as StreamBuilder),
        ("mutoh_pm", build_print_stream_mutoh_pm as StreamBuilder),
    ]
}

/// Look up a builder by format name; unknown = typed error listing known ones.
pub fn stream_builder(format: &str) -> Result<StreamBuilder> {
    let f = format.to_ascii_lowercase();
    stream_registry()
        .into_iter()
        .find(|(n, _)| *n == f || (*n == "mutoh_pm" && f == "mutoh"))
        .map(|(_, b)| b)
        .ok_or_else(|| {
            Error::Config(format!(
                "unknown print format '{format}' (known: pjl, mutoh_pm)"
            ))
        })
}

/// Names of all registered formats (for --help / validation).
pub fn registered_formats() -> Vec<&'static str> {
    stream_registry().into_iter().map(|(n, _)| n).collect()
}

/// Options for building a print stream.
#[derive(Debug, Clone)]
pub struct PrintStreamOptions {
    pub job: String,
    pub dpi: u32,
    pub media: String,
    pub tac_percent: u32,
    /// Output mode string, e.g. "CMYK8" or "1BIT".
    pub mode: String,
    /// PJL header command lines (placeholders substituted).
    pub commands: Vec<String>,
    /// Container format (PJL default, Mutoh PM).
    pub format: PrintFormat,
    /// Mutoh PM quality level (\*PQ<n>), default 4.
    pub quality: u8,
    /// Mutoh PM band overlap in px (\*r-<n>U), default 4.
    pub overlap: i32,
    /// Source file name for \*FN,<file>,mutoh.
    pub file_name: String,
    /// Band height in pixels.
    pub band_height: u32,
    /// Multi-pass print mode (1,2,4,6,8) — rendered into the PJL header and
    /// each band header.
    pub passes: u32,
    /// Bidirectional printing per pass.
    pub bidirectional: bool,
    /// UV lamp dose 0..=100 % per pass (0 = no UV chemistry).
    pub lamp_dose: u8,
    /// Cure finish: gloss (true) vs matte (false).
    pub cure_gloss: bool,
}

/// Per-band mode flags byte (bit0 = bidirectional, bit1 = gloss cure).
pub const BAND_FLAG_BIDI: u8 = 0x01;
pub const BAND_FLAG_GLOSS: u8 = 0x02;

impl Default for PrintStreamOptions {
    fn default() -> Self {
        Self {
            job: "job".into(),
            dpi: 300,
            media: "roll".into(),
            tac_percent: 300,
            mode: "CMYK8".into(),
            commands: crate::config::Config::default().print_commands,
            format: PrintFormat::Pjl,
            quality: 4,
            overlap: 4,
            file_name: "job".into(),
            band_height: 64,
            passes: 1,
            bidirectional: true,
            lamp_dose: 0,
            cure_gloss: true,
        }
    }
}

/// Strip C0 control bytes (incl. \r \n \x1b) and DEL from a substituted
/// value so a hostile job/media name cannot inject extra PJL lines.
pub fn sanitize_value(v: &str) -> String {
    v.chars()
        .filter(|c| {
            let u = *c as u32;
            !(u < 0x20 || u == 0x7f)
        })
        .collect()
}

/// Substitute `{placeholder}` tokens in a command line. All substituted
/// values are sanitized (control bytes stripped) — see `sanitize_value`.
pub fn render_command_line(tpl: &str, r: &Raster, opts: &PrintStreamOptions, band: u32, plane: &str) -> String {
    tpl.replace("{job}", &sanitize_value(&opts.job))
        .replace("{dpi}", &opts.dpi.to_string())
        .replace("{width}", &r.width.to_string())
        .replace("{height}", &r.height.to_string())
        .replace("{channels}", &r.planes.len().to_string())
        .replace("{tac}", &opts.tac_percent.to_string())
        .replace("{media}", &sanitize_value(&opts.media))
        .replace("{mode}", &sanitize_value(&opts.mode))
        .replace("{band}", &band.to_string())
        .replace("{plane}", &sanitize_value(plane))
        .replace("{passes}", &opts.passes.to_string())
        .replace("{direction}", if opts.bidirectional { "BIDI" } else { "UNI" })
        .replace("{cure}", if opts.cure_gloss { "GLOSS" } else { "MATTE" })
        .replace("{lamp}", &opts.lamp_dose.to_string())
}

/// Build a Mutoh PM stream: `\x07Mutoh_PM` + `*CMD;` lines + `\x1bE`, then
/// ESC-raster setup (`*r<S>S`, `*r<T>T`, `*r-<overlap>U`, `*r0A`) and per-band
/// `\x1b*b<count>M \x1b*b<count>V <packbits>` blocks, terminated by `\x1b*rC\x1bE`.
/// Structure matches the Mutoh LFP driver SDK .prn samples (fields mapped from
/// options; no sample bytes copied).
pub fn build_print_stream_mutoh_pm(raster: &Raster, opts: &PrintStreamOptions) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x07Mutoh_PM");
    let q = opts.quality.min(9);
    let passes = opts.passes.max(1).min(8);
    let fn_name = sanitize_value(&opts.file_name);
    let cmds = [
        "*ID800;".to_string(),
        "*TM1;".to_string(),
        format!("*PQ{q};"),
        format!("*IP,{passes};"),
        format!("*DN{passes};"),
        "*SW0;".to_string(),
        "*PS3;".to_string(),
        "*FH50;".to_string(),
        "*PH50;".to_string(),
        "*DH50;".to_string(),
        "*DF100;".to_string(),
        "*UC,100,100;".to_string(),
        format!("*FN,{fn_name},mutoh;"),
        "*FF;".to_string(),
    ];
    for c in &cmds {
        out.extend_from_slice(c.as_bytes());
    }
    out.extend_from_slice(b"\x1bE");
    // raster setup: S = width px, T = height px, overlap, start raster
    out.extend_from_slice(format!("\x1b*r{}S", raster.width).as_bytes());
    out.extend_from_slice(format!("\x1b*r{}T", raster.height).as_bytes());
    out.extend_from_slice(format!("\x1b*r-{}U", opts.overlap.max(0)).as_bytes());
    out.extend_from_slice(b"\x1b*r0A");
    // bands: one *b<M *b<V block per plane per band
    let bh = opts.band_height.max(1);
    let bands = crate::render::bands(raster.height, bh);
    let npix = (raster.width as usize)
        .checked_mul(raster.height as usize)
        .ok_or_else(|| Error::Render("print stream: pixel count overflow".into()))?;
    for plane in &raster.planes {
        if plane.data.len() < npix {
            return Err(Error::Render(format!(
                "plane '{}' too short: {} < {npix}",
                plane.name,
                plane.data.len()
            )));
        }
    }
    for &(y0, y1) in &bands {
        for plane in &raster.planes {
            let row = raster.width as usize;
            let mut raw = Vec::with_capacity(row * (y1 - y0) as usize);
            for y in y0..y1 {
                raw.extend_from_slice(&plane.data[(y as usize) * row..(y as usize + 1) * row]);
            }
            let comp = packbits_encode(&raw);
            let count = u32::try_from(comp.len())
                .map_err(|_| Error::Render("mutoh band exceeds u32 length".into()))?;
            out.extend_from_slice(format!("\x1b*b{count}M").as_bytes());
            out.extend_from_slice(format!("\x1b*b{count}V").as_bytes());
            out.extend_from_slice(&comp);
        }
    }
    out.extend_from_slice(b"\x1b*rC\x1bE");
    Ok(out)
}

/// Build the full print stream bytes for `raster`, dispatching through the
/// brand-agnostic format registry (`opts.format`).
pub fn build_print_stream(raster: &Raster, opts: &PrintStreamOptions) -> Result<Vec<u8>> {
    stream_builder(opts.format.as_str())?(raster, opts)
}

/// Generic PJL stream builder (registry entry "pjl").
pub fn build_print_stream_pjl(raster: &Raster, opts: &PrintStreamOptions) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    // --- PJL header ---
    out.extend_from_slice(b"\x1b%-12345X@PJL\r\n");
    for cmd in &opts.commands {
        let line = render_command_line(cmd, raster, opts, 0, "");
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(UEL);
    // --- framed PackBits bands ---
    let bh = opts.band_height.max(1);
    let bands: Vec<(u32, u32)> = crate::render::bands(raster.height, bh);
    out.extend_from_slice(&(bands.len() as u32).to_le_bytes());
    // validate every plane covers the full raster BEFORE slicing
    let npix = (raster.width as usize)
        .checked_mul(raster.height as usize)
        .ok_or_else(|| Error::Render("print stream: pixel count overflow".into()))?;
    for plane in &raster.planes {
        if plane.data.len() < npix {
            return Err(Error::Render(format!(
                "plane '{}' too short: {} < {npix}",
                plane.name,
                plane.data.len()
            )));
        }
    }
    for (bi, &(y0, y1)) in bands.iter().enumerate() {
        out.extend_from_slice(&(bi as u32).to_le_bytes());
        // per-band mode flags: bidi + cure finish + pass count in high bits
        let mut flags = 0u8;
        if opts.bidirectional {
            flags |= BAND_FLAG_BIDI;
        }
        if opts.cure_gloss {
            flags |= BAND_FLAG_GLOSS;
        }
        out.push(flags);
        out.push(opts.passes.min(255) as u8);
        out.extend_from_slice(&(raster.planes.len() as u32).to_le_bytes());
        for plane in &raster.planes {
            let row = raster.width as usize;
            let mut raw = Vec::with_capacity(row * (y1 - y0) as usize);
            for y in y0..y1 {
                raw.extend_from_slice(&plane.data[(y as usize) * row..(y as usize + 1) * row]);
            }
            let name = plane.name.as_bytes();
            if name.len() > 255 {
                return Err(Error::Render("plane name too long for print stream".into()));
            }
            let raw_len = u32::try_from(raw.len())
                .map_err(|_| Error::Render("print stream band exceeds u32 length".into()))?;
            out.push(name.len() as u8);
            out.extend_from_slice(name);
            out.extend_from_slice(&raw_len.to_le_bytes());
            out.extend_from_slice(&packbits_encode(&raw));
        }
    }
    Ok(out)
}

/// One decoded plane: (name, raw bytes).
pub type DecodedPlane = (String, Vec<u8>);
/// One decoded band: list of planes.
pub type DecodedBand = Vec<DecodedPlane>;

/// Parse a print stream back into (header lines, bands of planes).
/// Used by tests and by `.prn` inspection; never panics on bad input.
pub fn parse_print_stream(bytes: &[u8]) -> Result<(Vec<String>, Vec<DecodedBand>)> {
    if bytes.starts_with(b"\x07Mutoh_PM") {
        return parse_mutoh_pm(bytes);
    }
    // split header at the first UEL
    let uel_pos = bytes
        .windows(UEL.len())
        .position(|w| w == UEL)
        .ok_or_else(|| Error::Decode("print stream: no UEL terminator".into()))?;
    let header = String::from_utf8_lossy(&bytes[..uel_pos]).lines().map(|l| l.to_string()).collect();
    fn rd<'a>(bytes: &'a [u8], p: &mut usize, n: usize) -> Result<&'a [u8]> {
        let end = p.checked_add(n).ok_or_else(|| Error::Decode("print stream overflow".into()))?;
        if end > bytes.len() {
            return Err(Error::Decode("print stream truncated".into()));
        }
        let s = &bytes[*p..end];
        *p = end;
        Ok(s)
    }
    let mut p = uel_pos + UEL.len();
    let band_count = u32::from_le_bytes(rd(bytes, &mut p, 4)?.try_into().unwrap()) as usize;
    let mut bands = Vec::with_capacity(band_count.min(1 << 20));
    for _ in 0..band_count {
        let _band_idx = rd(bytes, &mut p, 4)?;
        let _flags = rd(bytes, &mut p, 1)?[0];
        let _passes = rd(bytes, &mut p, 1)?[0];
        let plane_count = u32::from_le_bytes(rd(bytes, &mut p, 4)?.try_into().unwrap()) as usize;
        let mut planes = Vec::with_capacity(plane_count.min(64));
        for _ in 0..plane_count {
            let nl = rd(bytes, &mut p, 1)?[0] as usize;
            let name = String::from_utf8_lossy(rd(bytes, &mut p, nl)?).to_string();
            let raw_len = u32::from_le_bytes(rd(bytes, &mut p, 4)?.try_into().unwrap()) as usize;
            if raw_len > MAX_RAW_LEN {
                return Err(Error::Decode("print stream: raw_len cap exceeded".into()));
            }
            // single-pass incremental decode: stops exactly at the frame end
            let (data, used) = packbits_decode_prefix(&bytes[p..], raw_len)?;
            p += used;
            planes.push((name, data));
        }
        bands.push(planes);
    }
    Ok((header, bands))
}

/// Cap on one band's decoded size in a print stream (256 MB).
pub const MAX_RAW_LEN: usize = 256 << 20;

/// Parse a Mutoh PM stream back into (header command lines, bands of planes).
/// Bands are `\x1b*b<count>M \x1b*b<count>V <count packbits bytes>`; plane names
/// are unknown in this format, so bands decode to a single unnamed plane each.
fn parse_mutoh_pm(bytes: &[u8]) -> Result<(Vec<String>, Vec<DecodedBand>)> {
    const HDR: &[u8] = b"\x07Mutoh_PM";
    let esc_e = bytes
        .windows(2)
        .position(|w| w == b"\x1bE")
        .ok_or_else(|| Error::Decode("mutoh: no ESC E after header".into()))?;
    let header = String::from_utf8_lossy(&bytes[HDR.len()..esc_e])
        .trim_end_matches('\x1b')
        .to_string();
    let mut lines = Vec::new();
    for part in header.split('*').filter(|s| !s.is_empty()) {
        lines.push(format!("*{part}"));
    }
    let mut p = esc_e + 2;
    let mut bands: Vec<DecodedBand> = Vec::new();
    while p + 2 < bytes.len() {
        if &bytes[p..p + 2] != b"\x1b*" {
            break; // end of raster section (e.g. \x1bE terminator)
        }
        match bytes[p + 2] as char {
            'b' => {
                // \x1b*b<count>M then \x1b*b<count>V then <count> packbits bytes
                let read_count = |mut q: usize, term: u8| -> Result<(usize, usize)> {
                    // q points just after "\x1b*b"
                    let start = q;
                    while q < bytes.len() && bytes[q].is_ascii_digit() {
                        q += 1;
                    }
                    if q >= bytes.len() || bytes[q] != term {
                        return Err(Error::Decode("mutoh: bad band header".into()));
                    }
                    let n: usize = std::str::from_utf8(&bytes[start..q])
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .ok_or_else(|| Error::Decode("mutoh: bad band count".into()))?;
                    Ok((n, q + 1))
                };
                let (count, after_m) = read_count(p + 3, b'M')?;
                if &bytes[after_m..after_m + 2] != b"\x1b*" || bytes[after_m + 2] as char != 'b' {
                    return Err(Error::Decode("mutoh: expected V block".into()));
                }
                let (count2, data_start) = read_count(after_m + 3, b'V')?;
                if count2 != count {
                    return Err(Error::Decode("mutoh: M/V count mismatch".into()));
                }
                let data_end = data_start
                    .checked_add(count)
                    .ok_or_else(|| Error::Decode("mutoh overflow".into()))?;
                if data_end > bytes.len() {
                    return Err(Error::Decode("mutoh: truncated band data".into()));
                }
                let raw = crate::compress::packbits_decode_auto(&bytes[data_start..data_end])?;
                bands.push(vec![(String::new(), raw)]);
                p = data_end;
            }
            _ => {
                // \x1b*r...X — skip to the terminator letter
                p += 3;
                while p < bytes.len() && !bytes[p].is_ascii_alphabetic() {
                    p += 1;
                }
                p += 1;
            }
        }
    }
    Ok((lines, bands))
}

/// Connect timeout for the print-stream socket.
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Write timeout for the print-stream socket.
pub const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Send a print stream to host:port over TCP (port 9100 convention).
/// Connect and write are time-bounded so an unroutable/blackholed peer
/// fails fast with a typed error instead of hanging the CLI.
pub fn send_print_stream(host: &str, port: u16, stream: &[u8]) -> Result<()> {
    let addr = (host, port);
    let mut s = TcpStream::connect_timeout(
        &addr
            .to_socket_addrs()
            .map_err(|e| Error::Io(std::io::Error::new(e.kind(), format!("resolve {host}:{port}: {e}"))))?
            .next()
            .ok_or_else(|| Error::Io(std::io::Error::other(format!("no address for {host}:{port}"))))?,
        CONNECT_TIMEOUT,
    )
    .map_err(|e| Error::Io(std::io::Error::new(e.kind(), format!("connect {host}:{port}: {e}"))))?;
    s.set_write_timeout(Some(WRITE_TIMEOUT))?;
    s.write_all(stream)?;
    s.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn raster() -> Raster {
        Raster {
            width: 8,
            height: 10,
            profile: ColorProfile::Cmyk,
            planes: (0..2)
                .map(|c| Plane {
                    name: ["C", "M"][c].into(),
                    data: (0..80u32).map(|i| if i % 4 == 0 { 250 } else { (i * 3 + c as u32) as u8 }).collect(),
                })
                .collect(),
        }
    }

    #[test]
    fn golden_stream_bytes_and_decode_back() {
        let r = raster();
        let opts = PrintStreamOptions {
            job: "test-job".into(),
            band_height: 4,
            ..Default::default()
        };
        let s1 = build_print_stream(&r, &opts).unwrap();
        let s2 = build_print_stream(&r, &opts).unwrap();
        assert_eq!(s1, s2, "byte-deterministic");
        assert!(s1.starts_with(b"\x1b%-12345X@PJL\r\n"));
        let (header, bands) = parse_print_stream(&s1).unwrap();
        assert!(header.iter().any(|l| l.contains("RESOLUTION = 300")), "dpi substituted: {header:?}");
        // bands: height 10 / band 4 -> 3 bands; each 2 planes
        assert_eq!(bands.len(), 3);
        assert_eq!(bands[0].len(), 2);
        assert_eq!(bands[0][0].0, "C");
        // band 0 covers rows 0..4 -> 8*4 = 32 bytes raw
        assert_eq!(bands[0][0].1.len(), 32);
        // reassembled plane C equals original rows
        let mut full = Vec::new();
        for b in &bands {
            full.extend_from_slice(&b[0].1);
        }
        assert_eq!(full, r.planes[0].data);
    }

    #[test]
    fn parse_rejects_garbage_without_panic() {
        assert!(parse_print_stream(b"").is_err());
        assert!(parse_print_stream(b"\x1b%-12345X@PJL\r\n").is_err());
        let r = std::panic::catch_unwind(|| parse_print_stream(&[0xffu8; 500]));
        assert!(r.is_ok());
    }

    #[test]
    fn hostile_raw_len_capped_and_truncated_tail_bounded() {
        // huge raw_len must be rejected by the cap, not expand
        let mut s = Vec::new();
        s.extend_from_slice(UEL);
        s.extend_from_slice(&1u32.to_le_bytes()); // 1 band
        s.extend_from_slice(&0u32.to_le_bytes()); // band idx
        s.extend_from_slice(&1u32.to_le_bytes()); // 1 plane
        s.push(1);
        s.extend_from_slice(b"C");
        s.extend_from_slice(&u32::MAX.to_le_bytes()); // hostile raw_len
        let r = std::panic::catch_unwind(|| parse_print_stream(&s));
        assert!(r.is_ok());
        assert!(r.unwrap().is_err(), "raw_len cap rejects hostile frame");
        // truncated tail: valid header, band claims a plane, then nothing
        let mut s2 = Vec::new();
        s2.extend_from_slice(UEL);
        s2.extend_from_slice(&1u32.to_le_bytes());
        s2.extend_from_slice(&0u32.to_le_bytes());
        s2.extend_from_slice(&1u32.to_le_bytes());
        assert!(parse_print_stream(&s2).is_err());
    }

    #[test]
    fn control_bytes_stripped_from_substitutions() {
        let r = raster();
        let opts = PrintStreamOptions {
            job: "evil\r\n@PJL SET X=1\x1b".into(),
            media: "me\nda".into(),
            ..Default::default()
        };
        let line = render_command_line("@PJL JOB NAME=\"{job}\" @PJL MEDIA={media}", &r, &opts, 0, "");
        assert!(!line.contains('\r') && !line.contains('\n') && !line.contains('\x1b'), "single line, no C0: {line:?}");
        assert!(line.contains("evil@PJL SET X=1"));
    }

    #[test]
    fn send_to_unroutable_fails_fast_typed() {
        // TEST-NET-1 (192.0.2.0/24, unroutable) must fail within the connect timeout
        let t0 = std::time::Instant::now();
        let r = send_print_stream("192.0.2.1", 9100, b"x");
        assert!(r.is_err());
        assert!(matches!(r.unwrap_err(), Error::Io(_)));
        assert!(t0.elapsed() < CONNECT_TIMEOUT + std::time::Duration::from_secs(10), "bounded time");
    }
}

#[cfg(test)]
mod r10_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn r() -> Raster {
        Raster {
            width: 4,
            height: 4,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "C".into(), data: vec![128u8; 16] }],
        }
    }

    #[test]
    fn stream_contains_cure_and_pass_commands() {
        let opts = PrintStreamOptions {
            commands: vec![
                "@PJL SET PASSES = {passes}".into(),
                "@PJL SET DIRECTION = {direction}".into(),
                "@PJL SET CURE = {cure}".into(),
                "@PJL SET LAMP = {lamp}".into(),
            ],
            passes: 4,
            bidirectional: false,
            lamp_dose: 80,
            cure_gloss: false,
            band_height: 4,
            ..Default::default()
        };
        let s = build_print_stream(&r(), &opts).unwrap();
        let text = String::from_utf8_lossy(&s);
        assert!(text.contains("PASSES = 4"));
        assert!(text.contains("DIRECTION = UNI"));
        assert!(text.contains("CURE = MATTE"));
        assert!(text.contains("LAMP = 80"));
        // band header carries flags (bidi off, matte) + pass count 4
        let uel = s.windows(UEL.len()).position(|w| w == UEL).unwrap() + UEL.len();
        let flags = s[uel + 8];
        let passes = s[uel + 9];
        assert_eq!(flags & BAND_FLAG_BIDI, 0, "uni-directional");
        assert_eq!(flags & BAND_FLAG_GLOSS, 0, "matte");
        assert_eq!(passes, 4);
        // still parseable
        let (_h, bands) = parse_print_stream(&s).unwrap();
        assert_eq!(bands.len(), 1);
        assert_eq!(bands[0][0].1, vec![128u8; 16]);
    }
}

#[cfg(test)]
mod mutoh_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn r() -> Raster {
        Raster {
            width: 8,
            height: 6,
            profile: ColorProfile::Cmyk,
            planes: (0..2)
                .map(|c| Plane {
                    name: ["C", "M"][c].into(),
                    data: (0..48u32).map(|i| if i % 5 == 0 { 240 } else { (i * 7 + c as u32) as u8 }).collect(),
                })
                .collect(),
        }
    }

    #[test]
    fn mutoh_pm_structure_and_roundtrip() {
        let opts = PrintStreamOptions {
            format: PrintFormat::MutohPm,
            job: "j".into(),
            file_name: "test.jpg".into(),
            passes: 4,
            quality: 4,
            overlap: 4,
            band_height: 3,
            ..Default::default()
        };
        let s1 = build_print_stream(&r(), &opts).unwrap();
        let s2 = build_print_stream(&r(), &opts).unwrap();
        assert_eq!(s1, s2, "byte-deterministic");
        assert!(s1.starts_with(b"\x07Mutoh_PM*ID800;*TM1;*PQ4;*IP,4;*DN4;"), "Mutoh_PM header");
        let text = String::from_utf8_lossy(&s1);
        assert!(text.contains("*FN,test.jpg,mutoh;*FF;"));
        assert!(text.contains("\x1bE\x1b*r8S\x1b*r6T\x1b*r-4U\x1b*r0A"), "raster setup");
        assert!(text.contains("\x1b*b"), "band blocks");
        assert!(s1.ends_with(b"\x1b*rC\x1bE"), "terminator");
        // round-trip: 2 planes x 2 bands = 4 band blocks
        let (lines, bands) = parse_print_stream(&s1).unwrap();
        assert!(lines.iter().any(|l| l == "*PQ4;"));
        assert!(lines.iter().any(|l| l == "*IP,4;"));
        assert_eq!(bands.len(), 4, "2 planes x 2 bands");
        // band 0 = plane C rows 0..3 -> 8*3 = 24 raw bytes
        assert_eq!(bands[0][0].1.len(), 24);
        assert_eq!(bands[0][0].1, r().planes[0].data[..24]);
    }

    #[test]
    fn mutoh_pm_rejects_short_plane() {
        let mut bad = r();
        bad.planes[1].data.truncate(10);
        let opts = PrintStreamOptions {
            format: PrintFormat::MutohPm,
            ..Default::default()
        };
        assert!(build_print_stream(&bad, &opts).is_err());
    }
}
