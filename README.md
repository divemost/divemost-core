# harlequin-rip-core

A pure-Rust RIP (raster image processor) core for large-format inkjet
printing: input decode -> ICC color management -> colorant planes ->
optional AM screening -> TIFF/raw/PNG output, with a C API for embedding.

No AGPL code: the ICC engine (`src/icc.rs`) is original pure Rust
(MIT/Apache compatible). Phase 2's PDF engine will be PDFium (BSD).

## Build & test

```sh
cargo build
cargo clippy --all-targets
cargo test
```

## Usage

Legacy pipeline (unchanged):

```sh
harlequin-rip <input.(jpg|png|tiff)> [-o out.png] [--cmyk] [--screen] [--planes <dir>] [--raw <file>]
```

Render pipeline (Phase 1):

```sh
harlequin-rip render --dpi 300 [--profile out.icc] [--tac 300] [--lpi 150] [--1bit] [--16bit] in.png out.tif
```

| Flag | Effect |
|---|---|
| `--dpi N` | Target resolution; the page is resized (Lanczos3) when the input DPI differs. |
| `--profile P` | Output ICC profile; channel count = profile channels (CMYK default, N-channel for extended inkjet sets). Without it, a naive CMYK separation is used. |
| `--tac PCT` | Total Area Coverage clamp (percent), applied per pixel across all planes. |
| `--lpi F` | AM screen frequency (lines per inch) for `--1bit`. |
| `--1bit` | Halftone with the C15/M75/K45/Y0 angle set and write a packed 1-bit TIFF. |
| `--16bit` | Write a 16-bit multi-channel TIFF (BitsPerSample=16, SampleFormat=uint, big-endian u16 samples; each u8 sample is expanded via `v*257`, so 255 -> 65535). Works for single-page and VDP multi-page output. |

Output is written atomically (`.part` + rename) and is byte-reproducible
(no timestamps in raster bytes). Formats: 8-bit multi-channel TIFF
(default), 16-bit multi-channel TIFF (`--16bit`), packed 1-bit TIFF
(`--1bit`), raw plane dump, RGB PNG preview.

PDF input (Phase 2, pure Rust — no native PDFium dependency):

```sh
harlequin-rip render --dpi 300 in.pdf out.tif   # multi-page PDF -> multi-page TIFF
```

Phase 4 — screening & marks: `--screen am|fm|fs` (AM rotated screens with
configurable per-channel angles and `--dot-shape round|square|elliptical`,
FM via a deterministic in-code seeded blue-noise LUT, or Floyd–Steinberg),
`--marks` / `--slug <text>` draw crop/registration/trim marks and a job slug
into the margins (`src/marks.rs`). Phase 5 — output drivers (`src/output.rs`):
8-bit multi-channel TIFF, packed 1-bit TIFF, multi-page TIFF, PNG preview,
JPEG — all atomic (`.part` + rename) and byte-deterministic; multi-page jobs
can be numbered `stem_0001.ext…` (`numbered_paths`). Phase 6 — VDP
(`src/vardata.rs`): `--vdp records.csv` merges each CSV record into text /
1D-barcode / QR-style / image zones of a cached static base (keyed by file
hash), rendered in parallel with rayon, written as a multi-page TIFF.
Phase 7 — performance (`src/render.rs`): `--band-height <px>` renders in
horizontal bands with per-band memory accounting (`MemAccount`, typed error
on cap exceeded); `render_banded_stream` streams bands to a sink without
holding a full-page raster, byte-identical to single-pass output.

Print stream & hot folder (Phases 10+):

```sh
harlequin-rip render --dpi 300 --prn out.prn in.png out.tif      # also write a .prn stream
harlequin-rip render --dpi 300 --send 192.168.1.50:9100 in.png out.tif
harlequin-rip serve --dir ./hot --env mutoh_x1 --env-dir ./printerenv \
    [--out ./out] [--send host:9100] [--curves-dir ./curves]
```

- `src/compress.rs` — Apple PackBits encode/decode; used by the print stream
  and by `output::write_tiff_multipage_packbits` (TIFF compression 32773).
- `src/printstream.rs` — brand-agnostic print-stream layer. A **registry**
  (`stream_registry()` / `stream_builder(name)`) maps format names to builder
  fns; `build_print_stream` dispatches through it, so adding a printer brand =
  one new builder fn + a `brand` entry in the printer env JSON — the pipeline
  never changes. Registered formats: `pjl` (generic PJL header +
  framed PackBits bands, configurable `print_commands` with
  `{dpi} {media} {tac} {mode} {job} {passes} {direction} {cure} {lamp}` …) and
  `mutoh_pm` (`\x07Mutoh_PM` + `*ID800;*TM1;*PQ<q>;*IP,<passes>;*DN<passes>;…*FN,<file>,mutoh;*FF;`
  + `\x1bE`, ESC-raster `*r<S>S/*r<T>T/*r-<overlap>U/*r0A`, per-band
  `\x1b*b<n>M\x1b*b<n>V<packbits>`, `\x1b*rC\x1bE` — structure matches the Mutoh
  LFP driver SDK `.prn` samples; no sample bytes copied). The printer env
  selects the format via `brand` (`mutoh` → `mutoh_pm`; Mutoh model prefixes
  HA-/VJ-/RJ-/XP- also → `mutoh_pm`; otherwise generic `pjl`), overridable
  with config `print_format`.
