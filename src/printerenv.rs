//! Per-printer environment files: named JSON device descriptors loaded from
//! a directory (default: `%PROGRAMDATA%/divemost/env` on Windows,
//! `$DIVEMOST_ENV_DIR`, or `./printerenv`), selected by name.
//!
//! A descriptor captures what a device driver knows: supported resolutions,
//! media widths, ink (TAC) limit, channel set, marks support, output mode.
//! Loading is total: missing dir = empty list; a missing NAME is a typed
//! error; malformed JSON is a typed error naming the file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// A named device descriptor (one `<name>.json` file in the env dir).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PrinterEnv {
    pub name: String,
    /// Supported resolutions (dpi); the first is the default.
    pub resolutions: Vec<u32>,
    /// Supported media widths in mm.
    pub media_widths_mm: Vec<u32>,
    /// Total area coverage limit, percent.
    pub ink_limit_percent: u32,
    /// Output channel names (C M Y K + spots/extras).
    pub channels: Vec<String>,
    /// Whether the device/driver supports crop/registration marks.
    pub marks: bool,
    /// Output mode: "8bit" (default) or "1bit".
    pub output_mode: String,
    /// Ink chemistry: solvent | ecosolvent | latex | water | uv.
    pub ink_chemistry: String,
    /// Ordered functional layer stack (primer/white/process/varnish).
    #[serde(default)]
    pub layers: crate::layers::LayerStack,
    /// Substrate/media profiles available for this device.
    #[serde(default)]
    pub media: Vec<MediaProfile>,
    /// Multi-pass print mode (1,2,4,6,8) and bidirectional flag.
    pub passes: u32,
    pub bidirectional: bool,
    /// PrinterConfig.xml-style identity fields.
    pub printer_model: Option<String>,
    pub version: Option<String>,
    /// Brand key selecting the print-stream format: "mutoh" -> mutoh_pm,
    /// anything else -> generic pjl. Default: mutoh when the model looks like
    /// a Mutoh (HA-/VJ-/RJ-/...), generic otherwise.
    pub brand: String,
}

impl PrinterEnv {
    /// Print-stream format name selected by this env's brand/model.
    pub fn print_format(&self) -> &'static str {
        let b = self.brand.to_ascii_lowercase();
        if b == "mutoh" {
            return "mutoh_pm";
        }
        if b.is_empty() || b == "generic" {
            let m = self.printer_model.as_deref().unwrap_or("");
            let up = m.to_ascii_uppercase();
            if up.starts_with("HA-") || up.starts_with("VJ-") || up.starts_with("RJ-") || up.starts_with("XP-") {
                return "mutoh_pm";
            }
        }
        "pjl"
    }
}

/// One substrate profile in the env's media DB.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaProfile {
    pub name: String,
    /// Curve set reference (file stem in the curves dir).
    pub curves: String,
    /// White underbase required (e.g. clear/metal/dark textile).
    pub white_required: bool,
    /// Adhesion/primer note.
    pub adhesion: String,
}

impl Default for MediaProfile {
    fn default() -> Self {
        Self {
            name: String::new(),
            curves: "default".into(),
            white_required: false,
            adhesion: String::new(),
        }
    }
}

/// Ink-chemistry presets: (max TAC %, GCR %, dot gain %, white required).
pub fn chemistry_presets(chem: &str) -> (u32, u32, u32, bool) {
    match chem.to_ascii_lowercase().as_str() {
        "solvent" => (400, 60, 15, false),
        "ecosolvent" => (380, 55, 15, false),
        "latex" => (320, 50, 10, false),
        "water" => (280, 45, 10, false),
        "uv" => (300, 70, 5, true), // UV: lower TAC, heavy GCR, white often required
        _ => (300, 0, 0, false),
    }
}

impl PrinterEnv {
    /// Apply chemistry presets to this env (TAC/GCR/dot-gain defaults).
    pub fn apply_chemistry(&mut self) {
        let (tac, _gcr, _gain, _white) = chemistry_presets(&self.ink_chemistry);
        if self.ink_limit_percent == 300 {
            // only override the default; explicit values win
            self.ink_limit_percent = tac;
        }
    }

    /// Select a media profile by name; unknown = typed error.
    pub fn select_media(&self, name: &str) -> Result<&MediaProfile> {
        self.media
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| Error::Config(format!("unknown media '{name}' for env '{}'", self.name)))
    }
}

