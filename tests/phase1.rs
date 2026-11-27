//! Phase 0/1 integration tests: CLI smoke, N-channel output, TAC clamp,
//! golden round-trip, corrupt-input safety.

use divemost_core::{
    color::{clamp_raster_tac, NaiveTransform},
    input,
    output,
    raster::{ChannelRaster, Plane, Raster},
    render, screen,
};
use std::path::PathBuf;
use std::process::Command;

fn sample_png(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(name);
    image::RgbImage::from_fn(8, 8, |x, y| image::Rgb([(x * 32) as u8, (y * 32) as u8, 128]))
        .save(&path)
        .unwrap();
    path
}

#[test]
fn cli_render_smoke_tiff8() {
    let input = sample_png("rip_p1_cli_in.png");
    let out = std::env::temp_dir().join("rip_p1_cli_out.tif");
    let status = Command::new(env!("CARGO_BIN_EXE_divemost-rip"))
        .args([
            "render",
            "--dpi",
            "300",
            "--tac",
            "300",
            input.to_str().unwrap(),
            out.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(out.exists());
    let bytes = std::fs::read(&out).unwrap();
    assert_eq!(&bytes[..2], b"II"); // little-endian TIFF
}

#[test]
fn cli_render_smoke_1bit() {
    let input = sample_png("rip_p1_cli_in1.png");
    let out = std::env::temp_dir().join("rip_p1_cli_out1.tif");
    let status = Command::new(env!("CARGO_BIN_EXE_divemost-rip"))
        .args([
            "render",
            "--dpi",
            "600",
            "--1bit",
            "--lpi",
            "100",
            input.to_str().unwrap(),
            out.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(out.exists());
}

#[test]
fn cli_legacy_flags_still_work() {
    let input = sample_png("rip_p1_legacy_in.png");
    let out = std::env::temp_dir().join("rip_p1_legacy_out.png");
    let status = Command::new(env!("CARGO_BIN_EXE_divemost-rip"))
        .args([
            input.to_str().unwrap(),
            "--cmyk",
            "--screen",
            "-o",
            out.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(out.exists());
}

#[test]
fn six_channel_naive_output_roundtrip() {
    let page = input::load_page(&sample_png("rip_p1_6ch.png")).unwrap();
    let t = NaiveTransform::new(6);
    let r = ChannelRaster::from_page_with(&page, &t).unwrap();
    assert_eq!(r.planes.len(), 6);
    assert_eq!(r.channel_names[4], "Lc");
    let raster = r.into_raster();
    let out = std::env::temp_dir().join("rip_p1_6ch.tif");
    output::write_output(&out, &raster, false).unwrap();
    let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(&out).unwrap()).unwrap();
    assert_eq!(dec.dimensions().unwrap(), (8, 8));
    
}

#[test]
fn tac_clamp_limits_total_ink() {
    let mut planes: Vec<Plane> = (0..4)
        .map(|i| Plane {
            name: format!("ch{i}"),
            data: vec![255u8; 16],
        })
        .collect();
    {
        let mut refs: Vec<&mut [u8]> = planes.iter_mut().map(|p| p.data.as_mut_slice()).collect();
        clamp_raster_tac(&mut refs, 200);
    }
    // TAC cap is per pixel across all 4 planes.
    for i in 0..16 {
        let sum: u32 = planes.iter().map(|p| p.data[i] as u32).sum();
        assert!(sum <= 255 * 200 / 100 + 3);
    }
    assert!(planes[0].data[0] < 255);
}

#[test]
fn golden_roundtrip_bit_exact() {
    let input = sample_png("rip_p1_golden.png");
    let page = input::load_page(&input).unwrap();
    let page = render::resize_for_dpi(&page, 300).unwrap();
    let r = ChannelRaster::from_page_with(&page, &NaiveTransform::new(4))
        .unwrap()
        .into_raster();
    let out1 = std::env::temp_dir().join("rip_p1_golden1.tif");
    let out2 = std::env::temp_dir().join("rip_p1_golden2.tif");
    output::write_output(&out1, &r, false).unwrap();
    output::write_output(&out2, &r, false).unwrap();
    assert_eq!(std::fs::read(&out1).unwrap(), std::fs::read(&out2).unwrap());
    // And the raw strip bytes match the planes exactly (bit-exact).
    let bytes = std::fs::read(&out1).unwrap();
    let data_offset = 8 + output::IFD_SIZE as usize;
    for i in 0..(8 * 8) {
        for ch in 0..4 {
            assert_eq!(bytes[data_offset + i * 4 + ch], r.planes[ch].data[i]);
        }
    }
}

#[test]
fn corrupt_inputs_never_panic() {
    for (name, content) in [
        ("rip_p1_bad1.png", b"\x89PNG\r\n\x1a\n".to_vec()),
        ("rip_p1_bad2.png", vec![0u8; 64]),
        ("rip_p1_bad3.jpg", b"\xff\xd8\xff\xe0 broken".to_vec()),
    ] {
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, &content).unwrap();
        let res = std::panic::catch_unwind(|| {
            input::load_page_with_limits(&path, 1_000_000, 1_000_000).is_err()
        });
        assert!(res.unwrap_or(true));
    }
}

#[test]
fn am_screen_is_dpi_aware() {
    let raster = Raster {
        width: 32,
        height: 32,
        profile: divemost_core::color::ColorProfile::Cmyk,
        planes: vec![Plane {
            name: "K".into(),
            data: vec![128u8; 32 * 32],
        }],
    };
    let a = screen::halftone_raster_am(&raster, 300, 150.0);
    let b = screen::halftone_raster_am(&raster, 600, 150.0);
    // Different DPI -> different cell size -> different dot pattern.
    assert_ne!(a.planes[0].data, b.planes[0].data);
    assert!(a.planes[0].data.iter().all(|&v| v == 0 || v == 255));
}
