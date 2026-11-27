//! Default ICC profile search paths + bare-name resolution.
//!
//! Search roots (first hit wins):
//!   Windows: %PROGRAMDATA%\Mutoh\VerteLith\Profiles, %PROGRAMDATA%\harlequin\profiles
//!   Linux/macOS: $XDG_DATA_DIRS/divemost/profiles (each entry),
//!                /usr/local/share/divemost/profiles, /usr/share/divemost/profiles,
//!                ~/.local/share/divemost/profiles
//!   plus $DIVEMOST_PROFILE_DIR (highest priority, also used by tests).
//! Scanned recursively for .icc/.icm. `--profile <name>` accepts a bare file
//! name resolved from these dirs in addition to full paths.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// One found profile.
#[derive(Debug, Clone)]
pub struct ProfileInfo {
    pub name: String,
    pub path: PathBuf,
    pub channels: Option<usize>,
}

/// All default search roots, highest priority first. Env override first.
pub fn search_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(d) = std::env::var_os("DIVEMOST_PROFILE_DIR") {
        roots.push(PathBuf::from(d));
    }
    #[cfg(windows)]
    {
        if let Some(d) = std::env::var_os("PROGRAMDATA") {
            let d = PathBuf::from(d);
            roots.push(d.join("Mutoh").join("VerteLith").join("Profiles"));
            roots.push(d.join("divemost").join("profiles"));
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_DIRS") {
            for d in xdg.split(':').filter(|s| !s.is_empty()) {
                roots.push(PathBuf::from(d).join("divemost").join("profiles"));
            }
        }
        roots.push(PathBuf::from("/usr/local/share/divemost/profiles"));
        roots.push(PathBuf::from("/usr/share/divemost/profiles"));
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join(".local/share/divemost/profiles"));
        }
    }
    roots
}

fn is_profile_ext(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("icc") || e.eq_ignore_ascii_case("icm"))
        .unwrap_or(false)
}

/// Recursively scan one root for profiles (bounded: max 4096 files, max depth 8).
pub fn scan_root(root: &Path, out: &mut Vec<ProfileInfo>) {
    scan_dir(root, 0, out);
}

fn scan_dir(dir: &Path, depth: u32, out: &mut Vec<ProfileInfo>) {
    if depth > 8 || out.len() >= 4096 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            scan_dir(&p, depth + 1, out);
        } else if is_profile_ext(&p) {
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let channels = std::fs::read(&p)
                .ok()
                .and_then(|b| crate::icc::profile_channel_count(&b).ok());
            out.push(ProfileInfo { name, path: p, channels });
            if out.len() >= 4096 {
                return;
            }
        }
    }
}

/// Scan all default roots (dedup by path, sorted by name).
pub fn scan_all() -> Vec<ProfileInfo> {
    let mut out = Vec::new();
    for r in search_roots() {
        scan_root(&r, &mut out);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.path == b.path);
    out
}

/// Resolve a profile reference: full/existing path wins; otherwise treat as a
/// bare name (with or without .icc) and search the default roots.
pub fn resolve(reference: &str) -> Result<PathBuf> {
    let p = PathBuf::from(reference);
    if p.is_file() {
        return Ok(p);
    }
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| reference.to_string());
    let lower = name.to_ascii_lowercase();
    for info in scan_all() {
        let n = info.name.to_ascii_lowercase();
        if n == lower
            || n == format!("{}.icc", lower.trim_end_matches(".icc").trim_end_matches(".icm"))
            || n.trim_end_matches(".icc").trim_end_matches(".icm") == lower.trim_end_matches(".icc").trim_end_matches(".icm")
        {
            return Ok(info.path);
        }
    }
    Err(Error::Config(format!(
        "profile '{reference}' not found (searched: {:?})",
        search_roots()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_icc(channels: u8) -> Vec<u8> {
        // minimal header: 128-byte header with channel count at offset 8? our
        // profile_channel_count reads the color space signature; build a tiny
        // synthetic profile via the icc writer instead
        let mut p = crate::icc::write_matrix_trc_profile(2.2);
        // patch output channel count if writer exposes it; otherwise just use bytes
        if p.len() > 12 {
            p[8] = channels; // best-effort; test only needs scan+resolve
        }
        p
    }

    #[test]
    fn bare_name_resolves_from_search_dir() {
        let dir = std::env::temp_dir().join(format!("rip_prof_{}", std::process::id()));
        let sub = dir.join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("my_pro.icc"), fake_icc(4)).unwrap();
        std::env::set_var("DIVEMOST_PROFILE_DIR", &dir);
        let found = resolve("my_pro.icc").unwrap();
        assert!(found.ends_with("my_pro.icc"), "{found:?}");
        assert!(found.starts_with(&dir));
        // extension-less bare name also resolves
        assert!(resolve("my_pro").is_ok());
        // full path passes through
        assert_eq!(resolve(found.to_str().unwrap()).unwrap(), found);
        // unknown name -> typed error
        assert!(resolve("does_not_exist_xyz.icc").is_err());
        let all = scan_all();
        assert!(all.iter().any(|p| p.name == "my_pro.icc"));
        std::env::remove_var("DIVEMOST_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
