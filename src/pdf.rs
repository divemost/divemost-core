//! Pure-Rust minimal PDF engine: object parser, xref table/stream,
//! FlateDecode streams, page tree, page boxes. This crate is GPL-3.0-only;
//! its dependencies are MIT/Apache-compatible. Panic-free on malformed
//! input — every parse error is an `Error::Decode`.

use std::collections::HashMap;

use crate::error::{Error, Result};

/// A parsed PDF object.
#[derive(Debug, Clone, PartialEq)]
pub enum Obj {
    Null,
    Bool(bool),
    Num(f64),
    Str(Vec<u8>),
    Name(String),
    Array(Vec<Obj>),
    Dict(HashMap<String, Obj>),
    Ref(u32, u32),
    Stream(HashMap<String, Obj>, Vec<u8>),
}

impl Obj {
    pub fn as_dict(&self) -> Option<&HashMap<String, Obj>> {
        match self {
            Obj::Dict(d) => Some(d),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&[Obj]> {
        match self {
            Obj::Array(a) => Some(a),
            _ => None,
        }
    }
    pub fn as_num(&self) -> Option<f64> {
        match self {
            Obj::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_name(&self) -> Option<&str> {
        match self {
            Obj::Name(n) => Some(n),
            _ => None,
        }
    }
    pub fn get<'a>(&'a self, key: &str) -> Option<&'a Obj> {
        self.as_dict().and_then(|d| d.get(key))
    }
}

/// A parsed PDF document.
pub struct Document {
    pub objects: HashMap<(u32, u32), Obj>,
    pub root: u32,
    pub pages: Vec<Page>,
}

/// One page: object number, size in points, crop box, contents, resources.
#[derive(Debug, Clone)]
pub struct Page {
    pub obj_num: u32,
    /// MediaBox [x0 y0 x1 y1] in points.
    pub media_box: [f64; 4],
    /// CropBox, defaults to MediaBox.
    pub crop_box: [f64; 4],
    /// Undecoded Contents object (stream or array of streams); decoded lazily
    /// per page via `page_contents` so hostile files can't force eager decodes.
    pub contents: Option<Obj>,
    pub resources: HashMap<String, Obj>,
}

/// Decode a page's content stream(s) on demand (lazy per page).
pub fn page_contents(
    objects: &HashMap<(u32, u32), Obj>,
    page: &Page,
) -> Result<Vec<u8>> {
    let resolve = |o: &Obj| -> Obj {
        match o {
            Obj::Ref(n, g) => objects.get(&(*n, *g)).cloned().unwrap_or(Obj::Null),
            other => other.clone(),
        }
    };
    /// Cap on total decoded content bytes per page (decompression-bomb guard).
    const MAX_CONTENT_BYTES: u64 = 1024 * 1024 * 1024; // 1 GB
    let mut total: u64 = 0;
    let mut push = |buf: &mut Vec<u8>, chunk: &[u8]| -> Result<()> {
        total = total
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| Error::Decode("page contents exceed 1GB cap".into()))?;
        if total > MAX_CONTENT_BYTES {
            return Err(Error::Decode("page contents exceed 1GB cap".into()));
        }
        buf.extend_from_slice(chunk);
        Ok(())
    };
    match &page.contents {
        Some(other) => match resolve(other) {
            Obj::Stream(d, raw) => {
                let decoded = decode_stream(&d, raw)?;
                let mut buf = Vec::new();
                push(&mut buf, &decoded)?;
                Ok(buf)
            }
            Obj::Array(arr) => {
                let mut buf = Vec::new();
                for c in &arr {
                    if let Obj::Stream(d, raw) = resolve(c) {
                        let decoded = decode_stream(&d, raw)?;
                        push(&mut buf, &decoded)?;
                        push(&mut buf, b"\n")?;
                    }
                }
                Ok(buf)
            }
            _ => Ok(Vec::new()),
        },
        None => Ok(Vec::new()),
    }
}

struct Parser<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.data.get(self.pos) {
            if b == b' ' || b == b'\t' || b == b'\r' || b == b'\n' || b == 0 {
                self.pos += 1;
            } else if b == b'%' {
                while let Some(&c) = self.data.get(self.pos) {
                    self.pos += 1;
                    if c == b'\n' || c == b'\r' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn parse_object(&mut self) -> Result<Obj> {
        self.skip_ws();
        match self.peek() {
            Some(b'<') => {
                if self.data.get(self.pos + 1) == Some(&b'<') {
                    self.pos += 2;
                    let mut d = HashMap::new();
                    loop {
                        self.skip_ws();
                        if self.data.get(self.pos..self.pos + 2) == Some(b">>") {
                            self.pos += 2;
                            break;
                        }
                        let key = match self.parse_object()? {
                            Obj::Name(n) => n,
                            _ => return Err(Error::Decode("dict key not a name".into())),
                        };
                        let val = self.parse_object()?;
                        d.insert(key, val);
                    }
                    // stream?
                    let save = self.pos;
                    self.skip_ws();
                    if self.data.get(self.pos..self.pos + 6) == Some(b"stream") {
                        self.pos += 6;
                        if self.peek() == Some(b'\r') {
                            self.pos += 1;
                        }
                        if self.peek() == Some(b'\n') {
                            self.pos += 1;
                        }
                        let len_f = d.get("Length").and_then(|o| o.as_num()).unwrap_or(0.0);
                        if !(0.0..=self.data.len() as f64).contains(&len_f) {
                            return Err(Error::Decode("bad stream length".into()));
                        }
                        let len = len_f as usize;
                        let end = self
                            .pos
                            .checked_add(len)
                            .ok_or_else(|| Error::Decode("stream length overflow".into()))?;
                        let raw = self
                            .data
                            .get(self.pos..end)
                            .ok_or_else(|| Error::Decode("stream out of bounds".into()))?
                            .to_vec();
                        self.pos = end;
                        return Ok(Obj::Stream(d, raw));
                    }
                    self.pos = save;
                    Ok(Obj::Dict(d))
                } else {
                    // hex string
                    self.pos += 1;
                    let mut s = Vec::new();
                    while let Some(&b) = self.data.get(self.pos) {
                        if b == b'>' {
                            self.pos += 1;
                            break;
                        }
                        let hi = (b as char).to_digit(16);
                        self.pos += 1;
                        let lo = self.data.get(self.pos).map(|&c| (c as char).to_digit(16));
                        if lo.is_some() {
                            self.pos += 1; // consume the low nibble
                        }
                        if let Some(h) = hi {
                            let l = lo.flatten().unwrap_or(0);
                            s.push((h * 16 + l) as u8);
                        }
                    }
                    Ok(Obj::Str(s))
                }
            }
            Some(b'(') => {
                self.pos += 1;
                let mut s = Vec::new();
                let mut depth = 1i32;
                while let Some(&b) = self.data.get(self.pos) {
                    self.pos += 1;
                    match b {
                        b'(' => {
                            depth += 1;
                            s.push(b);
                        }
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                            s.push(b);
                        }
                        b'\\' => {
                            if let Some(&e) = self.data.get(self.pos) {
                                self.pos += 1;
                                s.push(e);
                            }
                        }
                        _ => s.push(b),
                    }
                }
                Ok(Obj::Str(s))
            }
            Some(b'/') => {
                self.pos += 1;
                let start = self.pos;
                while let Some(&b) = self.data.get(self.pos) {
                    if b.is_ascii_whitespace() || b"<>[]()/{%".contains(&b) {
                        break;
                    }
                    self.pos += 1;
                }
                let name = String::from_utf8_lossy(&self.data[start..self.pos]).to_string();
                Ok(Obj::Name(name))
            }
            Some(b'[') => {
                self.pos += 1;
                let mut a = Vec::new();
                loop {
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        break;
                    }
                    if self.pos >= self.data.len() {
                        return Err(Error::Decode("unterminated array".into()));
                    }
                    a.push(self.parse_object()?);
                }
                Ok(Obj::Array(a))
            }
            Some(b't') if self.data.get(self.pos..self.pos + 4) == Some(b"true") => {
                self.pos += 4;
                Ok(Obj::Bool(true))
            }
            Some(b'f') if self.data.get(self.pos..self.pos + 5) == Some(b"false") => {
                self.pos += 5;
                Ok(Obj::Bool(false))
            }
            Some(b'n') if self.data.get(self.pos..self.pos + 4) == Some(b"null") => {
                self.pos += 4;
                Ok(Obj::Null)
            }
            Some(_) => {
                // number or indirect ref
                let start = self.pos;
                while let Some(&b) = self.data.get(self.pos) {
                    if b.is_ascii_whitespace() || b"<>[]()/{%".contains(&b) {
                        break;
                    }
                    self.pos += 1;
                }
                let tok = &self.data[start..self.pos];
                let text = String::from_utf8_lossy(tok);
                if let Ok(n) = text.parse::<f64>() {
                    // maybe "num gen R"
                    let save = self.pos;
                    self.skip_ws();
                    let start2 = self.pos;
                    while let Some(&b) = self.data.get(self.pos) {
                        if b.is_ascii_whitespace() || b"<>[]()/{%".contains(&b) {
                            break;
                        }
                        self.pos += 1;
                    }
                    let tok2 = String::from_utf8_lossy(&self.data[start2..self.pos]);
                    if let (Ok(g), Ok(_)) = (tok2.parse::<u32>(), self.peek_name_r()) {
                        return Ok(Obj::Ref(
                            n as u32,
                            g,
                        ));
                    }
                    self.pos = save;
                    Ok(Obj::Num(n))
                } else {
                    Err(Error::Decode(format!("bad token: {text}")))
                }
            }
            None => Err(Error::Decode("unexpected EOF".into())),
        }
    }

