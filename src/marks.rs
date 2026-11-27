//! Print marks: crop / registration / trim marks and a job slug drawn into
//! the margin around the image area. Pure Rust, deterministic, cross-platform.

use crate::raster::{Plane, Raster};

/// Marks configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarksConfig {
    pub crop: bool,
    pub registration: bool,
    pub trim: bool,
    pub slug: Option<String>,
    /// Margin width in pixels around the image area.
    pub margin: u32,
    /// Ink value used for marks in every plane (255 = full ink).
    pub ink: u8,
}

impl Default for MarksConfig {
    fn default() -> Self {
        Self {
            crop: true,
            registration: true,
            trim: true,
            slug: None,
            margin: 24,
            ink: 255,
        }
    }
}

/// Expand a raster by `margin` px on every side (white/0) and draw marks.
/// Checked u64 math for w*h; typed error on overflow or > address space.
pub fn draw_marks(raster: &Raster, cfg: &MarksConfig) -> crate::error::Result<Raster> {
    let m = cfg.margin;
    if m == 0 {
        return Ok(raster.clone());
    }
    let w = (raster.width as u64)
        .checked_add(2 * m as u64)
        .ok_or_else(|| crate::error::Error::Render("marks: width overflow".into()))?;
    let h = (raster.height as u64)
        .checked_add(2 * m as u64)
        .ok_or_else(|| crate::error::Error::Render("marks: height overflow".into()))?;
    let npix = w
        .checked_mul(h)
        .ok_or_else(|| crate::error::Error::Render("marks: pixel count overflow".into()))?;
    if npix > isize::MAX as u64 {
        return Err(crate::error::Error::Render("marks: raster too large".into()));
    }
    let (w, h) = (w as u32, h as u32);
    let mut out = Raster {
        width: w,
        height: h,
        profile: raster.profile,
        planes: raster
            .planes
            .iter()
            .map(|p| Plane { name: p.name.clone(), data: vec![0u8; npix as usize] })
            .collect(),
    };
    // copy image into the center
    for (pi, plane) in raster.planes.iter().enumerate() {
        for y in 0..raster.height {
            let src = (y * raster.width) as usize;
            let dst = ((y + m) * w + m) as usize;
            out.planes[pi].data[dst..dst + raster.width as usize]
                .copy_from_slice(&plane.data[src..src + raster.width as usize]);
        }
    }
    let set = |out: &mut Raster, x: u32, y: u32| {
        if x < w && y < h {
            let i = (y * w + x) as usize;
            for plane in &mut out.planes {
                plane.data[i] = cfg.ink;
            }
        }
    };
    let hline = |out: &mut Raster, x0: u32, y: u32, len: u32| {
        for x in x0..x0 + len {
            set(out, x, y);
        }
    };
    let vline = |out: &mut Raster, x: u32, y0: u32, len: u32| {
        for y in y0..y0 + len {
            set(out, x, y);
        }
    };
    let iw = raster.width; // image width
    let ih = raster.height;
    if cfg.crop {
        // crop marks at the four image corners, offset into the margin
        let off = m / 2;
        // top-left
        hline(&mut out, 0, m - off, m - 1);
        vline(&mut out, m - off, 0, m - 1);
        // top-right
        hline(&mut out, m + iw + 1, m - off, m - 1);
        vline(&mut out, m + iw + off, 0, m - 1);
        // bottom-left
        hline(&mut out, 0, m + ih + off, m - 1);
        vline(&mut out, m - off, m + ih + 1, m - 1);
        // bottom-right
        hline(&mut out, m + iw + 1, m + ih + off, m - 1);
        vline(&mut out, m + iw + off, m + ih + 1, m - 1);
    }
    if cfg.trim {
        // trim lines: full-width horizontal lines at image top/bottom edges
        hline(&mut out, m, m - 1, iw);
        hline(&mut out, m, m + ih, iw);
    }
    if cfg.registration {
        // registration crosses at midpoints of each side
        let cx = m + iw / 2;
        let cy = m + ih / 2;
        for (mx, my) in [(cx, m / 2), (cx, m + ih + m / 2), (m / 2, cy), (m + iw + m / 2, cy)] {
            let r = m / 4;
            hline(&mut out, mx - r, my, 2 * r + 1);
            vline(&mut out, mx, my - r, 2 * r + 1);
        }
    }
    if let Some(slug) = &cfg.slug {
        draw_slug(&mut out, slug, m + 2, h - m / 2, cfg.ink);
    }
    Ok(out)
}

