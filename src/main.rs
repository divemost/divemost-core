//! CLI:
//!   divemost-rip <input.(jpg|png|tiff)> [-o out.png] [--cmyk] [--screen] [--planes <dir>] [--raw <file>]
//!   divemost-rip render --dpi 300 [--profile out.icc] [--tac 300] [--lpi 150] [--1bit] in.png out.tif

use anyhow::{bail, Result};
use divemost_core::{
    color::{clamp_raster_tac, ColorProfile, NaiveTransform, Transform},
    config::Config,
    curves::{self, CurveSet},
    icc::{IccTransform, RenderingIntent},
    input, marks, output,
    pdf::parse_pdf,
    printerenv, printstream, watch,
    raster::{ChannelRaster, Raster},
    render, screen, vardata,
};

use std::path::PathBuf;

/// Fetch the value following a flag (`args[i + 1]`), erroring if missing.
/// Effective output bit depth from the CLI flags.
fn depth_of(one_bit: bool, depth16: bool) -> output::BitDepth {
    if depth16 {
        output::BitDepth::Sixteen
    } else if one_bit {
        output::BitDepth::One
    } else {
        output::BitDepth::Eight
    }
}

fn take_value<'a>(args: &'a [String], i: usize, flag: &str) -> Result<&'a str> {
    args.get(i + 1)
        .map(|s| s.as_str())
        .ok_or_else(|| anyhow::anyhow!("{flag} requires a value"))
}

fn usage() -> ! {
    eprintln!("usage: divemost-rip <input.(jpg|png|tiff)> [-o out.png] [--cmyk] [--screen] [--planes <dir>] [--raw <file>]");
    eprintln!("       divemost-rip render --dpi <dpi> [--profile <out.icc>] [--tac <pct>] [--lpi <lpi>] [--1bit] [--16bit] [--printer <name>] [--env-dir <dir>] [--curves-dir <dir>] [--prn <out.prn>] [--send host:port] <in> <out.tif>");
    eprintln!("       divemost-rip serve --dir <in> --env <name> [--env-dir <dir>] [--out <dir>] [--send host:port] [--curves-dir <dir>]");
    eprintln!("       divemost-rip preview <in> <out.png> [--max-dim N]");
    std::process::exit(2);
}

fn main() -> Result<()> {
    divemost_core::log::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        usage();
    }
    if args[0] == "render" {
        return cmd_render(&args[1..]);
    }
    if args[0] == "serve" {
        return cmd_serve(&args[1..]);
    }
    if args[0] == "queue" {
        return cmd_queue(&args[1..]);
    }
    if args[0] == "validate" {
        return cmd_validate(&args[1..]);
    }
    if args[0] == "profiles" {
        return cmd_profiles();
    }
    if args[0] == "preview" {
        return cmd_preview(&args[1..]);
    }
    cmd_legacy(&args)
}

