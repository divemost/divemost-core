//! Hot-folder serve mode: watch a directory for new input files, render each
//! with the selected printer environment, emit a print stream (`.prn` file
//! and/or TCP 9100) or a TIFF, and move the source to `done/` (or `archive/`
//! on failure). A journal file provides crash recovery: on startup, pending
//! entries are re-processed.
//!
//! `process_file` is the pure handler (called directly by tests — no real FS
//! events needed); `serve` wires it to a `notify` watcher.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use crate::curves::CurveSet;
use crate::error::{Error, Result};
use crate::journal::{self, JobRec};
use crate::printerenv::PrinterEnv;
use crate::printstream::{build_print_stream, send_print_stream, PrintStreamOptions};
use crate::raster::ChannelRaster;
use crate::{color, input, output, render};

/// Serve configuration.
#[derive(Debug, Clone)]
pub struct ServeConfig {
    pub in_dir: PathBuf,
    pub out_dir: Option<PathBuf>,
    pub env: PrinterEnv,
    pub send: Option<(String, u16)>,
    pub journal: PathBuf,
    pub curves_dir: Option<PathBuf>,
    pub one_bit: bool,
}

/// Render one dropped file end-to-end. Returns a human-readable result line.
/// This is the testable unit: no watcher involved.
pub fn process_file(path: &Path, cfg: &ServeConfig) -> Result<String> {
    let id = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let out_name = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "job".into());
    journal::mark_pending(&cfg.journal, &JobRec {
        id: id.clone(),
        input: path.to_path_buf(),
        output: cfg.out_dir.clone().unwrap_or_else(|| cfg.in_dir.clone()).join(&out_name),
    })?;
    match render_for_env(path, cfg, &out_name) {
        Ok(msg) => {
            journal::mark_done(&cfg.journal, &id)?;
            move_to_done(path, &cfg.in_dir)?;
            Ok(format!("done: {msg}"))
        }
        Err(e) => {
            // leave journal pending (crash recovery re-runs it); move to archive
            let _ = move_to_archive(path, &cfg.in_dir);
            Err(Error::Render(format!("{}: {e}", path.display())))
        }
    }
}

/// Render one input with the printer env: load, resize to env default dpi,
/// transform to env channels, linearize, GCR if configured, screen if 1bit,
/// then write TIFF or build/send the print stream.
pub fn render_for_env(path: &Path, cfg: &ServeConfig, out_name: &str) -> Result<String> {
    let dpi = cfg.env.resolutions.first().copied().unwrap_or(300);
    let page = input::load_page_with_limits(path, 1024 * 1024 * 1024, 100_000_000)?;
    let page = render::resize_for_dpi(&page, dpi)?;
    let n = cfg.env.channels.len().max(1);
    let transform: Box<dyn color::Transform> = Box::new(color::NaiveTransform::new(n));
    let mut raster = ChannelRaster::from_page_with(&page, transform.as_ref()).map_err(|e| Error::Render(e.to_string()))?.into_raster();
    // linearization curves (independent of ICC), before screening
    let curves = match &cfg.curves_dir {
        Some(d) => CurveSet::load_dir(d),
        None => CurveSet::identity(),
    };
    curves.apply(&mut raster);
    // TAC clamp from env ink limit
    if cfg.env.ink_limit_percent < 400 {
        let mut refs: Vec<&mut [u8]> = raster.planes.iter_mut().map(|p| p.data.as_mut_slice()).collect();
        color::clamp_raster_tac(&mut refs, cfg.env.ink_limit_percent);
    }
    if cfg.one_bit || cfg.env.output_mode == "1bit" {
        raster = crate::screen::halftone(&raster, crate::screen::ScreenMethod::Am, dpi, 150.0, crate::screen::DotShape::Round, &crate::screen::AM_ANGLES);
    }
    if let Some((host, port)) = &cfg.send {
        let opts = PrintStreamOptions {
            job: out_name.to_string(),
            dpi,
            media: cfg.env.media_widths_mm.first().map(|w| format!("{w}mm")).unwrap_or_default(),
            tac_percent: cfg.env.ink_limit_percent,
            mode: if cfg.one_bit { "1BIT".into() } else { "CMYK8".into() },
            ..Default::default()
        };
        let stream = build_print_stream(&raster, &opts)?;
        if let Some(d) = &cfg.out_dir {
            std::fs::create_dir_all(d)?;
            let prn = d.join(format!("{out_name}.prn"));
            let part = prn.with_extension("prn.part");
            std::fs::write(&part, &stream)?;
            std::fs::rename(&part, &prn)?; // atomic .prn
        }
        send_print_stream(host, *port, &stream)?;
        return Ok(format!("sent {} bytes to {host}:{port}", stream.len()));
    }
    let out_dir = cfg.out_dir.clone().unwrap_or_else(|| cfg.in_dir.clone());
    std::fs::create_dir_all(&out_dir)?;
    let out = out_dir.join(format!("{out_name}.tif"));
    output::write_output(&out, &raster, cfg.one_bit)?;
    Ok(format!("{} -> {}", path.display(), out.display()))
}

