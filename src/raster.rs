//! Raster: the output of the RIP — one 8-bit plane per colorant.

use crate::color::{transform, ColorProfile, Transform};
use crate::input::Page;
use anyhow::Result;

/// N-channel raster: same as `Raster` but with an explicit channel count
/// and names coming from a `Transform` (e.g. 6-channel inkjet output).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelRaster {
    pub width: u32,
    pub height: u32,
    pub channel_names: Vec<String>,
    pub planes: Vec<Plane>,
}

impl ChannelRaster {
    /// Rasterize a page through any color transform.
    pub fn from_page_with(page: &Page, t: &dyn Transform) -> Result<ChannelRaster> {
        let names = t.channel_names();
        let mut planes: Vec<Plane> = names
            .iter()
            .map(|name| Plane {
                name: name.clone(),
                data: vec![0u8; (page.width * page.height) as usize],
            })
            .collect();
        for i in 0..(page.width * page.height) as usize {
            let px = t.transform_pixel(page.rgb[i * 3], page.rgb[i * 3 + 1], page.rgb[i * 3 + 2]);
            for (ch, plane) in planes.iter_mut().enumerate() {
                plane.data[i] = px.get(ch).copied().unwrap_or(0);
            }
        }
        Ok(ChannelRaster {
            width: page.width,
            height: page.height,
            channel_names: names,
            planes,
        })
    }

    /// View as a generic Raster for output/screening (plane names carry the
    /// real channel identity; `profile` is nominal for >4 channels).
    pub fn into_raster(self) -> Raster {
        Raster {
            width: self.width,
            height: self.height,
            profile: ColorProfile::Cmyk,
            planes: self.planes,
        }
    }
}

/// A single colorant channel (e.g. C, M, Y, K), row-major, 0..=255.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plane {
    pub name: String,
    pub data: Vec<u8>,
}

/// A full raster image: width x height pixels per plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Raster {
    pub width: u32,
    pub height: u32,
    pub profile: ColorProfile,
    pub planes: Vec<Plane>,
}

impl Raster {
    /// Rasterize a decoded page into the target color profile.
    pub fn from_page(page: &Page, profile: ColorProfile) -> Result<Raster> {
        let names = profile.channel_names();
        let mut planes: Vec<Plane> = names
            .iter()
            .map(|name| Plane {
                name: name.to_string(),
                data: vec![0u8; (page.width * page.height) as usize],
            })
            .collect();
        for i in 0..(page.width * page.height) as usize {
            let r = page.rgb[i * 3];
            let g = page.rgb[i * 3 + 1];
            let b = page.rgb[i * 3 + 2];
            let px = transform(profile, r, g, b);
            for (ch, plane) in planes.iter_mut().enumerate() {
                plane.data[i] = px.0[ch];
            }
        }
        Ok(Raster {
            width: page.width,
            height: page.height,
            profile,
            planes,
        })
    }

    /// Write each colorant plane as a separate 8-bit grayscale PNG in `dir`.
    pub fn write_planes(&self, dir: &std::path::Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        for plane in &self.planes {
            let img = image::GrayImage::from_raw(self.width, self.height, plane.data.clone())
                .ok_or_else(|| anyhow::anyhow!("plane size mismatch"))?;
            img.save(dir.join(format!("{}.png", plane.name)))?;
        }
        Ok(())
    }

    /// Dump all planes as raw bytes (header line: "RIP1 w h nchannels") to `path`.
    pub fn write_raw(&self, path: &std::path::Path) -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(path)?;
        writeln!(f, "RIP1 {} {} {}", self.width, self.height, self.planes.len())?;
        for plane in &self.planes {
            f.write_all(&plane.data)?;
        }
        Ok(())
    }

    /// Reassemble planes into an RGB image for preview/export.
    pub fn to_rgb8(&self) -> Vec<u8> {
        let count = (self.width * self.height) as usize;
        let mut out = vec![0u8; count * 3];
        for i in 0..count {
            match self.profile {
                ColorProfile::Rgb => {
                    out[i * 3] = self.planes[0].data[i];
                    out[i * 3 + 1] = self.planes[1].data[i];
                    out[i * 3 + 2] = self.planes[2].data[i];
                }
                ColorProfile::Cmyk => {
                    let c = self.planes[0].data[i] as f32 / 255.0;
                    let m = self.planes[1].data[i] as f32 / 255.0;
                    let y = self.planes[2].data[i] as f32 / 255.0;
                    let k = self.planes[3].data[i] as f32 / 255.0;
                    out[i * 3] = ((1.0 - c.min(1.0 - k)) * 255.0) as u8;
                    out[i * 3 + 1] = ((1.0 - m.min(1.0 - k)) * 255.0) as u8;
                    out[i * 3 + 2] = ((1.0 - y.min(1.0 - k)) * 255.0) as u8;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_page() -> Page {
        Page {
            width: 2,
            height: 1,
            rgb: vec![255, 0, 0, 0, 0, 0],
            dpi: None,
            icc_profile: None,
        }
    }

    #[test]
    fn cmyk_raster_has_four_planes() {
        let r = Raster::from_page(&tiny_page(), ColorProfile::Cmyk).unwrap();
        assert_eq!(r.planes.len(), 4);
        assert_eq!(r.planes[0].data, vec![0, 0]); // C
        assert_eq!(r.planes[3].data, vec![0, 255]); // K
    }

    #[test]
    fn rgb_roundtrip_is_identity() {
        let r = Raster::from_page(&tiny_page(), ColorProfile::Rgb).unwrap();
        assert_eq!(r.to_rgb8(), tiny_page().rgb);
    }
}