/// Convert a raster output (TIFF/raw planes) or image to a viewable PNG preview.
/// usage: divemost-rip preview <in.tif|in.png|...> <out.png> [--max-dim N]
fn cmd_preview(args: &[String]) -> Result<()> {
    if args.len() < 2 {
        bail!("usage: divemost-rip preview <in> <out.png> [--max-dim N]");
    }
    let (input, out) = (args[0].as_str(), args[1].as_str());
    let mut max_dim: u32 = 1600;
    let mut i = 2;
    while i < args.len() {
        if args[i] == "--max-dim" {
            max_dim = take_value(args, i, "--max-dim")?.parse()?;
            i += 1;
        } else {
            bail!("unknown argument: {}", args[i]);
        }
        i += 1;
    }
    let img = if input.to_ascii_lowercase().ends_with(".tif") || input.to_ascii_lowercase().ends_with(".tiff") {
        let raster = divemost_core::output::read_tiff_raster(std::path::Path::new(input))?;
        let rgb = raster.to_rgb8();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_raw(raster.width, raster.height, rgb)
            .ok_or_else(|| anyhow::anyhow!("preview: bad dims"))?)
    } else {
        image::open(input)?
    };
    use image::GenericImageView;
    let (w, h) = img.dimensions();
    let img = if w.max(h) > max_dim {
        img.resize(max_dim, max_dim, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    img.save(out)?;
    println!("preview {} -> {} ({}x{})", input, out, img.width(), img.height());
    Ok(())
}

/// List ICC profiles found in the default search paths (name, path, channels).
fn cmd_profiles() -> Result<()> {
    let all = divemost_core::profiles::scan_all();
    if all.is_empty() {
        println!("no profiles found in: {:?}", divemost_core::profiles::search_roots());
        return Ok(());
    }
    for p in &all {
        println!(
            "{}\t{}\t{} ch",
            p.name,
            p.path.display(),
            p.channels.map(|c| c.to_string()).unwrap_or_else(|| "?".into())
        );
    }
    Ok(())
}

/// Job queue management: hrip queue --list|--hold <id>|--release <id>|--reprint <id> [--dir <qdir>]
fn cmd_queue(args: &[String]) -> Result<()> {
    let mut dir = PathBuf::from("./queue");
    let mut action: Option<String> = None;
    let mut id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                let v = take_value(args, i, "--dir")?;
                i += 1;
                dir = PathBuf::from(v);
            }
            "--list" => action = Some("list".into()),
            "--hold" | "--release" | "--reprint" => {
                let v = take_value(args, i, args[i].as_str())?.to_string();
                i += 1;
                action = Some(args[i - 1].trim_start_matches("--").to_string());
                id = Some(v);
            }
            other if other.starts_with('-') => bail!("unknown argument: {other}"),
            _ => {}
        }
        i += 1;
    }
    let mut q = divemost_core::queue::Queue::open(&dir)?;
    match action.as_deref() {
        Some("list") | None => {
            for j in &q.jobs {
                println!("{} {:?} {:?} env={:?}", j.id, j.priority.label(), j.status, j.env);
            }
        }
        Some("hold") => q.hold(id.as_deref().unwrap())?,
        Some("release") => q.release(id.as_deref().unwrap())?,
        Some("reprint") => println!("{}", q.reprint(id.as_deref().unwrap())?),
        _ => bail!("unknown queue action"),
    }
    Ok(())
}

/// Hot-folder serve mode: divemost-rip serve --dir <in> --env <name>
///   [--env-dir <dir>] [--out <dir>] [--send host:port] [--curves-dir <dir>]
fn cmd_serve(args: &[String]) -> Result<()> {
    let mut in_dir: Option<PathBuf> = None;
    let mut env_name: Option<String> = None;
    let mut env_dir: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut send: Option<(String, u16)> = None;
    let mut curves_dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                let v = take_value(args, i, "--dir")?;
                i += 1;
                in_dir = Some(PathBuf::from(v));
            }
            "--env" => {
                let v = take_value(args, i, "--env")?;
                i += 1;
                env_name = Some(v.to_string());
            }
            "--env-dir" => {
                let v = take_value(args, i, "--env-dir")?;
                i += 1;
                env_dir = Some(PathBuf::from(v));
            }
            "--out" => {
                let v = take_value(args, i, "--out")?;
                i += 1;
                out_dir = Some(PathBuf::from(v));
            }
            "--send" => {
                let v = take_value(args, i, "--send")?;
                i += 1;
                let (h, p) = v
                    .rsplit_once(':')
                    .ok_or_else(|| anyhow::anyhow!("--send expects host:port"))?;
                send = Some((h.to_string(), p.parse()?));
            }
            "--curves-dir" => {
                let v = take_value(args, i, "--curves-dir")?;
                i += 1;
                curves_dir = Some(PathBuf::from(v));
            }
            other if other.starts_with('-') => bail!("unknown argument: {other}"),
            _ => {}
        }
        i += 1;
    }
    let in_dir = in_dir.ok_or_else(|| anyhow::anyhow!("serve requires --dir <in>"))?;
    let env_name = env_name.ok_or_else(|| anyhow::anyhow!("serve requires --env <name>"))?;
    let env_dir = env_dir
        .or_else(|| Config::default().env_dir)
        .unwrap_or_else(printerenv::default_env_dir);
    let env = printerenv::select_env(&env_dir, &env_name)?;
    let cfg = watch::ServeConfig {
        in_dir,
        out_dir,
        env,
        send,
        journal: env_dir.join("serve.journal"),
        curves_dir,
        one_bit: false,
    };
    watch::serve(cfg)?;
    Ok(())
}