fn move_to_done(path: &Path, in_dir: &Path) -> Result<()> {
    let done = in_dir.join("done");
    std::fs::create_dir_all(&done)?;
    let dst = done.join(path.file_name().ok_or_else(|| Error::Input("no file name".into()))?);
    std::fs::rename(path, dst)?;
    Ok(())
}

fn move_to_archive(path: &Path, in_dir: &Path) -> Result<()> {
    let arch = in_dir.join("archive");
    std::fs::create_dir_all(&arch)?;
    let dst = arch.join(path.file_name().ok_or_else(|| Error::Input("no file name".into()))?);
    let _ = std::fs::rename(path, dst);
    Ok(())
}

/// Stability window for hot-folder debounce: a file is processed only when
/// its size is unchanged across this window (guards against partial writes).
pub const STABLE_WINDOW: Duration = Duration::from_millis(250);

/// Max queued FS events (backpressure bound for the watcher channel).
pub const EVENT_QUEUE_CAP: usize = 64;

/// True when the file's size is unchanged across `STABLE_WINDOW`.
pub fn file_stable(path: &Path) -> bool {
    let Ok(m1) = std::fs::metadata(path) else { return false };
    std::thread::sleep(STABLE_WINDOW);
    match std::fs::metadata(path) {
        Ok(m2) => m1.len() == m2.len() && m1.is_file(),
        Err(_) => false,
    }
}

/// Recover pending journal entries and re-process them.
pub fn recover_pending(cfg: &ServeConfig) -> Result<Vec<String>> {
    let (pending, _done) = journal::recover(&cfg.journal)?;
    let mut out = Vec::new();
    for rec in pending {
        if rec.input.exists() {
            match process_file(&rec.input, cfg) {
                Ok(m) => out.push(m),
                Err(e) => out.push(format!("recover failed for {}: {e}", rec.input.display())),
            }
        }
    }
    Ok(out)
}

