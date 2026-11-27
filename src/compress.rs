//! Apple PackBits compression (the TIFF "PackBits" compression scheme, tag
//! 32773). Pure Rust, no deps, panic-free on hostile input.
//!
//! Used by the print stream (feature: raw TCP 9100) and available to the
//! TIFF writer via `output::write_tiff_multipage_packbits`.

use crate::error::{Error, Result};

/// Encode `data` with PackBits. Runs of 2..=128 equal bytes become a
/// literal-copy header `257 - n` (i.e. 129..=255) + n bytes; other bytes
/// are accumulated into literal runs of up to 128 bytes (header n-1).
pub fn packbits_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 128 + 16);
    let mut i = 0;
    while i < data.len() {
        // measure the run at i
        let mut run = 1usize;
        while i + run < data.len() && data[i + run] == data[i] && run < 128 {
            run += 1;
        }
        if run >= 2 {
            out.push((257u16 - run as u16) as u8); // 255..=129 for run 2..=128
            out.push(data[i]);
            i += run;
        } else {
            // literal run: gather until a run of >=2 starts or 128 reached
            let start = i;
            let mut lit = 0usize;
            while i < data.len() && lit < 128 {
                let mut r = 1usize;
                while i + r < data.len() && data[i + r] == data[i] && r < 128 {
                    r += 1;
                }
                if r >= 2 && lit > 0 {
                    break; // flush literals, handle the run next
                }
                if r >= 2 && lit == 0 {
                    break; // let the run branch handle it
                }
                i += 1;
                lit += 1;
            }
            if lit == 0 {
                // single byte that starts a run of 2 handled above; safety net
                out.push(0);
                out.push(data[i]);
                i += 1;
                continue;
            }
            out.push((lit - 1) as u8);
            out.extend_from_slice(&data[start..start + lit]);
        }
    }
    out
}

/// Absolute cap on decoded bytes, independent of the caller's `out_len`
/// (defense against zip-bomb style expansion): 256 MB.
pub const MAX_DECODE_BYTES: usize = 256 << 20;

/// Shared single-pass PackBits decode core: decodes until `cap` output bytes
/// or end of input, then requires exactly `out_len` bytes. Returns the
/// decoded bytes and how many input bytes were consumed. Errors (not
/// panics) on truncated/overflowing streams.
fn decode_core(input: &[u8], out_len: usize, cap: usize) -> Result<(Vec<u8>, usize)> {
    let cap = out_len.min(cap);
    let mut out = Vec::with_capacity(cap.min(1 << 20));
    let mut i = 0usize;
    while i < input.len() && out.len() < cap {
        let n = input[i] as i8; // signed interpretation of the header byte
        i += 1;
        if n >= 0 {
            // literal: n+1 bytes follow
            let count = (n as usize) + 1;
            let end = i.checked_add(count).ok_or_else(|| Error::Decode("packbits overflow".into()))?;
            if end > input.len() {
                return Err(Error::Decode("packbits truncated literal run".into()));
            }
            if out.len() + count > cap {
                return Err(Error::Decode("packbits output overflow".into()));
            }
            out.extend_from_slice(&input[i..end]);
            i = end;
        } else if n != -128 {
            // repeat: -n+1 copies of the next byte
            let count = (-n as usize) + 1;
            if i >= input.len() {
                return Err(Error::Decode("packbits truncated repeat run".into()));
            }
            if out.len() + count > cap {
                return Err(Error::Decode("packbits output overflow".into()));
            }
            let b = input[i];
            i += 1;
            for _ in 0..count {
                out.push(b);
            }
        }
        // n == -128 is a no-op
    }
    if out.len() != out_len {
        return Err(Error::Decode(format!(
            "packbits short output: {} != {out_len}",
            out.len()
        )));
    }
    Ok((out, i))
}

/// Decode PackBits with an absolute decoded-size cap. `out_len` is the
/// expected decoded size (TIFF rows give this exactly); decoding stops at
/// `out_len` bytes or end of input. `max_decoded` bounds the output size
/// regardless of `out_len`.
pub fn packbits_decode_capped(input: &[u8], out_len: usize, max_decoded: usize) -> Result<Vec<u8>> {
    Ok(decode_core(input, out_len, max_decoded)?.0)
}