impl Default for PrinterEnv {
    fn default() -> Self {
        Self {
            name: String::new(),
            resolutions: vec![300],
            media_widths_mm: vec![1440],
            ink_limit_percent: 300,
            channels: vec!["C".into(), "M".into(), "Y".into(), "K".into()],
            marks: false,
            output_mode: "8bit".into(),
            ink_chemistry: "solvent".into(),
            layers: crate::layers::LayerStack::standard_cmyk(),
            media: vec![MediaProfile {
                name: "banner".into(),
                curves: "banner".into(),
                white_required: false,
                adhesion: "none".into(),
            }],
            passes: 1,
            bidirectional: true,
            printer_model: None,
            version: None,
            brand: "generic".into(),
        }
    }
}

/// Default environment directory: $DIVEMOST_ENV_DIR, else the per-OS
/// program-data dir (`%PROGRAMDATA%/divemost/env` on Windows,
/// `/usr/share/divemost/env` on Unix), else `./printerenv`.
pub fn default_env_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("DIVEMOST_ENV_DIR") {
        return PathBuf::from(d);
    }
    #[cfg(windows)]
    if let Some(d) = std::env::var_os("PROGRAMDATA") {
        return PathBuf::from(d).join("divemost").join("env");
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/usr/share/divemost/env")
    }
    #[cfg(windows)]
    {
        PathBuf::from("./printerenv")
    }
}

