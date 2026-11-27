//! Nesting & tiling: split a job larger than the media into tiles with
//! overlap, and bin-pack multiple jobs onto a roll (rect packing, optional
//! 90° rotation, ganging). Pure geometry — feeds printstream/output.

use crate::error::{Error, Result};

/// A rectangular job in mm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobRect {
    pub width: u32,
    pub height: u32,
    pub rotatable: bool,
}

/// One tile of an oversized job: position on the media + tile size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Split a job into tiles covering [0,0,job_w,job_h] on a media of
/// media_w x media_h, with `overlap` mm shared between neighbouring tiles.
/// Offsets are exact: tile (i,j) starts at (i*(tile_w-overlap), j*(tile_h-overlap)).
pub fn tile_job(job_w: u32, job_h: u32, media_w: u32, media_h: u32, overlap: u32) -> Result<Vec<Tile>> {
    if media_w == 0 || media_h == 0 {
        return Err(Error::Render("zero media size".into()));
    }
    if job_w == 0 || job_h == 0 {
        return Err(Error::Render("zero job size".into()));
    }
    let ow = overlap.min(media_w / 2);
    let oh = overlap.min(media_h / 2);
    let step_x = media_w - ow;
    let step_y = media_h - oh;
    /// Cap on tile count (DoS guard for extreme dimensions).
    const MAX_TILES: usize = 1 << 20;
    let mut tiles = Vec::new();
    let mut y = 0u32;
    while y < job_h {
        let h = media_h.min(job_h - y);
        let mut x = 0u32;
        while x < job_w {
            let w = media_w.min(job_w - x);
            tiles.push(Tile { x, y, width: w, height: h });
            if w < media_w {
                break;
            }
            x = x.saturating_add(step_x).min(job_w - 1).max(x + 1);
            if x >= job_w {
                break;
            }
        }
        if tiles.len() > MAX_TILES {
            return Err(Error::Render("tile count cap exceeded".into()));
        }
        if h < media_h {
            break;
        }
        y = y.saturating_add(step_y).min(job_h - 1).max(y + 1);
        if y >= job_h {
            break;
        }
    }
    Ok(tiles)
}

/// One placed job on the roll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub index: usize,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub rotated: bool,
}

/// Simple shelf (row) bin-packing onto a roll of `media_w` width and
/// `roll_len` length. Jobs keep order (ganging); 90° rotation applied only
/// when `allow_rotation` and it fits better. No overlaps by construction.
pub fn nest(jobs: &[JobRect], media_w: u32, roll_len: u32, allow_rotation: bool) -> Result<Vec<Placement>> {
    if media_w == 0 || roll_len == 0 {
        return Err(Error::Render("zero media size".into()));
    }
    let mut out = Vec::with_capacity(jobs.len());
    let mut cursor_x = 0u32;
    let mut cursor_y = 0u32;
    let mut row_h = 0u32;
    for (i, j) in jobs.iter().enumerate() {
        if j.width == 0 || j.height == 0 {
            return Err(Error::Render(format!("job {i} has zero size")));
        }
        let (mut w, mut h, mut rot) = (j.width, j.height, false);
        if allow_rotation && j.rotatable && w > media_w && h <= media_w {
            std::mem::swap(&mut w, &mut h);
            rot = true;
        }
        if w > media_w {
            return Err(Error::Render(format!(
                "job {i} width {w} > media width {media_w} (use tiling)"
            )));
        }
        if cursor_x as u64 + w as u64 > media_w as u64 {
            // new row
            cursor_y = cursor_y.saturating_add(row_h);
            cursor_x = 0;
            row_h = 0;
        }
        if cursor_y as u64 + h as u64 > roll_len as u64 {
            return Err(Error::Render("roll length exhausted (nesting overflow)".into()));
        }
        out.push(Placement {
            index: i,
            x: cursor_x,
            y: cursor_y,
            width: w,
            height: h,
            rotated: rot,
        });
        cursor_x = cursor_x.saturating_add(w);
        row_h = row_h.max(h);
    }
    Ok(out)
}

