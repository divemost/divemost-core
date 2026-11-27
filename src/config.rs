//! Configuration: TOML file loaded via serde, with defaults for every key.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Output container/format for the rendered raster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    /// 8-bit, one sample per colorant channel (multi-channel TIFF).
    #[default]
    Tiff8,
    /// Packed 1-bit per colorant channel (halftoned TIFF).
    Tiff1,
    /// Raw plane dump (RIP1 header + plane bytes).
    Raw,
    /// RGB PNG preview.
    Png,
}

/// RIP configuration. All fields optional in the TOML file.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// Target output resolution in DPI.
    pub resolution_dpi: u32,
    /// Output container format.
    pub output_format: OutputFormat,
    /// Path to the output ICC profile (color management target).
    pub icc_output: Option<PathBuf>,
    /// Path to the input ICC profile (overrides the embedded one).
    pub icc_input: Option<PathBuf>,
    /// Total Area Coverage clamp, percent (sum of all ink channels).
    pub tac_percent: u32,
    /// Black generation (GCR) percentage applied in CMYK transforms:
    /// 0 = none, 100 = full gray component replacement.
    pub gcr_percent: u32,
    /// Band height in pixels for band-friendly single-pass rendering.
    pub band_height: u32,
    /// Worker thread count for rasterization.
    pub threads: u32,
    /// Memory cap in bytes for decoded buffers.
    pub memory_cap_bytes: u64,
    /// Maximum pixels allowed in an input image (checked before decode).
    pub max_pixels: u64,
    /// Maximum input file size in bytes (checked before decode).
    pub max_file_bytes: u64,
    /// Halftone screen frequency in lines per inch.
    pub screen_lpi: f32,
    /// Screening method: "am" (ordered), "fm" (blue-noise stochastic) or
    /// "fs" (Floyd-Steinberg error diffusion).
    pub screen_method: String,
    /// Dot shape for AM screens: "round", "square" or "elliptical".
    pub dot_shape: String,
    /// Per-channel AM screen angles in degrees (C M Y K, extras cycle).
    pub am_angles: Vec<f32>,
    /// Print marks: crop/registration/trim marks + job slug in the margins.
    pub marks: bool,
    /// Margin (pixels) reserved for marks around the image area.
    pub marks_margin: u32,
    /// Maximum VDP records accepted from one CSV (DoS guard).
    pub max_records: usize,
    /// Output bit depth: 8 (default), 1 (halftoned) or 16.
    pub bit_depth: u32,
    /// PJL-style header command lines for the print stream (--send/--prn).
    /// Placeholders: {job} {dpi} {width} {height} {channels} {tac} {media}
    /// {mode} {band} {plane}. The defaults are GENERIC PJL, not Mutoh PM
    /// syntax — fill real Mutoh commands from a driver capture.
    pub print_commands: Vec<String>,
    /// Print stream container: "pjl" (default) or "mutoh_pm".
    pub print_format: String,
    /// Default hot-folder / printer-env directory.
    pub env_dir: Option<PathBuf>,
    /// Default curves directory (per-channel .lut files).
    pub curves_dir: Option<PathBuf>,
    /// Ink optimization: stronger GCR + spot-to-process under TAC.
    pub ink_optimize: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            resolution_dpi: 300,
            output_format: OutputFormat::default(),
            icc_output: None,
            icc_input: None,
            tac_percent: 300,
            gcr_percent: 0,
            band_height: 1024,
            threads: 1,
            memory_cap_bytes: 512 * 1024 * 1024,
            max_pixels: 100_000_000,
            max_file_bytes: 1024 * 1024 * 1024,
            screen_lpi: 150.0,
            screen_method: "am".into(),
            dot_shape: "round".into(),
            am_angles: crate::screen::AM_ANGLES.to_vec(),
            marks: false,
            marks_margin: 24,
            max_records: 100_000,
            bit_depth: 8,
            print_format: "pjl".into(),
            print_commands: vec![
                "@PJL JOB NAME=\"{job}\"".into(),
                "@PJL SET RESOLUTION = {dpi}".into(),
                "@PJL SET MEDIA = {media}".into(),
                "@PJL SET MODE = {mode}".into(),
                "@PJL SET INKLIMIT = {tac}".into(),
                "@PJL ENTER LANGUAGE = {mode}".into(),
            ],
            env_dir: None,
            curves_dir: None,
            ink_optimize: false,
        }
    }
}

impl Config {
    /// Fold a selected printer environment into this config (resolutions,
    /// ink limit, channels, marks, output mode become the defaults).
    pub fn apply_printer_env(&mut self, env: &crate::printerenv::PrinterEnv) {
        if let Some(dpi) = env.resolutions.first() {
            self.resolution_dpi = *dpi;
        }
        self.tac_percent = env.ink_limit_percent;
        self.marks = env.marks;
        if env.output_mode == "1bit" {
            self.output_format = OutputFormat::Tiff1;
            self.bit_depth = 1;
        }
    }

    /// Load configuration from a TOML file; missing keys fall back to defaults.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::from_toml(&text)
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        let mut c: Self = toml::from_str(text).map_err(|e| Error::Config(e.to_string()))?;
        c.validate()?;
        Ok(c)
    }

    /// Validate invariants; repair what can be repaired safely.
    pub fn validate(&mut self) -> Result<()> {
        if self.am_angles.is_empty() {
            // empty angle set would panic/divide-by-zero downstream: restore
            // the default C15/M75/K45/Y0 offset set
            self.am_angles = crate::screen::AM_ANGLES.to_vec();
        }
        if self.max_records == 0 {
            return Err(Error::Config("max_records must be > 0".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_empty() {
        let c = Config::from_toml("").unwrap();
        assert_eq!(c.resolution_dpi, 300);
        assert_eq!(c.tac_percent, 300);
        assert_eq!(c.output_format, OutputFormat::Tiff8);
    }

    #[test]
    fn parses_partial_toml() {
        let c = Config::from_toml("resolution_dpi = 600\ntac_percent = 240\noutput_format = \"tiff1\"\nscreen_lpi = 120.5\n").unwrap();
        assert_eq!(c.resolution_dpi, 600);
        assert_eq!(c.tac_percent, 240);
        assert_eq!(c.output_format, OutputFormat::Tiff1);
        assert!((c.screen_lpi - 120.5).abs() < 1e-6);
    }

    #[test]
    fn rejects_bad_toml() {
        assert!(Config::from_toml("resolution_dpi = \"fast\"").is_err());
    }
}
