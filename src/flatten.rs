//! Transparency flattening quality pass + overprint simulation.
//!
//! Scope (honest): blend modes supported are Normal, Multiply, Screen and
//! Overlay (approximations per the PDF 1.4 spec formulas); other modes fall
//! back to Normal. Overprint is simulated in CMYK space: knockout (OPM=0)
//! replaces the destination; overprint (OP=1) composites the source ink
//! over the destination. Alpha is source-over in all cases.

use crate::error::{Error, Result};

/// Blend modes we actually implement. Anything else parses to Normal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
}

impl BlendMode {
    /// Parse a PDF blend-mode name; unknown modes -> Normal (documented).
    pub fn parse(name: &str) -> Self {
        match name {
            "Multiply" => BlendMode::Multiply,
            "Screen" => BlendMode::Screen,
            "Overlay" => BlendMode::Overlay,
            _ => BlendMode::Normal, // Normal, Compatible, unknown
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            BlendMode::Normal => "Normal",
            BlendMode::Multiply => "Multiply",
            BlendMode::Screen => "Screen",
            BlendMode::Overlay => "Overlay",
        }
    }
}

fn ch(v: u8) -> f32 {
    v as f32 / 255.0
}
fn back(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Blend one source channel over destination per blend mode (PDF formulas).
pub fn blend_channel(dst: u8, src: u8, mode: BlendMode) -> u8 {
    let (d, s) = (ch(dst), ch(src));
    let b = match mode {
        BlendMode::Normal => s,
        BlendMode::Multiply => s * d,
        BlendMode::Screen => s + d - s * d,
        BlendMode::Overlay => {
            if d < 0.5 {
                2.0 * d * s
            } else {
                1.0 - 2.0 * (1.0 - d) * (1.0 - s)
            }
        }
    };
    back(b)
}

/// Composite one RGB pixel: source-over with `alpha` (0..=1) and blend mode.
pub fn blend_pixel(dst: [u8; 3], src: [u8; 3], mode: BlendMode, alpha: f32) -> [u8; 3] {
    let a = alpha.clamp(0.0, 1.0);
    let mut out = [0u8; 3];
    for i in 0..3 {
        let blended = blend_channel(dst[i], src[i], mode);
        out[i] = back(ch(blended) * a + ch(dst[i]) * (1.0 - a));
    }
    out
}

/// Flatten a source RGB buffer over a destination RGB buffer in place.
pub fn flatten(dst: &mut [u8], src: &[u8], mode: BlendMode, alpha: f32) {
    if dst.len() != src.len() || dst.len() % 3 != 0 {
        return;
    }
    for i in 0..dst.len() / 3 {
        let d = [dst[i * 3], dst[i * 3 + 1], dst[i * 3 + 2]];
        let s = [src[i * 3], src[i * 3 + 1], src[i * 3 + 2]];
        let o = blend_pixel(d, s, mode, alpha);
        dst[i * 3] = o[0];
        dst[i * 3 + 1] = o[1];
        dst[i * 3 + 2] = o[2];
    }
}

/// Overprint simulation in CMYK (0..=255 ink values). `overprint` = OP,
/// `opm` = OPM (0 = knockout for all, 1 = overprint mode).
/// Knockout: src replaces dst where src alpha > 0. Overprint: inks add
/// (multiply-like composite), capped at 255.
pub fn overprint_pixel(dst: [u8; 4], src: [u8; 4], overprint: bool, opm: bool) -> [u8; 4] {
    if !overprint && !opm {
        return src; // knockout
    }
    // overprint: dst' = dst + src*(1 - dst/255) approximated as additive
    let mut out = [0u8; 4];
    for i in 0..4 {
        out[i] = dst[i].saturating_add(((src[i] as u32 * (255 - dst[i] as u32)) / 255) as u8);
    }
    out
}

/// Validate a blend-mode name list (preflight helper): returns the modes
/// that are NOT natively supported (fall back to Normal).
pub fn unsupported_modes(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .filter(|n| BlendMode::parse(n) == BlendMode::Normal && **n != "Normal" && **n != "Compatible")
        .map(|s| s.to_string())
        .collect()
}

/// Parse a blend mode from an ExtGState dict value (Obj::Name).
pub fn blend_from_obj(o: &crate::pdf::Obj) -> BlendMode {
    match o {
        crate::pdf::Obj::Name(n) => BlendMode::parse(n),
        _ => BlendMode::Normal,
    }
}

pub fn check_mode(name: &str) -> Result<BlendMode> {
    if name.is_empty() {
        return Err(Error::Render("empty blend mode".into()));
    }
    Ok(BlendMode::parse(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_mode_golden_values() {
        // Multiply: 128*128/255 ~ 64
        assert_eq!(blend_channel(128, 128, BlendMode::Multiply), 64);
        // Screen: 1-(1-s)(1-d): 128,128 -> 191
        assert_eq!(blend_channel(128, 128, BlendMode::Screen), 192);
        // Normal: src
        assert_eq!(blend_channel(10, 200, BlendMode::Normal), 200);
        // Overlay dark dst: 2*d*s -> d=64,s=200: 2*0.251*0.784*255 ~ 100
        let v = blend_channel(64, 200, BlendMode::Overlay);
        assert!((99..=101).contains(&v), "overlay dark: {v}");
        // unknown -> Normal
        assert_eq!(BlendMode::parse("Darken"), BlendMode::Normal);
        assert_eq!(unsupported_modes(&["Normal", "Darken", "Multiply"]), vec!["Darken".to_string()]);
    }

    #[test]
    fn overprint_knockout_vs_overprint() {
        let dst = [100u8, 50, 0, 0];
        let src = [0u8, 0, 200, 10];
        assert_eq!(overprint_pixel(dst, src, false, false), src, "knockout replaces");
        let op = overprint_pixel(dst, src, true, true);
        assert_eq!(op[0], 100, "C unchanged");
        assert_eq!(op[2], 200, "Y over empty dst = src: {op:?}");
        assert!(op[3] >= 10);
        // overprint onto nonzero dst adds less than full src
        let dst2 = [0u8, 0, 200, 0];
        let op2 = overprint_pixel(dst2, src, true, true);
        assert!(op2[2] < 255 && op2[2] > 200, "partial add capped: {:?}", op2[2]);
    }

    #[test]
    fn flatten_buffer_source_over() {
        let mut dst = vec![0u8; 3];
        let src = vec![255u8, 0, 0];
        flatten(&mut dst, &src, BlendMode::Normal, 1.0);
        assert_eq!(dst, vec![255, 0, 0]);
        // alpha 0.5 red over black -> ~128
        let mut dst2 = vec![0u8; 3];
        flatten(&mut dst2, &src, BlendMode::Normal, 0.5);
        assert!((127..=128).contains(&dst2[0]));
    }
}