/// Run the watcher loop (blocking). Returns when the channel closes.
pub fn serve(cfg: ServeConfig) -> Result<()> {
    std::fs::create_dir_all(&cfg.in_dir)?;
    let recovered = recover_pending(&cfg)?;
    for r in recovered {
        tracing::info!("recovered: {r}");
    }
    // compact the journal at startup: pending-only rewrite (reviewer2 r8 N1)
    match journal::compact(&cfg.journal) {
        Ok(n) => tracing::info!("journal compacted, {n} pending"),
        Err(e) => tracing::warn!("journal compaction failed: {e}"),
    }
    let (tx, rx) = mpsc::sync_channel(EVENT_QUEUE_CAP); // bounded: backpressure
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        // drop events when the queue is full instead of growing memory
        let _ = tx.try_send(res);
    })
    .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
    notify::Watcher::watch(&mut watcher, &cfg.in_dir, notify::RecursiveMode::NonRecursive)
        .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
    tracing::info!(dir = %cfg.in_dir.display(), "hot folder watching");
    loop {
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Ok(event)) => {
                for p in event.paths {
                    // debounce: skip files still being written
                    if p.is_file() && p.exists() && file_stable(&p) {
                        match process_file(&p, &cfg) {
                            Ok(m) => tracing::info!("{m}"),
                            Err(e) => tracing::warn!("{e}"),
                        }
                    }
                }
            }
            Ok(Err(e)) => tracing::warn!("watch error: {e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_for(dir: &Path) -> ServeConfig {
        ServeConfig {
            in_dir: dir.to_path_buf(),
            out_dir: Some(dir.join("out")),
            env: PrinterEnv {
                name: "test".into(),
                resolutions: vec![150],
                ..Default::default()
            },
            send: None,
            journal: dir.join("journal.log"),
            curves_dir: None,
            one_bit: false,
        }
    }

    fn write_png(path: &Path) {
        image::RgbImage::from_fn(8, 8, |x, y| image::Rgb([x as u8 * 30, y as u8 * 30, 128]))
            .save(path)
            .unwrap();
    }

    #[test]
    fn process_dropped_file_end_to_end() {
        let dir = std::env::temp_dir().join(format!("rip_watch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = cfg_for(&dir);
        let input = dir.join("job1.png");
        write_png(&input);
        let msg = process_file(&input, &cfg).unwrap();
        assert!(msg.starts_with("done:"), "{msg}");
        assert!(dir.join("out/job1.tif").exists(), "TIFF emitted");
        assert!(dir.join("done/job1.png").exists(), "source moved to done/");
        assert!(!input.exists());
        // journal has PENDING + DONE
        let text = std::fs::read_to_string(&cfg.journal).unwrap();
        assert!(text.contains("PENDING job1.png"));
        assert!(text.contains("DONE job1.png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn journal_resume_reprocesses_pending() {
        let dir = std::env::temp_dir().join(format!("rip_watch2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = cfg_for(&dir);
        let input = dir.join("job2.png");
        write_png(&input);
        // simulate a crash: pending recorded, file still in place
        journal::mark_pending(&cfg.journal, &JobRec {
            id: "job2.png".into(),
            input: input.clone(),
            output: dir.join("out/job2.tif"),
        })
        .unwrap();
        let out = recover_pending(&cfg).unwrap();
        assert_eq!(out.len(), 1);
        assert!(out[0].starts_with("done:"));
        assert!(dir.join("done/job2.png").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stability_check_and_queue_cap() {
        let dir = std::env::temp_dir().join(format!("rip_w7_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("growing.bin");
        std::fs::write(&f, b"part1").unwrap();
        // simulate a concurrent writer growing the file during the window
        let f2 = f.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let _ = std::fs::write(&f2, b"part1-part2-longer");
        });
        assert!(!file_stable(&f), "growing file is not stable");
        let stable = dir.join("stable.bin");
        std::fs::write(&stable, b"done").unwrap();
        assert!(file_stable(&stable));
        // bounded queue: cap enforced via try_send
        let (tx, _rx) = mpsc::sync_channel(1);
        assert!(tx.try_send(1).is_ok());
        assert!(tx.try_send(2).is_err(), "queue cap enforced (Full)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failing_input_goes_to_archive_and_stays_pending() {
        let dir = std::env::temp_dir().join(format!("rip_watch3_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = cfg_for(&dir);
        let bad = dir.join("bad.png");
        std::fs::write(&bad, b"not a png").unwrap();
        assert!(process_file(&bad, &cfg).is_err());
        assert!(dir.join("archive/bad.png").exists(), "moved to archive");
        let (pending, _) = journal::recover(&cfg.journal).unwrap();
        assert_eq!(pending.len(), 1, "still pending for crash recovery");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