/// True when no two placements overlap (sanity check for tests/callers).
/// All math in u64 — extreme dimensions cannot overflow/panic.
pub fn no_overlap(ps: &[Placement]) -> bool {
    for a in ps {
        for b in ps {
            if a.index >= b.index {
                continue;
            }
            let (ax, ay, aw, ah) = (a.x as u64, a.y as u64, a.width as u64, a.height as u64);
            let (bx, by, bw, bh) = (b.x as u64, b.y as u64, b.width as u64, b.height as u64);
            if ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiling_offsets_exact() {
        // job 2500x1000 on media 1000x600, overlap 100
        let tiles = tile_job(2500, 1000, 1000, 600, 100).unwrap();
        // x steps: 0, 900, 1800, 2500-? -> widths 1000,1000,700 (last partial)
        let xs: Vec<u32> = tiles.iter().map(|t| t.x).collect();
        assert_eq!(&xs[..3], &[0, 900, 1800]);
        assert_eq!(tiles[0].width, 1000);
        assert_eq!(tiles[2].width, 700, "last tile partial");
        // y: 0, 500 -> heights 600, 400
        let ys: Vec<u32> = tiles.iter().map(|t| t.y).collect();
        assert!(ys.contains(&0) && ys.contains(&500));
        // full coverage of the job area
        let mut covered = vec![false; (2500 * 1000) as usize];
        for t in &tiles {
            for yy in t.y..t.y + t.height {
                for xx in t.x..t.x + t.width {
                    covered[(yy * 2500 + xx) as usize] = true;
                }
            }
        }
        assert!(covered.iter().all(|c| *c), "tiles cover the whole job");
        // overlap is real
        assert!(tiles.iter().any(|t| t.x == 900 && t.width == 1000), "overlap column");
    }

    #[test]
    fn nesting_packs_without_overlap_and_respects_rotation() {
        let jobs = vec![
            JobRect { width: 600, height: 400, rotatable: false },
            JobRect { width: 600, height: 400, rotatable: false },
            JobRect { width: 400, height: 900, rotatable: true }, // rotate to 900x400
        ];
        let ps = nest(&jobs, 1000, 2000, true).unwrap();
        assert_eq!(ps.len(), 3);
        assert!(no_overlap(&ps));
        assert!(!ps[2].rotated, "400x900 fits width 1000 unrotated");
        // rotation case: tall job wider than media only when rotated
        let jobs2 = vec![JobRect { width: 1200, height: 300, rotatable: true }];
        let ps2 = nest(&jobs2, 1000, 2000, true).unwrap();
        assert!(ps2[0].rotated, "rotated to fit media width");
        assert_eq!((ps2[0].width, ps2[0].height), (300, 1200));
        // not rotatable -> typed error
        let jobs3 = vec![JobRect { width: 1200, height: 300, rotatable: false }];
        assert!(nest(&jobs3, 1000, 2000, true).is_err());
    }
}

#[cfg(test)]
mod r9_tests {
    use super::*;

    #[test]
    fn extreme_dims_no_panic() {
        let r = std::panic::catch_unwind(|| {
            let ps = vec![
                Placement { index: 0, x: u32::MAX - 5, y: u32::MAX - 5, width: 100, height: 100, rotated: false },
                Placement { index: 1, x: 0, y: 0, width: u32::MAX, height: u32::MAX, rotated: false },
            ];
            let _ = no_overlap(&ps);
            let _ = nest(&[JobRect { width: u32::MAX, height: u32::MAX, rotatable: true }], u32::MAX, u32::MAX, true);
            // tile count cap fires instead of looping billions of times
            assert!(tile_job(u32::MAX, u32::MAX, 4096, 10, 2048).is_err());
        });
        assert!(r.is_ok(), "no panic on extreme dims");
    }
}