    fn peek_name_r(&mut self) -> Result<u32> {
        self.skip_ws();
        let start = self.pos;
        while let Some(&b) = self.data.get(self.pos) {
            if b.is_ascii_whitespace() || b"<>[]()/{%".contains(&b) {
                break;
            }
            self.pos += 1;
        }
        let tok = String::from_utf8_lossy(&self.data[start..self.pos]);
        if tok == "R" {
            // need gen before R; we already consumed gen as tok2... handled by caller
            Ok(1)
        } else {
            Err(Error::Decode("not R".into()))
        }
    }
}

/// Parse a whole PDF file into a Document with resolved page list.
pub fn parse_pdf(data: &[u8]) -> Result<Document> {
    if data.len() < 8 || !data.starts_with(b"%PDF-") {
        return Err(Error::Decode("not a PDF (missing %PDF- header)".into()));
    }
    // find startxref
    let tail = &data[data.len().saturating_sub(2048).min(data.len())..];
    let sx = find_keyword(tail, b"startxref")
        .ok_or_else(|| Error::Decode("no startxref".into()))?;
    let xref_off = parse_usize(&tail[sx..]).ok_or_else(|| Error::Decode("bad startxref".into()))?;
    let (objects, trailer) = load_xref(data, xref_off)?;
    let root = trailer
        .get("Root")
        .and_then(|o| match o {
            Obj::Ref(n, _) => Some(*n),
            _ => None,
        })
        .ok_or_else(|| Error::Decode("no Root".into()))?;
    let resolve = |o: &Obj| -> Obj {
        match o {
            Obj::Ref(n, g) => objects.get(&(*n, *g)).cloned().unwrap_or(Obj::Null),
            other => other.clone(),
        }
    };
    let catalog = resolve(&trailer.get("Root").cloned().unwrap_or(Obj::Null));
    let pages_ref = catalog.get("Pages").cloned().unwrap_or(Obj::Null);
    let mut page_nums = Vec::new();
    collect_pages(&pages_ref, &resolve, &mut page_nums, 0)?;
    let mut pages = Vec::new();
    for num in page_nums {
        let obj = objects
            .get(&(num, 0))
            .cloned()
            .ok_or_else(|| Error::Decode("missing page object".into()))?;
        let dict = obj.as_dict().cloned().unwrap_or_default();
        let media_box = get_box(&dict, "MediaBox", &resolve).unwrap_or([0.0, 0.0, 612.0, 792.0]);
        let crop_box = get_box(&dict, "CropBox", &resolve).unwrap_or(media_box);
        let contents = dict.get("Contents").cloned();
        let resources = match resolve(&dict.get("Resources").cloned().unwrap_or(Obj::Null)) {
            Obj::Dict(d) => d,
            _ => HashMap::new(),
        };
        pages.push(Page {
            obj_num: num,
            media_box,
            crop_box,
            contents,
            resources,
        });
    }
    Ok(Document {
        objects,
        root,
        pages,
    })
}

fn find_keyword(data: &[u8], kw: &[u8]) -> Option<usize> {
    data.windows(kw.len())
        .rposition(|w| w == kw)
        .map(|i| i + kw.len())
}

fn parse_usize(data: &[u8]) -> Option<usize> {
    let s = String::from_utf8_lossy(data);
    s.split_whitespace().next()?.parse().ok()
}

type XrefTables = (HashMap<(u32, u32), Obj>, HashMap<String, Obj>);

fn load_xref(data: &[u8], mut off: usize) -> Result<XrefTables> {
    let mut objects = HashMap::new();
    let mut trailer = HashMap::new();
    for _ in 0..64 {
        // xref table or stream
        let mut p = Parser::new(&data[off.min(data.len())..]);
        p.skip_ws();
        if data.get(off..off.saturating_add(4)) == Some(b"xref") {
            off = off.saturating_add(4);
            loop {
                let mut q = Parser::new(data.get(off..).unwrap_or(&[]));
                q.skip_ws();
                if data.get(off.saturating_add(q.pos)..off.saturating_add(q.pos).saturating_add(7)) == Some(b"trailer") {
                    off = off.saturating_add(q.pos).saturating_add(7);
                    break;
                }
                let start = q.parse_object().and_then(|o| o.as_num().ok_or_else(|| Error::Decode("bad xref subsection".into())))? as u32;
                let count = q.parse_object().and_then(|o| o.as_num().ok_or_else(|| Error::Decode("bad xref count".into())))? as usize;
                off = off.saturating_add(q.pos);
                while matches!(data.get(off), Some(b' ' | b'\n' | b'\r' | b'\t')) {
                    off = off.saturating_add(1);
                }
                // cap count by remaining bytes so a hostile header can't loop OOB
                let count = count.min((data.len().saturating_sub(off)) / 20);
                for i in 0..count {
                    let entry = data
                        .get(off..off + 20)
                        .ok_or_else(|| Error::Decode("truncated xref entry".into()))?;
                    let entry_off = parse_usize(&entry[..10]).unwrap_or(0);
                    let gen = parse_usize(&entry[11..16]).unwrap_or(0) as u32;
                    let kind = entry.get(17).copied().unwrap_or(b'n');
                    off = off.saturating_add(20);
                    if kind == b'n' && entry_off > 0 {
                        let obj = parse_indirect(data, entry_off)?;
                        objects.insert((start + i as u32, gen), obj);
                    }
                }
            }
            let mut t = Parser::new(data.get(off..).unwrap_or(&[]));
            if let Ok(Obj::Dict(d)) = t.parse_object() {
                trailer = d;
            }
            if let Some(Obj::Ref(_, _)) = trailer.get("Prev") {
                if let Some(Obj::Num(prev)) = trailer.get("Prev") {
                    off = *prev as usize;
                    continue;
                }
            }
            break;
        } else {
            // xref stream
            let obj = parse_indirect(data, off)?;
            if let Obj::Stream(d, raw) = obj {
                let decoded = decode_stream(&d, raw)?;
                let w = d.get("W").and_then(|o| o.as_array()).unwrap_or(&[]);
                let w: Vec<usize> = w.iter().filter_map(|o| o.as_num().map(|v| v as usize)).collect();
                let size = d.get("Size").and_then(|o| o.as_num()).unwrap_or(0.0) as usize;
                if w.len() == 3 {
                    let rowlen = w
                        .iter()
                        .try_fold(0usize, |acc, &x| acc.checked_add(x))
                        .ok_or_else(|| Error::Decode("xref stream /W row overflow".into()))?;
                    if rowlen == 0 {
                        return Err(Error::Decode("xref stream /W row length is zero".into()));
                    }
                    let mut pos = 0usize;
                    let mut idx = 0u32;
                    while pos.checked_add(rowlen).is_some_and(|e| e <= decoded.len()) && idx < size as u32 {
                        let mut fields = Vec::new();
                        let mut o = pos;
                        for &ww in &w {
                            let v = decoded.get(o..o.saturating_add(ww)).map(|s| {
                                s.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64)
                            }).unwrap_or(0);
                            fields.push(v);
                            o = o.saturating_add(ww);
                        }
                        pos = o;
                        let (kind, f2, f3) = (fields[0], fields[1], fields[2]);
                        if kind == 1 && f2 > 0 {
                            let o2 = parse_indirect(data, f2 as usize)?;
                            objects.insert((idx, f3 as u32), o2);
                        }
                        idx += 1;
                    }
                }
                trailer = d;
                if let Some(Obj::Num(prev)) = trailer.get("Prev") {
                    off = *prev as usize;
                    continue;
                }
            }
            break;
        }
    }
    Ok((objects, trailer))
}