/// New pipeline entry point: render <in> <out> with DPI / ICC / TAC / screen.
fn cmd_render(args: &[String]) -> Result<()> {
    let cfg_default = Config::default();
    let mut dpi = cfg_default.resolution_dpi;
    let mut profile: Option<PathBuf> = None;
    let mut tac = cfg_default.tac_percent;
    let mut lpi = cfg_default.screen_lpi;
    let mut one_bit = false;
    let mut depth16 = false;
    let mut screen_method = cfg_default.screen_method.clone();
    let mut dot_shape = cfg_default.dot_shape.clone();
    let mut marks_on = cfg_default.marks;
    let mut slug: Option<String> = None;
    let mut vdp_csv: Option<PathBuf> = None;
    let mut band_height: u32 = cfg_default.band_height;
    let mut send: Option<(String, u16)> = None;
    let mut prn: Option<PathBuf> = None;
    let mut cut_out: Option<PathBuf> = None;
    let mut printer: Option<String> = None;
    let mut env_dir: Option<PathBuf> = None;
    let mut curves_dir: Option<PathBuf> = None;
    let mut media: Option<String> = None;
    let mut positional: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dpi" => {
                let v = take_value(args, i, "--dpi")?;
                i += 1;
                dpi = v.parse()?;
            }
            "--profile" => {
                let v = take_value(args, i, "--profile")?;
                i += 1;
                profile = Some(PathBuf::from(v));
            }
            "--tac" => {
                let v = take_value(args, i, "--tac")?;
                i += 1;
                tac = v.parse()?;
            }
            "--lpi" => {
                let v = take_value(args, i, "--lpi")?;
                i += 1;
                lpi = v.parse()?;
            }
            "--1bit" => one_bit = true,
            "--16bit" => depth16 = true,
            "--screen" => {
                let v = take_value(args, i, "--screen")?;
                i += 1;
                screen_method = v.to_string();
            }
            "--dot-shape" => {
                let v = take_value(args, i, "--dot-shape")?;
                i += 1;
                dot_shape = v.to_string();
            }
            "--band-height" => {
                let v = take_value(args, i, "--band-height")?;
                i += 1;
                band_height = v.parse()?;
            }
            "--vdp" => {
                let v = take_value(args, i, "--vdp")?;
                i += 1;
                vdp_csv = Some(PathBuf::from(v));
            }
            "--marks" => marks_on = true,
            "--slug" => {
                let v = take_value(args, i, "--slug")?;
                i += 1;
                slug = Some(v.to_string());
            }
            "--send" => {
                let v = take_value(args, i, "--send")?;
                i += 1;
                let (h, p) = v
                    .rsplit_once(':')
                    .ok_or_else(|| anyhow::anyhow!("--send expects host:port"))?;
                send = Some((h.to_string(), p.parse()?));
            }
            "--prn" => {
                let v = take_value(args, i, "--prn")?;
                i += 1;
                prn = Some(PathBuf::from(v));
            }
            "--printer" => {
                let v = take_value(args, i, "--printer")?;
                i += 1;
                printer = Some(v.to_string());
            }
            "--cut" => {
                let v = take_value(args, i, "--cut")?;
                i += 1;
                cut_out = Some(PathBuf::from(v));
            }
            "--env-dir" => {
                let v = take_value(args, i, "--env-dir")?;
                i += 1;
                env_dir = Some(PathBuf::from(v));
            }
            "--curves-dir" => {
                let v = take_value(args, i, "--curves-dir")?;
                i += 1;
                curves_dir = Some(PathBuf::from(v));
            }
            "--media" => {
                let v = take_value(args, i, "--media")?;
                i += 1;
                media = Some(v.to_string());
            }
            other if other.starts_with('-') => bail!("unknown argument: {other}"),
            other => positional.push(PathBuf::from(other)),
        }
        i += 1;
    }
    if positional.len() != 2 {
        usage();
    }
    let depth16 = depth16 || cfg_default.bit_depth == 16;
    let (input_path, out_path) = (&positional[0], &positional[1]);

    // Per-printer environment: fold device descriptor into the defaults.
    let mut cfg_default = cfg_default;
    let mut active_env: Option<printerenv::PrinterEnv> = None;
    if let Some(name) = &printer {
        let dir = env_dir
            .clone()
            .or_else(|| cfg_default.env_dir.clone())
            .unwrap_or_else(printerenv::default_env_dir);
        let mut env = printerenv::select_env(&dir, name)?;
        env.apply_chemistry();
        // Media selection: white_required media forces a white-under layer.
        if let Some(m) = &media {
            let mp = env.select_media(m)?;
            if mp.white_required && !env.layers.layers.iter().any(|l| l.kind == divemost_core::layers::LayerKind::WhiteUnder && l.enabled) {
                env.layers.layers.insert(
                    0,
                    divemost_core::layers::LayerDef {
                        kind: divemost_core::layers::LayerKind::WhiteUnder,
                        ..Default::default()
                    },
                );
            }
        }
        cfg_default.apply_printer_env(&env);
        if dpi == Config::default().resolution_dpi {
            dpi = cfg_default.resolution_dpi; // env default unless --dpi given
        }
        if tac == Config::default().tac_percent {
            tac = cfg_default.tac_percent;
        }
        active_env = Some(env);
    }
    let curves = match &curves_dir {
        Some(d) => CurveSet::load_dir(d),
        None => CurveSet::identity(),
    };

    // Color transform: ICC output profile if given, else naive CMYK.
    // --profile accepts a full path OR a bare name resolved from the default
    // profile search paths (DIVEMOST_PROFILE_DIR, ProgramData, XDG, …).
    let profile = match &profile {
        Some(p) => Some(divemost_core::profiles::resolve(&p.to_string_lossy())?),
        None => None,
    };
    let transform: Box<dyn Transform> = match &profile {
        Some(p) => Box::new(IccTransform::from_profile_path(p, RenderingIntent::RelativeColorimetric)?),
        None => Box::new(NaiveTransform::new(4)),
    };

    // PDF input (incl. PDF-based .ai, whose header is %PDF): rasterize every
    // page at target dpi, write multi-page TIFF.
    let ext = input_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let pdf_like = ext == "pdf"
        || (ext == "ai"
            && std::fs::read(input_path)
                .map(|b| input::is_pdf_bytes(&b))
                .unwrap_or(false));
    if pdf_like {
        let bytes = std::fs::read(input_path)?;
        if bytes.len() as u64 > cfg_default.max_file_bytes {
            bail!(
                "file too large: {} bytes > {} limit",
                bytes.len(),
                cfg_default.max_file_bytes
            );
        }
        let doc = parse_pdf(&bytes)?;
        if doc.pages.is_empty() {
            bail!("PDF has no pages");
        }
        // Cut-contour export: HPGL or DXF by extension.
        if let Some(cut) = &cut_out {
            let contours = divemost_core::contour::extract_from_page(&doc.pages[0], &doc)?;
            divemost_core::contour::ensure_nonempty(&contours)?;
            let ext = cut.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            let text = if ext == "dxf" {
                divemost_core::cutter::to_dxf(&contours, &input_path.display().to_string())?
            } else {
                divemost_core::cutter::to_hpgl(&contours)?
            };
            std::fs::write(cut, text)?;
            println!("wrote {} cut contour(s) to {}", contours.len(), cut.display());
        }
        let mut rasters = Vec::new();
        for p in &doc.pages {
            let page = render::rasterize_pdf_page(p, &doc.objects, dpi as f64, cfg_default.max_pixels)?;
            let ch = ChannelRaster::from_page_with(&page, transform.as_ref())?;
            rasters.push(ch.into_raster());
        }
        let refs: Vec<&Raster> = rasters.iter().collect();
        if one_bit {
            let method = screen::ScreenMethod::parse(&screen_method);
            let shape = screen::DotShape::parse(&dot_shape);
            let screened: Vec<Raster> = refs
                .iter()
                .map(|r| screen::halftone(r, method, dpi, lpi, shape, &cfg_default.am_angles))
                .collect();
            let srefs: Vec<&Raster> = screened.iter().collect();
            output::write_tiff_multipage(out_path, &srefs, true)?;
        } else {
            output::write_tiff_multipage(out_path, &refs, false)?;
        }
        println!("rendered {} ({} pages) -> {} at {} dpi", input_path.display(), rasters.len(), out_path.display(), dpi);
        return Ok(());
    }

    let page = input::load_page_with_limits(
        input_path,
        cfg_default.max_file_bytes,
        cfg_default.max_pixels,
    )?;
    let page = render::resize_for_dpi(&page, dpi)?;

    let channels = transform.channels();
    let names = transform.channel_names();
    tracing::info!(dpi, channels, ?names, "rendering");

    let mut raster = if band_height < page.height {
        // Phase 7: banded render (byte-identical to single-pass, memory-capped)
        render::render_banded(&page, dpi, band_height, transform.as_ref(), cfg_default.memory_cap_bytes)?
    } else {
        ChannelRaster::from_page_with(&page, transform.as_ref())?.into_raster()
    };

    // Per-channel ink linearization curves (independent of ICC), applied
    // BEFORE screening; then curve-based GCR when the output has a K channel.
    curves.apply(&mut raster);
    let gcr = cfg_default.gcr_percent;
    if gcr > 0 && raster.planes.len() >= 4 {
        curves::apply_gcr_curved(&mut raster, gcr);
    }
    // Ink optimization: stronger GCR + spot-to-process under TAC.
    if cfg_default.ink_optimize && raster.planes.len() > 4 {
        divemost_core::icc::spot_to_process_under_tac(&mut raster, tac)?;
    }

    // Apply the printer env's functional layer stack (primer/white/process/
    // varnish) — plane order follows the stack.
    if let Some(env) = &active_env {
        if env.layers.layers.len() > 1 {
            raster = divemost_core::layers::apply_stack(
                &raster,
                &env.layers,
                &divemost_core::layers::WhiteConfig::default(),
            )?;
        }
    }

    // TAC clamp across planes.
    if tac < 400 {
        let mut refs: Vec<&mut [u8]> = raster.planes.iter_mut().map(|p| p.data.as_mut_slice()).collect();
        clamp_raster_tac(&mut refs, tac);
    }

    // Print marks into the margins (Phase 4).
    if marks_on {
        let mc = marks::MarksConfig {
            slug: slug.clone(),
            margin: cfg_default.marks_margin,
            ..Default::default()
        };
        raster = marks::draw_marks(&raster, &mc)?;
    }

    // VDP: merge each CSV record into the base raster (parallel), write a
    // multi-page TIFF (or numbered files when --vdp-dir is given).
    if let Some(csv_path) = &vdp_csv {
        // typed pre-checks: file size vs max_file_bytes, record count cap
        let (headers, records) = vardata::read_csv_records_with_headers(
            csv_path,
            cfg_default.max_file_bytes,
            cfg_default.max_records,
        )?;
        // deterministic default zone field: FIRST CSV header, not HashMap order
        let field = headers.first().cloned().unwrap_or_else(|| "field".into());
        let zones = vec![vardata::VdpZone {
            zone: vardata::VariableZone {
                x: raster.width / 4,
                y: raster.height / 4,
                width: raster.width / 2,
                height: 40,
                field,
            },
            kind: vardata::ZoneKind::Text,
        }];
        // static base shared via Arc; pages streamed to the TIFF writer in
        // bounded parallel batches so memory stays flat regardless of N
        let mut cache = vardata::StaticCache::new();
        let key = vardata::hash_bytes(&std::fs::read(input_path).unwrap_or_default());
        let base = std::sync::Arc::new(cache.get_or_store(key, raster.clone()));
        let mut wtr = output::TiffMultiWriter::create(out_path, depth_of(one_bit, depth16))?;
        const BATCH: usize = 8;
        for chunk in records.chunks(BATCH) {
            let pages = vardata::render_records_parallel(&base, &zones, chunk);
            for p in &pages {
                wtr.add_page(p)?;
            }
        }
        let n_pages = wtr.page_count();
        wtr.finish()?;
        println!("vdp: {} records -> {} pages in {}", records.len(), n_pages, out_path.display());
        return Ok(());
    }

    if one_bit {
        let method = screen::ScreenMethod::parse(&screen_method);
        let shape = screen::DotShape::parse(&dot_shape);
        let mut screened = screen::halftone(&raster, method, dpi, lpi, shape, &cfg_default.am_angles);
        std::mem::swap(&mut raster, &mut screened);
        output::write_output_depth(out_path, &raster, depth_of(true, depth16))?;
    } else {
        output::write_output_depth(out_path, &raster, depth_of(false, depth16))?;
    }
    // Print stream (--prn file and/or --send host:port, raw TCP 9100-style).
    if prn.is_some() || send.is_some() {
        let opts = printstream::PrintStreamOptions {
            job: out_path.display().to_string(),
            format: printstream::PrintFormat::parse(
                active_env
                    .as_ref()
                    .map(|e| e.print_format())
                    .unwrap_or(&cfg_default.print_format),
            ),
            file_name: input_path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "job".into()),
            dpi,
            media: String::new(),
            tac_percent: tac,
            mode: if one_bit {
                "1BIT".into()
            } else if depth16 {
                "16BIT".into()
            } else {
                "8BIT".into()
            },
            commands: cfg_default.print_commands.clone(),
            band_height,
            quality: 4,
            overlap: 4,
            passes: active_env.as_ref().map(|e| e.passes).unwrap_or(1),
            bidirectional: active_env.as_ref().map(|e| e.bidirectional).unwrap_or(true),
            lamp_dose: if active_env.as_ref().map(|e| e.ink_chemistry == "uv").unwrap_or(false) { 80 } else { 0 },
            cure_gloss: true,
        };
        let stream = printstream::build_print_stream(&raster, &opts)?;
        if let Some(p) = &prn {
            let part = p.with_extension("prn.part");
            std::fs::write(&part, &stream)?;
            std::fs::rename(&part, p)?;
            println!("wrote print stream ({} bytes) to {}", stream.len(), p.display());
        }
        if let Some((h, port)) = &send {
            printstream::send_print_stream(h, *port, &stream)?;
            println!("sent print stream ({} bytes) to {h}:{port}", stream.len());
        }
    }
    println!(
        "rendered {} -> {} ({}x{}, {} channels, dpi {}, tac {}%, {})",
        input_path.display(),
        out_path.display(),
        raster.width,
        raster.height,
        raster.planes.len(),
        dpi,
        tac,
        if one_bit { "1-bit" } else { "8-bit" }
    );
    Ok(())
}