- `src/printerenv.rs` — per-printer JSON device descriptors, incl.
  PrinterConfig.xml-style `printer_model`/`version` and a `brand` field that
  selects the print-stream format (`PrinterEnv::print_format()`).
  Also: `<name>.json`
  in `--env-dir`, default `%PROGRAMDATA%/harlequin/env` / `/usr/share/harlequin/env`
  / `$HARLEQUIN_ENV_DIR`): resolutions, media widths, ink limit, channels,
  marks, output mode. Selected with `--printer <name>` and folded into the
  config (`Config::apply_printer_env`).
- `src/curves.rs` — per-channel 256-entry ink linearization LUTs applied
  before screening (embedded identity defaults, `--curves-dir` override),
  plus curve-based GCR (`gcr_percent` reimplemented via `gcr_curve`,
  ICC-independent, matches legacy math within ±1).
- `src/watch.rs` — hot-folder serve mode: `notify`-watched directory,
  per-file render with the printer env, `.prn`/TCP/TIFF output, source moved
  to `done/` (or `archive/` on failure), journal-based crash recovery
  (`journal::recover` re-runs pending entries on startup).

Competitive feature set (flatten / nest / cut / linearize / ink-opt / queue /
spots / preflight):

- `src/flatten.rs` — blend modes Normal/Multiply/Screen/Overlay (PDF 1.4
  formulas; other modes documented as falling back to Normal) + CMYK
  overprint simulation (knockout vs overprint honoring OP/OPM).
- `src/nest.rs` — exact tiling offsets for oversized jobs (with overlap) and
  shelf bin-packing of multiple jobs on a roll (90° rotation only when
  flagged rotatable), no overlaps by construction.
- `src/contour.rs` + `src/cutter.rs` — cut-contour extraction (spot cut color
  names CutContour/Cut/KissCut; ISO 19593 /ProcessingSteps presence detected)
  and HPGL (PU/PD) / DXF (LWPOLYLINE) export. CLI: `render --cut out.hpgl|dxf`.
- `src/linearize.rs` + `tools/linearize.rs` (bin `hrip-linearize`) — target
  chart generation, measurement CSV import, monotonic 256-entry LUT with
  fixed endpoints, `.lut` output loadable by `curves.rs`.
- `src/icc.rs` — ink optimization: `gcr_curve_strong` (stronger GCR) and
  `spot_to_process_under_tac` (spot→process under TAC), config `ink_optimize`.
- `src/queue.rs` — priority queue (P0–P3), hold/release/reprint, per-job env,
  JSONL history. CLI: `hrip queue --list|--hold|--release|--reprint <id> [--dir D]`.
- `src/spots.rs` — spot channels routed to designated output planes via the
  printer env channel map; print stream emits them as separate bands in order.
- `src/preflight.rs` — PDF/X-style checks (output-intent ICC, page boxes,
  fonts embedded, image dpi vs target, transparency warning). CLI:
  `hrip validate [--dpi N] in.pdf` prints text + JSON report, exit 1 on FAIL.

Printer-class features (layers / white / varnish-UV / chemistry / rotary /
cure / multi-pass / DTG / media):

- `src/layers.rs` — ordered functional `LayerStack` (Primer, WhiteUnder,
  Process, WhiteOver, Varnish, Spot) with per-layer enable/density/passes/
  gloss, serialized in the printer env JSON; `apply_stack` maps layers to
  output planes in stack order. White underbase mask is derived from CMYK
  coverage (threshold + density), overbase and highlight-pass flags included.
  Multi-pass varnish = N planes with increasing coverage (build-up).
- `src/printerenv.rs` — `ink_chemistry` (solvent/ecosolvent/latex/water/uv)
  with TAC/GCR/dot-gain presets (`chemistry_presets`, applied by
  `apply_chemistry`); `media` DB of substrate profiles (`select_media`,
  `white_required`, adhesion note, curve ref); `passes` + `bidirectional`.
  CLI: `render --printer <name> [--media <name>]`.
- `src/rotary.rs` — `RotaryTemplate` (diameter/length/taper/stitch overlap),
  circumference = π·d Y-mapping, wrap-around X, per-pass rotation angles.
- `src/printstream.rs` — UV cure + multi-pass encoded in the PJL template
  (`{passes} {direction} {cure} {lamp}` placeholders) and per-band flag bytes
  (bidi/gloss) + pass count. `src/screen.rs::halftone_passes` scales dot
  amplitude by 1/passes.
- `src/dtg.rs` — pretreat map, garment platens S–3XL, choke/spread of the
  white mask (mm at px/mm) vs color, stretch compensation factor.

