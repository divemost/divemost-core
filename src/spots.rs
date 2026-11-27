//! Spot-channel routing: named spot channels (varnish/clear/…) are routed to
//! designated output planes via the printer env channel map, so the print
//! stream emits them as separate bands in the right order.

use crate::error::{Error, Result};
use crate::printerenv::PrinterEnv;
use crate::raster::{Plane, Raster};

/// Route spot planes per the env channel map. `env.channels` lists output
/// plane names in band order, e.g. ["C","M","Y","K","VARNISH"]. Planes are
/// reordered so plane i has name env.channels[i]; unknown planes append at
/// the end. Returns the reordered raster.
pub fn route_spots(raster: &Raster, env: &PrinterEnv) -> Result<Raster> {
    if env.channels.is_empty() {
        return Ok(raster.clone());
    }
    let mut out_planes: Vec<Option<Plane>> = vec![None; env.channels.len()];
    let mut extras: Vec<Plane> = Vec::new();
    for plane in &raster.planes {
        match env.channels.iter().position(|c| c.eq_ignore_ascii_case(&plane.name)) {
            Some(i) => {
                if out_planes[i].is_some() {
                    return Err(Error::Render(format!(
                        "duplicate plane for channel '{}'",
                        env.channels[i]
                    )));
                }
                out_planes[i] = Some(plane.clone());
            }
            None => extras.push(plane.clone()),
        }
    }
    // fill gaps with empty planes named per the channel map (zero ink)
    let npix = (raster.width as usize) * (raster.height as usize);
    for (i, slot) in out_planes.iter_mut().enumerate() {
        if slot.is_none() {
            *slot = Some(Plane {
                name: env.channels[i].clone(),
                data: vec![0u8; npix],
            });
        }
    }
    let mut planes: Vec<Plane> = out_planes.into_iter().map(|s| s.unwrap()).collect();
    planes.extend(extras);
    Ok(Raster {
        width: raster.width,
        height: raster.height,
        profile: raster.profile,
        planes,
    })
}

/// Band order of a routed raster = plane order (printstream emits one band
/// section per plane in order).
pub fn band_order(raster: &Raster) -> Vec<String> {
    raster.planes.iter().map(|p| p.name.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorProfile;

    #[test]
    fn env_map_routes_varnish_to_plane_5() {
        let r = Raster {
            width: 2,
            height: 1,
            profile: ColorProfile::Cmyk,
            planes: vec![
                Plane { name: "VARNISH".into(), data: vec![255, 128] },
                Plane { name: "C".into(), data: vec![10, 20] },
                Plane { name: "M".into(), data: vec![30, 40] },
                Plane { name: "Y".into(), data: vec![50, 60] },
                Plane { name: "K".into(), data: vec![70, 80] },
            ],
        };
        let env = PrinterEnv {
            name: "v".into(),
            channels: vec!["C".into(), "M".into(), "Y".into(), "K".into(), "VARNISH".into()],
            ..Default::default()
        };
        let routed = route_spots(&r, &env).unwrap();
        let order = band_order(&routed);
        assert_eq!(order, vec!["C", "M", "Y", "K", "VARNISH"], "band order = env map");
        assert_eq!(routed.planes[4].data, vec![255, 128], "varnish data at plane 5");
        assert_eq!(routed.planes[0].data, vec![10, 20]);
    }

    #[test]
    fn missing_channel_filled_with_zero_plane() {
        let r = Raster {
            width: 1,
            height: 1,
            profile: ColorProfile::Cmyk,
            planes: vec![
                Plane { name: "C".into(), data: vec![9] },
                Plane { name: "M".into(), data: vec![9] },
                Plane { name: "Y".into(), data: vec![9] },
                Plane { name: "K".into(), data: vec![9] },
            ],
        };
        let env = PrinterEnv {
            channels: vec!["C".into(), "M".into(), "Y".into(), "K".into(), "WHITE".into()],
            ..Default::default()
        };
        let routed = route_spots(&r, &env).unwrap();
        assert_eq!(routed.planes.len(), 5);
        assert_eq!(routed.planes[4].name, "WHITE");
        assert_eq!(routed.planes[4].data, vec![0]);
    }
}