fn parse_indirect(data: &[u8], off: usize) -> Result<Obj> {
    let mut p = Parser::new(&data[off.min(data.len())..]);
    let _num = p.parse_object()?;
    let _gen = p.parse_object()?;
    p.skip_ws();
    if p.data.get(p.pos..p.pos + 3) == Some(b"obj") {
        p.pos += 3;
    }
    let obj = p.parse_object()?;
    Ok(obj)
}

fn collect_pages(
    node: &Obj,
    resolve: &dyn Fn(&Obj) -> Obj,
    out: &mut Vec<u32>,
    depth: u32,
) -> Result<()> {
    if depth > 32 {
        return Err(Error::Decode("page tree too deep".into()));
    }
    let resolved = resolve(node);
    let dict = resolved
        .as_dict()
        .ok_or_else(|| Error::Decode("page node not dict".into()))?;
    if dict.get("Type").and_then(|t| t.as_name()) == Some("Page") {
        // thread the real object number from the reference; a direct (non-ref)
        // page node can't be addressed, so skip it gracefully
        match node {
            Obj::Ref(n, _) => out.push(*n),
            _ => tracing::warn!("page tree contains a direct /Page node; skipping"),
        }
        return Ok(());
    }
    if let Some(kids) = dict.get("Kids").and_then(|k| k.as_array()) {
        for kid in kids {
            collect_pages(kid, resolve, out, depth + 1)?;
        }
    }
    Ok(())
}