/// Minimal 5x7 bitmap font for ASCII 32..=90 (slug text).
fn glyph(ch: u8) -> [u8; 7] {
    const F: [[u8; 7]; 59] = [
        [0x00,0x00,0x00,0x00,0x00,0x00,0x00], // 32 space
        [0x00,0x00,0x5F,0x00,0x00,0x00,0x00], // 33 !
        [0x00,0x07,0x00,0x07,0x00,0x00,0x00], // 34 "
        [0x14,0x7F,0x14,0x7F,0x14,0x00,0x00], // 35 #
        [0x24,0x2A,0x7F,0x2A,0x12,0x00,0x00], // 36 $
        [0x23,0x13,0x08,0x64,0x62,0x00,0x00], // 37 %
        [0x36,0x49,0x55,0x22,0x50,0x00,0x00], // 38 &
        [0x00,0x05,0x03,0x00,0x00,0x00,0x00], // 39 '
        [0x00,0x1C,0x22,0x41,0x00,0x00,0x00], // 40 (
        [0x00,0x41,0x22,0x1C,0x00,0x00,0x00], // 41 )
        [0x14,0x08,0x3E,0x08,0x14,0x00,0x00], // 42 *
        [0x08,0x08,0x3E,0x08,0x08,0x00,0x00], // 43 +
        [0x00,0x50,0x30,0x00,0x00,0x00,0x00], // 44 ,
        [0x08,0x08,0x08,0x08,0x08,0x00,0x00], // 45 -
        [0x00,0x60,0x60,0x00,0x00,0x00,0x00], // 46 .
        [0x20,0x10,0x08,0x04,0x02,0x00,0x00], // 47 /
        [0x3E,0x51,0x49,0x45,0x3E,0x00,0x00], // 48 0
        [0x00,0x42,0x7F,0x40,0x00,0x00,0x00], // 49 1
        [0x42,0x61,0x51,0x49,0x46,0x00,0x00], // 50 2
        [0x21,0x41,0x45,0x4B,0x31,0x00,0x00], // 51 3
        [0x18,0x14,0x12,0x7F,0x10,0x00,0x00], // 52 4
        [0x27,0x45,0x45,0x45,0x39,0x00,0x00], // 53 5
        [0x3C,0x4A,0x49,0x49,0x30,0x00,0x00], // 54 6
        [0x01,0x71,0x09,0x05,0x03,0x00,0x00], // 55 7
        [0x36,0x49,0x49,0x49,0x36,0x00,0x00], // 56 8
        [0x06,0x49,0x49,0x29,0x1E,0x00,0x00], // 57 9
        [0x00,0x36,0x36,0x00,0x00,0x00,0x00], // 58 :
        [0x00,0x56,0x36,0x00,0x00,0x00,0x00], // 59 ;
        [0x08,0x14,0x22,0x41,0x00,0x00,0x00], // 60 <
        [0x14,0x14,0x14,0x14,0x14,0x00,0x00], // 61 =
        [0x00,0x41,0x22,0x14,0x08,0x00,0x00], // 62 >
        [0x02,0x01,0x51,0x09,0x06,0x00,0x00], // 63 ?
        [0x32,0x49,0x79,0x41,0x3E,0x00,0x00], // 64 @
        [0x7E,0x11,0x11,0x11,0x7E,0x00,0x00], // 65 A
        [0x7F,0x49,0x49,0x49,0x36,0x00,0x00], // 66 B
        [0x3E,0x41,0x41,0x41,0x22,0x00,0x00], // 67 C
        [0x7F,0x41,0x41,0x22,0x1C,0x00,0x00], // 68 D
        [0x7F,0x49,0x49,0x49,0x41,0x00,0x00], // 69 E
        [0x7F,0x09,0x09,0x09,0x01,0x00,0x00], // 70 F
        [0x3E,0x41,0x49,0x49,0x7A,0x00,0x00], // 71 G
        [0x7F,0x08,0x08,0x08,0x7F,0x00,0x00], // 72 H
        [0x00,0x41,0x7F,0x41,0x00,0x00,0x00], // 73 I
        [0x20,0x40,0x41,0x3F,0x01,0x00,0x00], // 74 J
        [0x7F,0x08,0x14,0x22,0x41,0x00,0x00], // 75 K
        [0x7F,0x40,0x40,0x40,0x40,0x00,0x00], // 76 L
        [0x7F,0x02,0x0C,0x02,0x7F,0x00,0x00], // 77 M
        [0x7F,0x04,0x08,0x10,0x7F,0x00,0x00], // 78 N
        [0x3E,0x41,0x41,0x41,0x3E,0x00,0x00], // 79 O
        [0x7F,0x09,0x09,0x09,0x06,0x00,0x00], // 80 P
        [0x3E,0x41,0x51,0x21,0x5E,0x00,0x00], // 81 Q
        [0x7F,0x09,0x19,0x29,0x46,0x00,0x00], // 82 R
        [0x46,0x49,0x49,0x49,0x31,0x00,0x00], // 83 S
        [0x01,0x01,0x7F,0x01,0x01,0x00,0x00], // 84 T
        [0x3F,0x40,0x40,0x40,0x3F,0x00,0x00], // 85 U
        [0x1F,0x20,0x40,0x20,0x1F,0x00,0x00], // 86 V
        [0x3F,0x40,0x38,0x40,0x3F,0x00,0x00], // 87 W
        [0x63,0x14,0x08,0x14,0x63,0x00,0x00], // 88 X
        [0x07,0x08,0x70,0x08,0x07,0x00,0x00], // 89 Y
        [0x61,0x51,0x49,0x45,0x43,0x00,0x00], // 90 Z
    ];
    let idx = (ch as usize).saturating_sub(32).min(58);
    F[idx]
}

