//! hrip-linearize: print/measure workflow CLI.
//!   hrip-linearize chart --patches 0,51,...,255 --out chart.tif
//!   hrip-linearize lut --patches 0,51,... --measurements meas.csv --out c.lut
//! All flag values are bounds-checked (no index panics); unknown flags and
//! missing values are typed errors; the measurements CSV is size-capped.



/// Cap on the measurements CSV file size (16 MB).
const MAX_MEAS_CSV_BYTES: u64 = 16 << 20;


fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: hrip-linearize chart|lut --patches <csv> [--out <file>] [--measurements <csv>]");
        std::process::exit(2);
    }
    let opts = divemost_core::linearize::parse_cli(&args)?;
    match opts.cmd.as_str() {
        "chart" => {
            let r = divemost_core::linearize::target_chart(&opts.patches, 4, 32)?;
            divemost_core::output::write_output(&opts.out, &r, false)?;
            println!("wrote target chart ({} patches) to {}", opts.patches.len(), opts.out.display());
        }
        "lut" => {
            let meas_path = opts
                .measurements
                .ok_or_else(|| anyhow::anyhow!("lut requires --measurements"))?;
            let meta = std::fs::metadata(&meas_path)?;
            if meta.len() > MAX_MEAS_CSV_BYTES {
                anyhow::bail!("measurements CSV {} bytes > {MAX_MEAS_CSV_BYTES} cap", meta.len());
            }
            let text = std::fs::read_to_string(&meas_path)?;
            let m = divemost_core::linearize::parse_measurements_csv(&text)?;
            let lut = divemost_core::linearize::compute_lut(&opts.patches, &m)?;
            std::fs::write(&opts.out, divemost_core::linearize::lut_bytes(&lut))?;
            println!("wrote 256-entry LUT to {}", opts.out.display());
        }
        _ => unreachable!(),
    }
    Ok(())
}
