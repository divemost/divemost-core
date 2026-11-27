//! Color management: transforms device RGB pixels into the output colorant
//! space. The `Transform` trait abstracts the conversion so the naive
//! separator and the pure-Rust ICC transform in icc.rs share one interface.
//! Output channel count = profile channels, so inkjet light/extra inks work
//! as extra planes beyond CMYK.

/// Output color space of the press (legacy fixed profiles).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorProfile {
    /// Untouched RGB, 3 channels.
    Rgb,
    /// Naive CMYK separation, 4 channels.
    Cmyk,
}

impl ColorProfile {
    pub fn channel_count(self) -> usize {
        match self {
            ColorProfile::Rgb => 3,
            ColorProfile::Cmyk => 4,
        }
    }

    pub fn channel_names(self) -> &'static [&'static str] {
        match self {
            ColorProfile::Rgb => &["R", "G", "B"],
            ColorProfile::Cmyk => &["C", "M", "Y", "K"],
        }
    }
}

/// One pixel after color management, values 0..=255.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagedPixel(pub [u8; 4], pub usize);

/// A color transform: RGB in, N colorant channels out.
pub trait Transform {
    /// Number of output channels (e.g. 3 RGB, 4 CMYK, 6 CMYK+2 light inks).
    fn channels(&self) -> usize;
    /// Channel names, length == channels().
    fn channel_names(&self) -> Vec<String>;
    /// Transform one pixel; returned Vec has length == channels().
    fn transform_pixel(&self, r: u8, g: u8, b: u8) -> Vec<u8>;
}

/// Naive sRGB -> N-channel separation. Channels 1-4 are CMYK; channels beyond
/// 4 are "light/extra" inks modeled as half-strength black.
pub struct NaiveTransform {
    pub channels: usize,
}

impl NaiveTransform {
    pub fn new(channels: usize) -> Self {
        Self {
            channels: channels.max(1),
        }
    }
}

impl Transform for NaiveTransform {
    fn channels(&self) -> usize {
        self.channels
    }

    fn channel_names(&self) -> Vec<String> {
        let base = ["C", "M", "Y", "K", "Lc", "Lm", "Lk"];
        (0..self.channels)
            .map(|i| {
                if i < base.len() {
                    base[i].to_string()
                } else {
                    format!("X{}", i + 1)
                }
            })
            .collect()
    }

    fn transform_pixel(&self, r: u8, g: u8, b: u8) -> Vec<u8> {
        let [c, m, y, k] = rgb_to_cmyk(r, g, b);
        let mut out = vec![0u8; self.channels];
        for (i, v) in [c, m, y, k].iter().enumerate() {
            if i < self.channels {
                out[i] = *v;
            }
        }
        for v in out.iter_mut().skip(4) {
            *v = k / 2; // light/extra ink: diluted black
        }
        out
    }
}

/// Naive sRGB -> CMYK conversion (no ICC). K = 1 - max(R,G,B), etc.
pub fn rgb_to_cmyk(r: u8, g: u8, b: u8) -> [u8; 4] {
    let max = r.max(g).max(b);
    if max == 0 {
        return [0, 0, 0, 255];
    }
    let scale = 255.0 / max as f32;
    let c = ((255.0 - r as f32) * scale) as u8;
    let m = ((255.0 - g as f32) * scale) as u8;
    let y = ((255.0 - b as f32) * scale) as u8;
    let k = 255 - max;
    [c, m, y, k]
}

/// Transform one RGB pixel into the target profile (legacy helper).
pub fn transform(profile: ColorProfile, r: u8, g: u8, b: u8) -> ManagedPixel {
    match profile {
        ColorProfile::Rgb => ManagedPixel([r, g, b, 0], 3),
        ColorProfile::Cmyk => {
            let [c, m, y, k] = rgb_to_cmyk(r, g, b);
            ManagedPixel([c, m, y, k], 4)
        }
    }
}

/// Black generation (GCR): given CMY in 0..=255 and a GCR percentage
/// (0 = no GCR, 100 = full), move the gray component into K and reduce CMY.
/// Returns [C, M, Y, K].
pub fn apply_gcr(c: u8, m: u8, y: u8, gcr_percent: u32) -> [u8; 4] {
    let gray = c.min(m).min(y) as u32;
    let g = gray * gcr_percent.min(100) / 100;
    let k = g.min(255) as u8;
    let sub = |v: u8| v.saturating_sub(k);
    [sub(c), sub(m), sub(y), k]
}

/// Clamp one pixel's Total Area Coverage to `tac_percent` by scaling all
/// channels down proportionally when the sum exceeds the limit.
pub fn clamp_tac(pixel: &mut [u8], tac_percent: u32) {
    let sum: u32 = pixel.iter().map(|&v| v as u32).sum();
    let max_sum = 255 * tac_percent / 100;
    if sum > max_sum && sum > 0 {
        let scale = max_sum as f32 / sum as f32;
        for v in pixel.iter_mut() {
            *v = (*v as f32 * scale) as u8;
        }
    }
}

/// Clamp TAC over a whole raster (in place, per pixel across planes).
pub fn clamp_raster_tac(planes: &mut [&mut [u8]], tac_percent: u32) {
    let n = planes.first().map_or(0, |p| p.len());
    for i in 0..n {
        let mut pixel: Vec<u8> = planes.iter().map(|p| p[i]).collect();
        clamp_tac(&mut pixel, tac_percent);
        for (p, v) in planes.iter_mut().zip(pixel) {
            p[i] = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn black_maps_to_full_k() {
        assert_eq!(rgb_to_cmyk(0, 0, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn white_maps_to_no_ink() {
        assert_eq!(rgb_to_cmyk(255, 255, 255), [0, 0, 0, 0]);
    }

    #[test]
    fn pure_red_is_full_magenta_yellow() {
        let [c, m, y, k] = rgb_to_cmyk(255, 0, 0);
        assert_eq!([c, k], [0, 0]);
        assert_eq!([m, y], [255, 255]);
    }

    #[test]
    fn naive_transform_supports_six_channels() {
        let t = NaiveTransform::new(6);
        assert_eq!(t.channels(), 6);
        assert_eq!(t.channel_names().len(), 6);
        let px = t.transform_pixel(0, 0, 0); // black
        assert_eq!(px.len(), 6);
        assert_eq!(px[3], 255); // K full
        assert_eq!(px[4], 127); // light ink = k/2
        assert_eq!(px[5], 127);
    }

    #[test]
    fn gcr_reduces_tac() {
        // neutral gray 100,100,100: full GCR moves it all to K
        let [c, m, y, k] = apply_gcr(100, 100, 100, 100);
        assert_eq!([c, m, y, k], [0, 0, 0, 100]);
        // 50% GCR halves the CMY and adds half to K
        let [c, m, y, k] = apply_gcr(100, 100, 100, 50);
        assert_eq!([c, m, y, k], [50, 50, 50, 50]);
        // 0% = UCR off, K stays 0
        let [c, m, y, k] = apply_gcr(10, 20, 30, 0);
        assert_eq!([c, m, y, k], [10, 20, 30, 0]);
    }

    #[test]
    fn tac_clamp_scales_down() {
        // 4 channels at 255 each = 400% TAC; clamp to 300%.
        let mut px = [255u8; 4];
        clamp_tac(&mut px, 300);
        let sum: u32 = px.iter().map(|&v| v as u32).sum();
        assert!(sum <= 255 * 300 / 100);
        // Under the limit: untouched.
        let mut px2 = [10u8, 20, 30, 40];
        clamp_tac(&mut px2, 300);
        assert_eq!(px2, [10, 20, 30, 40]);
    }
}