fn cmd_legacy(args: &[String]) -> Result<()> {
    let input_path = PathBuf::from(&args[0]);
    let mut out = PathBuf::from("raster.png");
    let mut cmyk = false;
    let mut do_screen = false;
    let mut planes_dir: Option<PathBuf> = None;
    let mut raw_file: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                let v = take_value(args, i, "-o")?;
                i += 1;
                out = PathBuf::from(v);
            }
            "--cmyk" => cmyk = true,
            "--screen" => do_screen = true,
            "--planes" => {
                let v = take_value(args, i, "--planes")?;
                i += 1;
                planes_dir = Some(PathBuf::from(v));
            }
            "--raw" => {
                let v = take_value(args, i, "--raw")?;
                i += 1;
                raw_file = Some(PathBuf::from(v));
            }
            other => bail!("unknown argument: {other}"),
        }
        i += 1;
    }

    let profile = if cmyk { ColorProfile::Cmyk } else { ColorProfile::Rgb };
    let page = input::load_page(&input_path)?;
    let mut raster = Raster::from_page(&page, profile)?;

    // Demo variable-data zone: a box in the top-left quarter.
    let (zw, zh) = (raster.width / 4, raster.height / 4);
    vardata::apply_zones(
        &mut raster,
        &[vardata::VariableZone {
            x: 0,
            y: 0,
            width: zw,
            height: zh,
            field: "record_id".into(),
        }],
    );

    if do_screen {
        raster = screen::halftone_raster(&raster);
    }

    if let Some(dir) = &planes_dir {
        raster.write_planes(dir)?;
        println!("wrote {} plane(s) to {}", raster.planes.len(), dir.display());
    }
    if let Some(raw) = &raw_file {
        output::write_raw_atomic(raw, &raster)?;
        println!("wrote raw raster to {}", raw.display());
    }

    let rgb = raster.to_rgb8();
    image::save_buffer(&out, &rgb, raster.width, raster.height, image::ColorType::Rgb8)?;
    println!(
        "rasterized {} -> {} ({}x{}, {} planes, profile {:?})",
        input_path.display(),
        out.display(),
        raster.width,
        raster.height,
        raster.planes.len(),
        raster.profile
    );
    Ok(())
}

/// Preflight: hrip validate [--dpi N] in.pdf — prints text report and JSON.
fn cmd_validate(args: &[String]) -> Result<()> {
    let mut dpi = 300u32;
    let mut positional: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dpi" => {
                let v = take_value(args, i, "--dpi")?;
                i += 1;
                dpi = v.parse()?;
            }
            other if other.starts_with('-') => bail!("unknown argument: {other}"),
            other => positional.push(PathBuf::from(other)),
        }
        i += 1;
    }
    if positional.len() != 1 {
        bail!("validate expects exactly one input file");
    }
    let report = divemost_core::preflight::validate_file(&positional[0], dpi)?;
    print!("{}", report.to_text());
    eprintln!("{}", report.to_json());
    if !report.file_ok {
        std::process::exit(1);
    }
    Ok(())
}