/// Decode PackBits with the default absolute cap (256 MB).
pub fn packbits_decode(input: &[u8], out_len: usize) -> Result<Vec<u8>> {
    packbits_decode_capped(input, out_len, MAX_DECODE_BYTES)
}

/// Single-pass incremental PackBits decode: decodes `input` until exactly
/// `out_len` bytes are produced (or input ends), returning the decoded
/// bytes and how many input bytes were consumed. O(n) — no rescanning.
pub fn packbits_decode_prefix(input: &[u8], out_len: usize) -> Result<(Vec<u8>, usize)> {
    decode_core(input, out_len, MAX_DECODE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_mixed() {
        let mut data = Vec::new();
        data.extend(std::iter::repeat_n(0xAA, 200)); // long run
        data.extend_from_slice(&[1, 2, 3, 4, 5]); // literal
        data.extend(std::iter::repeat_n(7, 2)); // min run
        data.extend_from_slice(&[9; 128]); // max run
        data.extend_from_slice(&[42]); // single
        let enc = packbits_encode(&data);
        let dec = packbits_decode(&enc, data.len()).unwrap();
        assert_eq!(dec, data);
    }

    #[test]
    fn roundtrip_empty_and_boundaries() {
        assert_eq!(packbits_encode(&[]), Vec::<u8>::new());
        assert_eq!(packbits_decode(&[], 0).unwrap(), Vec::<u8>::new());
        for n in [1usize, 2, 127, 128, 129, 255, 256, 300] {
            let data: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
            assert_eq!(packbits_decode(&packbits_encode(&data), n).unwrap(), data, "n={n}");
            let rep = vec![5u8; n];
            assert_eq!(packbits_decode(&packbits_encode(&rep), n).unwrap(), rep, "rep n={n}");
        }
    }

    #[test]
    fn decode_rejects_truncation_and_overflow() {
        assert!(packbits_decode(&[5, 1, 2], 10).is_err()); // literal truncated
        assert!(packbits_decode(&[200], 10).is_err()); // repeat truncated
        assert!(packbits_decode(&[1, 9, 9], 1).is_err()); // literal exceeds out_len
        assert!(packbits_decode(&[0, 1], 5).is_err()); // short output
        let r = std::panic::catch_unwind(|| packbits_decode(&[0xff; 1000], usize::MAX));
        assert!(r.is_ok(), "no panic on hostile input");
    }

    #[test]
    fn absolute_cap_rejects_oversized_expansion() {
        // one repeat run expands to 128 bytes; cap of 10 must reject
        let enc = [0x81u8, 0xAA]; // header 0x81 = -127 -> 128 copies
        assert!(packbits_decode_capped(&enc, 128, 10).is_err(), "cap independent of out_len");
        assert_eq!(packbits_decode_capped(&enc, 128, 256).unwrap(), vec![0xAA; 128]);
        // prefix decode reports consumed bytes in one pass
        let (data, used) = packbits_decode_prefix(&[0x81, 0xAA, 0x00, 0x42], 128).unwrap();
        assert_eq!(data, vec![0xAA; 128]);
        assert_eq!(used, 2, "stops at frame end");
    }
}

/// Decode all of `input` (no expected length) up to the absolute cap.
/// Used for Mutoh_PM bands where only the compressed byte count is known.
pub fn packbits_decode_auto(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len().min(1 << 20));
    let mut i = 0usize;
    while i < input.len() {
        if out.len() >= MAX_DECODE_BYTES {
            return Err(Error::Decode("packbits auto cap exceeded".into()));
        }
        let n = input[i] as i8;
        i += 1;
        if n >= 0 {
            let count = (n as usize) + 1;
            let end = i.checked_add(count).ok_or_else(|| Error::Decode("packbits overflow".into()))?;
            if end > input.len() {
                return Err(Error::Decode("packbits truncated literal".into()));
            }
            if out.len() + count > MAX_DECODE_BYTES {
                return Err(Error::Decode("packbits output overflow".into()));
            }
            out.extend_from_slice(&input[i..end]);
            i = end;
        } else if n != -128 {
            let count = (-n as usize) + 1;
            if i >= input.len() {
                return Err(Error::Decode("packbits truncated repeat".into()));
            }
            if out.len() + count > MAX_DECODE_BYTES {
                return Err(Error::Decode("packbits output overflow".into()));
            }
            let b = input[i];
            i += 1;
            out.extend(std::iter::repeat_n(b, count));
        }
    }
    Ok(out)
}