/// Draw text at (x, y) top-left using the 5x7 font (shared with VDP zones).
pub fn draw_text_5x7(raster: &mut Raster, text: &str, x: u32, y: u32, ink: u8) {
    draw_slug(raster, text, x, y, ink)
}

/// Draw slug text at (x, y) top-left, 5x7 glyphs with 1px spacing, scaled 1x.
fn draw_slug(raster: &mut Raster, text: &str, x: u32, y: u32, ink: u8) {
    let mut cx = x;
    for &b in text.as_bytes() {
        let ch = if b.is_ascii_lowercase() { b.to_ascii_uppercase() } else { b };
        let g = glyph(ch);
        for (row, bits) in g.iter().enumerate() {
            for col in 0..5 {
                if bits & (0x10 >> col) != 0 {
                    let px = cx + col;
                    let py = y + row as u32;
                    if px < raster.width && py < raster.height {
                        let i = (py * raster.width + px) as usize;
                        for plane in &mut raster.planes {
                            plane.data[i] = ink;
                        }
                    }
                }
            }
        }
        cx += 6;
        if cx >= raster.width {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    fn img(w: u32, h: u32) -> Raster {
        Raster {
            width: w,
            height: h,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "K".into(), data: vec![10u8; (w * h) as usize] }],
        }
    }

    #[test]
    fn marks_appear_in_margin_pixels() {
        let r = img(20, 10);
        let cfg = MarksConfig { slug: Some("JOB-42".into()), ..Default::default() };
        let out = draw_marks(&r, &cfg).unwrap();
        let m = cfg.margin;
        assert_eq!((out.width, out.height), (20 + 2 * m, 10 + 2 * m));
        // crop mark: horizontal line at y = m - m/2 starting x=0
        let i = ((m - m / 2) * out.width) as usize;
        assert_eq!(out.planes[0].data[i], 255, "crop mark pixel set");
        // registration cross center at top side: (m + w/2, m/2)
        let ri = ((m / 2) * out.width + (m + 10)) as usize;
        assert_eq!(out.planes[0].data[ri], 255, "registration cross pixel set");
        // slug glyph pixels near bottom-left margin
        let sy = out.height - m / 2;
        let found = (sy..sy + 7).any(|y| {
            (m + 2..m + 2 + 6 * 6).any(|x| out.planes[0].data[(y * out.width + x) as usize] == 255)
        });
        assert!(found, "slug text drawn");
        // image center untouched
        let ci = ((m + 5) * out.width + (m + 10)) as usize;
        assert_eq!(out.planes[0].data[ci], 10, "image area unchanged");
    }

    #[test]
    fn marks_disabled_by_zero_margin() {
        let r = img(8, 8);
        let cfg = MarksConfig { margin: 0, ..Default::default() };
        let out = draw_marks(&r, &cfg).unwrap();
        assert_eq!(out, r);
    }
}

#[cfg(test)]
mod reviewer_tests {
    use super::*;
    use crate::color::ColorProfile;
    use crate::raster::Plane;

    #[test]
    fn huge_margin_is_typed_error_not_panic() {
        let r = Raster {
            width: u32::MAX,
            height: 4,
            profile: ColorProfile::Cmyk,
            planes: vec![Plane { name: "K".into(), data: vec![0; 4] }],
        };
        let cfg = MarksConfig { margin: u32::MAX / 2, ..Default::default() };
        let err = draw_marks(&r, &cfg).unwrap_err();
        assert!(err.to_string().contains("overflow") || err.to_string().contains("too large"), "{err}");
    }
}