fn get_box(
    dict: &HashMap<String, Obj>,
    key: &str,
    resolve: &dyn Fn(&Obj) -> Obj,
) -> Option<[f64; 4]> {
    let b = resolve(dict.get(key)?);
    let a = b.as_array()?;
    if a.len() != 4 {
        return None;
    }
    Some([
        a[0].as_num()?,
        a[1].as_num()?,
        a[2].as_num()?,
        a[3].as_num()?,
    ])
}

/// Decode a stream per its Filter (FlateDecode supported; DCT passthrough).
pub fn decode_stream(dict: &HashMap<String, Obj>, raw: Vec<u8>) -> Result<Vec<u8>> {
    let filter = dict.get("Filter");
    let filters: Vec<String> = match filter {
        Some(Obj::Name(n)) => vec![n.clone()],
        Some(Obj::Array(a)) => a.iter().filter_map(|o| o.as_name().map(String::from)).collect(),
        _ => Vec::new(),
    };
    let mut data = raw;
    for f in &filters {
        match f.as_str() {
            "FlateDecode" | "Fl" => {
                use std::io::Read;
                /// Cap on decompressed stream size (zip-bomb guard).
                const MAX_DECODED: u64 = 256 * 1024 * 1024;
                let mut dec = flate2::read::ZlibDecoder::new(&data[..]).take(MAX_DECODED + 1);
                let mut out = Vec::new();
                dec.read_to_end(&mut out)
                    .map_err(|e| Error::Decode(format!("flate: {e}")))?;
                if out.len() as u64 > MAX_DECODED {
                    return Err(Error::Decode("flate stream exceeds 256MB limit".into()));
                }
                data = out;
            }
            "DCTDecode" | "DCT" => return Ok(data), // JPEG passthrough for image XObjects
            other => return Err(Error::Decode(format!("unsupported filter: {other}"))),
        }
    }
    Ok(data)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Minimal PDF writer used by tests: objects + classic xref table.
    pub fn build_pdf(objects: &[&[u8]]) -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = vec![0usize];
        for (i, o) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(o);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for off in &offsets[1..] {
            pdf.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
                objects.len() + 1,
                xref
            )
            .as_bytes(),
        );
        pdf
    }

    pub fn sample_pdf(content: &[u8]) -> Vec<u8> {
        build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>",
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /CropBox [10 10 90 40] /Contents 4 0 R /Resources << >> >>",
            {
                let mut o = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
                o.extend_from_slice(content);
                o.extend_from_slice(b"\nendstream");
                Box::leak(o.into_boxed_slice())
            },
        ])
    }

    #[test]
    fn parses_simple_pdf() {
        let pdf = sample_pdf(b"0 0 1 rg 10 10 20 20 re f\n");
        let doc = parse_pdf(&pdf).unwrap();
        assert_eq!(doc.pages.len(), 1);
        assert_eq!(doc.pages[0].media_box, [0.0, 0.0, 100.0, 50.0]);
        assert_eq!(doc.pages[0].crop_box, [10.0, 10.0, 90.0, 40.0]);
        let c = page_contents(&doc.objects, &doc.pages[0]).unwrap();
        assert!(String::from_utf8_lossy(&c).contains("re f"));
    }

    #[test]
    fn flate_stream_decodes() {
        use std::io::Write;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(b"BT /F1 12 Tf 10 10 Td (Hi) Tj ET").unwrap();
        let raw = enc.finish().unwrap();
        let mut stream_obj = format!("<< /Length {} /Filter /FlateDecode >>\nstream\n", raw.len()).into_bytes();
        stream_obj.extend_from_slice(&raw);
        stream_obj.extend_from_slice(b"\nendstream");
        let pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>",
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /Contents 4 0 R /Resources << >> >>",
            Box::leak(stream_obj.into_boxed_slice()),
        ]);
        let doc = parse_pdf(&pdf).unwrap();
        let c = page_contents(&doc.objects, &doc.pages[0]).unwrap();
        assert!(String::from_utf8_lossy(&c).contains("(Hi) Tj"));
    }

    #[test]
    fn corrupt_pdf_no_panic() {
        for bad in [
            &b""[..],
            b"%PDF-1.4 garbage",
            b"%PDF-1.4\n1 0 obj << >> endobj\n",
            &[0u8; 500][..],
        ] {
            let r = std::panic::catch_unwind(|| parse_pdf(bad));
            assert!(r.is_ok(), "panicked on corrupt pdf");
            assert!(r.unwrap().is_err());
        }
    }
}
