//! Harlequin-style RIP core scaffold.
//!
//! Pipeline: input decode -> color management -> raster (colorant planes)
//!           -> optional halftone screening -> output.
//! A C API is exposed for embedding (see ffi.rs).

pub mod color;
pub mod compress;
pub mod config;
pub mod contour;
pub mod curves;
pub mod cutter;
pub mod dtg;
pub mod error;
pub mod ffi;
pub mod flatten;
pub mod icc;
pub mod input;
pub mod journal;
pub mod layers;
pub mod linearize;
pub mod log;
pub mod marks;
pub mod nest;
pub mod output;
pub mod pdf;
pub mod preflight;
pub mod printerenv;
pub mod profiles;
pub mod printstream;
pub mod queue;
pub mod raster;
pub mod render;
pub mod rotary;
pub mod screen;
pub mod spots;
pub mod svg;
pub mod vardata;
pub mod watch;

pub use color::{ColorProfile, ManagedPixel};
pub use raster::{Plane, Raster};

/// Version string reported by the C API.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