Supported PDF subset (`src/pdf.rs` parser + `src/render.rs` rasterizer):
classic xref tables and xref streams, FlateDecode (via `flate2`) and
DCTDecode (JPEG passthrough) streams, page tree with MediaBox/CropBox
cropping, content-stream operators q/Q/cm/w, fill/stroke colors
(rg/g/k/RG/G/K, ICCBased best-effort), path construction m/l/c/re/h with
nonzero/evenodd fill and stroke, basic text (BT/Tf/Td/Tj, WinAnsi — glyphs
are approximated, no full shaping), and embedded image XObjects.
Malformed PDFs return errors, never panic.

## Input formats (`src/input.rs`)

| Extension | Handling |
|---|---|
| `.png` `.jpg` `.jpeg` `.tif` `.tiff` | Raster decode via the `image` crate; embedded ICC (PNG iCCP / JPEG APP2) is surfaced; PNG pHYs sets the DPI. |
| `.pdf` | Pure-Rust PDF engine (above); multi-page -> multi-page TIFF. |
| `.ai` | If the header is `%PDF` within the first 1024 bytes (all AI CS+ files), routed to the PDF engine; legacy PostScript-based `.ai` returns a typed error (EPS/PS subset planned). |
| `.svg` | Rasterized at target DPI (96 user-unit DPI base) via `resvg`/`usvg`/`tiny-skia` (all MIT), pure Rust — `src/svg.rs`. |
| `.eps` `.ps` | Explicit typed error (planned stage). |

File-size and pixel-count limits are enforced before any decode.

## Configuration

`src/config.rs` loads a TOML file (`Config::load`) with defaults for every
key: `resolution_dpi`, `output_format`, `icc_output`/`icc_input`,
`tac_percent`, `band_height`, `threads`, `memory_cap_bytes`, `max_pixels`,
`max_file_bytes`, `screen_lpi`, `gcr_percent`, `bit_depth` (8 or 16; 16
selects 16-bit TIFF output by default, overridable per run with `--16bit`),
`print_commands` (PJL header lines for `--prn`/`--send`), `env_dir`,
`curves_dir`. Input limits (`max_file_bytes`,
`max_pixels`) are enforced **before** decoding; all decode paths are
panic-free on corrupt input (tested).

## C API (ffi.rs)

- `harlequin_rip_version()`
- `harlequin_rip_process(path, cmyk, &w, &h, &planes)`
- `hrip_config_load(path)` — load a TOML config
- `hrip_last_error()` — thread-local last error message

## Layout

- `input.rs` — decode + embedded ICC extraction (PNG iCCP / JPEG APP2 via the
  `image` crate) + PNG pHYs DPI
- `icc.rs` — pure-Rust ICC engine: v2/v4 header + tag table, matrix/TRC
  profiles (curv + all parametric para types), A2B0/B2A0 CLUTs (mft1/mft2)
  with tetrahedral interpolation, **DeviceLink profiles** (direct
  device→device A2B0 chains), rendering intents, **named spot inks**
  (`SpotInk` with tint scaling on extra planes), **CxF/X-4 spectral import**
  (`parse_cxf` → reflectance → Lab under D50), **CIEDE2000** deltaE, and ICC
  writers for matrix/TRC and DeviceLink profiles.
- `color.rs` — `Transform` trait (N channels incl. spots), naive separation
  fallback, TAC clamp, and **GCR/UCR black generation** (`apply_gcr`,
  `gcr_percent` in config).
- `color.rs` — `Transform` trait; naive N-channel separation (fallback) and
  TAC clamp
- `pdf.rs` — pure-Rust PDF parser (objects, xref table/stream, FlateDecode, page tree, page boxes)
- `render.rs` — DPI-aware resize, banded rendering with memory accounting (`render_banded` / `render_banded_stream`), and the PDF scanline rasterizer (`rasterize_pdf_page`)
- `screen.rs` — AM screens (dot shapes, per-channel angles), FM blue-noise LUT (seeded, in-code), Floyd–Steinberg
- `marks.rs` — crop/registration/trim marks + job slug in margins
- `vardata.rs` — VDP zones (text/1D/QR/image), CSV records, static-art cache, rayon parallel merge
- `raster.rs` — colorant planes, raw/PNG writers
- `output.rs` — 8-bit and 16-bit multi-channel TIFF with ExtraSamples
  (unspecified) for spot planes and channel names in ImageDescription,
  packed 1-bit TIFF,
  atomic writes

## Profile search paths (`src/profiles.rs`)

ICC profiles are searched recursively (.icc/.icm, depth ≤ 8, ≤ 4096 files) in
`$HARLEQUIN_PROFILE_DIR`, then platform defaults: `%PROGRAMDATA%\Mutoh\VerteLith\Profiles`
+ `%PROGRAMDATA%\harlequin\profiles` (Windows); `$XDG_DATA_DIRS/*/harlequin/profiles`,
`/usr/local/share/harlequin/profiles`, `/usr/share/harlequin/profiles`,
`~/.local/share/harlequin/profiles` (Linux/macOS). `--profile` accepts a full
path or a bare name resolved from these dirs. `hrip profiles` lists all found
profiles (name, path, channel count via the rip-icc parser).