/// List all printer environments in `dir` (sorted by name). Missing dir = empty.
pub fn list_envs(dir: &Path) -> Result<Vec<PrinterEnv>> {
    let mut out = Vec::new();
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(Error::Io(e)),
    };
    for entry in rd {
        let entry = entry?;
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("json")).unwrap_or(false) {
            // skip oversized env files (DoS guard) with a warning
            const MAX_ENV_FILE: u64 = 1 << 20;
            match std::fs::metadata(&p) {
                Ok(m) if m.len() > MAX_ENV_FILE => {
                    tracing::warn!(file = %p.display(), size = m.len(), "skipping env file > 1MB");
                    continue;
                }
                Ok(_) => {}
                Err(e) => return Err(Error::Io(e)),
            }
            let bytes = std::fs::read(&p)?;
            let mut env: PrinterEnv = serde_json::from_slice(&bytes)
                .map_err(|e| Error::Config(format!("{}: {e}", p.display())))?;
            if env.name.is_empty() {
                env.name = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            }
            out.push(env);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Load and select one environment by name. Missing = typed error.
/// The layer stack is validated on load (caps, single Process layer).
pub fn select_env(dir: &Path, name: &str) -> Result<PrinterEnv> {
    let env = list_envs(dir)?
        .into_iter()
        .find(|e| e.name == name)
        .ok_or_else(|| Error::Config(format!("no printer environment named '{name}' in {}", dir.display())))?;
    env.layers.validate()?;
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_env(dir: &Path, name: &str, json: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{name}.json")), json).unwrap();
    }

    #[test]
    fn load_list_select() {
        let dir = std::env::temp_dir().join(format!("rip_env_{}", std::process::id()));
        write_env(&dir, "mutoh_a", r#"{"name":"mutoh_a","resolutions":[300,600],"media_widths_mm":[1625],"ink_limit_percent":280,"channels":["C","M","Y","K"],"marks":true,"output_mode":"1bit"}"#);
        write_env(&dir, "generic_b", r#"{"name":"generic_b"}"#);
        std::fs::write(dir.join("ignored.txt"), b"nope").unwrap();
        let envs = list_envs(&dir).unwrap();
        assert_eq!(envs.len(), 2);
        assert_eq!(envs[0].name, "generic_b"); // sorted
        let e = select_env(&dir, "mutoh_a").unwrap();
        assert_eq!(e.resolutions, vec![300, 600]);
        assert_eq!(e.ink_limit_percent, 280);
        assert!(e.marks);
        assert_eq!(e.output_mode, "1bit");
        // defaults filled for sparse file
        let g = select_env(&dir, "generic_b").unwrap();
        assert_eq!(g.channels.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_env_is_typed_error() {
        let dir = std::env::temp_dir().join(format!("rip_env2_{}", std::process::id()));
        let err = select_env(&dir, "nope").unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert!(err.to_string().contains("no printer environment named 'nope'"));
        // missing dir -> empty list, not an error
        assert!(list_envs(&dir).unwrap().is_empty());
    }

    #[test]
    fn malformed_json_names_the_file() {
        let dir = std::env::temp_dir().join(format!("rip_env3_{}", std::process::id()));
        write_env(&dir, "bad", "{not json");
        let err = list_envs(&dir).unwrap_err();
        assert!(err.to_string().contains("bad.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod r7_tests {
    use super::*;

    #[test]
    fn oversized_env_file_skipped() {
        let dir = std::env::temp_dir().join(format!("rip_env7_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("big.json"), vec![b'{'; 2 << 20]).unwrap();
        std::fs::write(dir.join("ok.json"), r#"{"name":"ok"}"#).unwrap();
        let envs = list_envs(&dir).unwrap();
        assert_eq!(envs.len(), 1, "oversized file skipped");
        assert_eq!(envs[0].name, "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod r10_tests {
    use super::*;

    #[test]
    fn chemistry_presets_uv_vs_solvent() {
        let (tac_uv, gcr_uv, _, white_uv) = chemistry_presets("uv");
        let (tac_sol, _, _, white_sol) = chemistry_presets("solvent");
        assert!(tac_uv < tac_sol && tac_uv <= 300, "uv low TAC");
        assert!(gcr_uv >= 60, "uv heavy GCR");
        assert!(white_uv && !white_sol, "uv white-required flag");
        assert_eq!(tac_sol, 400, "solvent allows 400% TAC");
        // env applies preset when limit is default
        let mut e = PrinterEnv { ink_chemistry: "uv".into(), ..Default::default() };
        e.apply_chemistry();
        assert_eq!(e.ink_limit_percent, 300);
        let mut e2 = PrinterEnv { ink_chemistry: "solvent".into(), ..Default::default() };
        e2.apply_chemistry();
        assert_eq!(e2.ink_limit_percent, 400);
    }

    #[test]
    fn media_db_select_and_unknown_error() {
        let env = PrinterEnv {
            name: "m".into(),
            media: vec![
                MediaProfile { name: "glass".into(), curves: "glass".into(), white_required: true, adhesion: "primer".into() },
                MediaProfile { name: "banner".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let g = env.select_media("GLASS").unwrap();
        assert!(g.white_required);
        assert_eq!(g.adhesion, "primer");
        assert!(env.select_media("wood").is_err(), "unknown media typed error");
    }
}

#[cfg(test)]
mod mutoh_tests {
    use super::*;

    #[test]
    fn printerconfig_xml_style_fields() {
        let dir = std::env::temp_dir().join(format!("rip_envpm_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // fields mirror SDK PrinterConfig.xml: PrinterModel + Version
        std::fs::write(
            dir.join("ha.json"),
            r#"{"name":"ha-1642","printer_model":"HA-1642","version":"V1.0.0.1","ink_chemistry":"ecosolvent"}"#,
        )
        .unwrap();
        let e = select_env(&dir, "ha-1642").unwrap();
        assert_eq!(e.printer_model.as_deref(), Some("HA-1642"));
        assert_eq!(e.version.as_deref(), Some("V1.0.0.1"));
        assert_eq!(e.ink_chemistry, "ecosolvent");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod brand_tests {
    use super::*;

    #[test]
    fn env_brand_selects_format() {
        let mutoh = PrinterEnv {
            brand: "mutoh".into(),
            printer_model: Some("HA-1642".into()),
            ..Default::default()
        };
        assert_eq!(mutoh.print_format(), "mutoh_pm");
        // model-based default: Mutoh model without explicit brand
        let by_model = PrinterEnv {
            printer_model: Some("VJ-1638".into()),
            ..Default::default()
        };
        assert_eq!(by_model.print_format(), "mutoh_pm");
        let generic = PrinterEnv {
            brand: "generic".into(),
            printer_model: Some("OtherPro 9000".into()),
            ..Default::default()
        };
        assert_eq!(generic.print_format(), "pjl");
        // and the registry resolves the names
        assert!(crate::printstream::stream_builder(mutoh.print_format()).is_ok());
        assert!(crate::printstream::stream_builder(generic.print_format()).is_ok());
        assert!(crate::printstream::stream_builder("epson_raw").is_err());
        assert!(crate::printstream::registered_formats().contains(&"mutoh_pm"));
    }
}
