// SPDX-License-Identifier: LGPL-3.0-or-later
use anyhow::{Result, ensure};

pub const WIDTH: usize = 80;
pub const HEIGHT: usize = 64;
pub const PIXELS: usize = WIDTH * HEIGHT;

pub fn validate_pixels(pixels: &[u16]) -> Result<()> {
    ensure!(
        pixels.len() == PIXELS && pixels.iter().all(|&v| v <= 4095),
        "Invalid 12-bit frame"
    );
    Ok(())
}

pub fn decode_image(source: &[u8]) -> Result<Vec<u16>> {
    let packed;
    let src = if source.len() == 10560 {
        let cols = source.as_chunks::<132>().0;
        ensure!(
            cols.iter().all(|c| c[96..].iter().all(|&x| x == 0)),
            "Nonzero image padding"
        );
        packed = cols
            .iter()
            .flat_map(|c| c[..96].iter().copied())
            .collect::<Vec<_>>();
        &packed[..]
    } else {
        ensure!(source.len() == 7680, "Unexpected image length");
        source
    };
    let mut pixels = vec![0; PIXELS];
    for (i, &[a, b, c, d, e, f]) in src.as_chunks::<6>().0.iter().enumerate() {
        let vals = [
            u16::from(a & 15) * 256 + u16::from(b),
            u16::from(d) * 16 + u16::from(a >> 4),
            u16::from(c) + u16::from(f & 15) * 256,
            u16::from(e) * 16 + u16::from(f >> 4),
        ];
        for (j, v) in vals.into_iter().enumerate() {
            let k = i * 4 + j;
            pixels[(k & 63) * WIDTH + (k >> 6)] = v;
        }
    }
    Ok(pixels)
}

pub fn quality(pixels: &[u16], background: &[u16]) -> Result<(f64, f64)> {
    ensure!(
        pixels.len() == PIXELS && background.len() == PIXELS,
        "Expected 80x64 pixels"
    );
    let mut d: Vec<f64> = background
        .iter()
        .zip(pixels)
        .map(|(&b, &p)| f64::from(b) - f64::from(p))
        .collect();
    let drop = d.iter().sum::<f64>() / PIXELS as f64;
    let mut row_buf = [0.0f64; WIDTH];
    for row in d.as_chunks_mut::<WIDTH>().0 {
        row_buf.copy_from_slice(row);
        let med = *row_buf.select_nth_unstable_by(WIDTH / 2, f64::total_cmp).1;
        row.iter_mut().for_each(|v| *v -= med);
    }
    let mut col_buf = [0.0f64; HEIGHT];
    for x in 0..WIDTH {
        for y in 0..HEIGHT {
            col_buf[y] = d[y * WIDTH + x];
        }
        let med = *col_buf.select_nth_unstable_by(HEIGHT / 2, f64::total_cmp).1;
        for y in 0..HEIGHT {
            d[y * WIDTH + x] -= med;
        }
    }
    let mean = d.iter().sum::<f64>() / PIXELS as f64;
    let contrast = (d.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / PIXELS as f64).sqrt();
    Ok((drop, contrast))
}

/// Smoothly adapts `active_bg` toward a verified finger-free frame using an EMA
/// bounded to +/-250 counts around `factory_bg` to absorb thermal/oil drift
/// without allowing baseline poisoning.
pub fn adapt_background(active_bg: &mut [u16], factory_bg: &[u16], empty_frame: &[u16]) -> bool {
    if active_bg.len() != PIXELS || factory_bg.len() != PIXELS || empty_frame.len() != PIXELS {
        return false;
    }
    let Ok((drop, contrast)) = quality(empty_frame, active_bg) else {
        return false;
    };
    if drop.abs() >= 200.0 || contrast >= 15.0 {
        return false;
    }
    for i in 0..PIXELS {
        let cur = i32::from(active_bg[i]);
        let frm = i32::from(empty_frame[i]);
        let base = i32::from(factory_bg[i]);
        let blended = cur + (frm - cur) / 4;
        let lo = (base - 250).max(0);
        let hi = (base + 250).min(4095);
        active_bg[i] = blended.clamp(lo, hi) as u16;
    }
    true
}

fn csum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |s, &v| s.wrapping_add(v))
}

fn frame(tag: u8, body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.push(tag);
    out.extend(u16::try_from(body.len())?.to_le_bytes());
    out.push(csum(&out));
    out.extend_from_slice(body);
    Ok(out)
}

pub fn encode_cmd(command: u8, payload: &[u8]) -> Result<Vec<u8>> {
    let mut body = vec![command];
    body.extend(u16::try_from(payload.len() + 1)?.to_le_bytes());
    body.extend_from_slice(payload);
    body.push(0xaa_u8.wrapping_sub(csum(&body)));
    frame(0xa0, &body)
}

pub fn encode_tls(record: &[u8]) -> Result<Vec<u8>> {
    frame(0xb0, record)
}

pub fn frame_header(hdr: &[u8; 4], max_total: usize) -> Option<(u8, usize)> {
    if !matches!(hdr[0], 0xa0 | 0xb0) || csum(&hdr[..3]) != hdr[3] {
        return None;
    }
    let body_len = usize::from(u16::from_le_bytes([hdr[1], hdr[2]]));
    let min_body = if hdr[0] == 0xa0 { 4 } else { 5 };
    let total = 4 + body_len;
    (body_len >= min_body && total <= max_total).then_some((hdr[0], total))
}

pub fn decode_cmd(raw: &[u8]) -> Option<(u8, &[u8])> {
    if raw.len() < 8 || raw[0] != 0xa0 || csum(&raw[..3]) != raw[3] {
        return None;
    }
    let n = usize::from(u16::from_le_bytes([raw[1], raw[2]])) + 4;
    let raw = raw.get(..n).filter(|r| r.len() >= 8)?;
    (usize::from(u16::from_le_bytes([raw[5], raw[6]])) + 7 == n && csum(&raw[4..]) == 0xaa)
        .then(|| (raw[4], &raw[7..n - 1]))
}

pub fn tls_record(raw: &[u8]) -> Option<&[u8]> {
    if raw.len() < 4 || raw[0] != 0xb0 || csum(&raw[..3]) != raw[3] {
        return None;
    }
    let n = usize::from(u16::from_le_bytes([raw[1], raw[2]]));
    (5..=raw.len() - 4).contains(&n).then(|| &raw[4..4 + n])
}

pub fn rpc_header(raw: &[u8; 12]) -> Result<(u32, u32)> {
    ensure!(
        u32::from_le_bytes(raw[..4].try_into()?) == 0x43505247,
        "Invalid guest RPC magic"
    );
    Ok((
        u32::from_le_bytes(raw[4..8].try_into()?),
        u32::from_le_bytes(raw[8..].try_into()?),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_and_quality_checks() {
        let mut raw = vec![0; 10560];
        raw[132..138].copy_from_slice(&[0x3a, 0xbc, 0x56, 0x12, 0x78, 0x94]);
        let p = decode_image(&raw).unwrap();
        assert_eq!([p[1], p[81], p[161], p[241]], [0xabc, 0x123, 0x456, 0x789]);
        let compact: Vec<u8> = raw
            .as_chunks::<132>()
            .0
            .iter()
            .flat_map(|c| &c[..96])
            .copied()
            .collect();
        assert_eq!(decode_image(&compact).unwrap(), p);
        raw[96] = 1;
        assert!(decode_image(&raw).is_err());
        for n in [0, 7679, 8000, 10559] {
            assert!(decode_image(&vec![0; n]).is_err());
        }
        let flat = vec![2000; PIXELS];
        assert_eq!(quality(&flat, &flat).unwrap(), (0.0, 0.0));
        assert!(quality(&[0], &flat).is_err());
        // Checkerboard delta (+100 / -100) has zero upper-medians and exact std = 100.
        let mut px = vec![2000; PIXELS];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                px[y * WIDTH + x] = if (x + y) % 2 == 0 { 1900 } else { 2100 };
            }
        }
        let (drop, contrast) = quality(&px, &flat).unwrap();
        assert!((drop - 0.0).abs() < 1e-10 && (contrast - 100.0).abs() < 1e-10);
        // Drift adaptation converges on clean empty frame and clamps around factory baseline.
        let mut active = flat.clone();
        let drifted = vec![2080; PIXELS];
        assert!(adapt_background(&mut active, &flat, &drifted));
        assert_eq!(active[0], 2020);
        // Finger-like drop or ridge contrast must be rejected.
        assert!(!adapt_background(&mut active, &flat, &px));
        assert!(!adapt_background(&mut active, &flat, &vec![1200; PIXELS]));
        // Repeated small upward drift never exceeds factory + 250.
        for _ in 0..40 {
            let next = vec![(active[0] + 100).min(4095); PIXELS];
            let _ = adapt_background(&mut active, &flat, &next);
        }
        assert!(active[0] <= 2250);
    }

    #[test]
    fn protocol_vectors_and_corruption() {
        assert_eq!(
            encode_cmd(0x90, &[]).unwrap(),
            [0xa0, 4, 0, 0xa4, 0x90, 1, 0, 0x19]
        );
        assert_eq!(
            encode_cmd(0xa8, &[0x70, 0xdc]).unwrap(),
            [0xa0, 6, 0, 0xa6, 0xa8, 3, 0, 0x70, 0xdc, 0xb3]
        );
        let fw = b"\xa0\x17\x00\xb7\xa8\x14\x00GF_9ELIBE_EC_19024\x00\x22";
        assert_eq!(decode_cmd(fw), Some((0xa8, &b"GF_9ELIBE_EC_19024\0"[..])));
        let raw = [0xa0, 6, 0, 0xa6, 0x90, 3, 0, 0xe0, 0xe1, 0x56];
        assert_eq!(decode_cmd(&raw), Some((0x90, &[0xe0, 0xe1][..])));
        for i in 0..raw.len() {
            let mut r = raw;
            r[i] ^= 1;
            assert_eq!(decode_cmd(&r), None);
            assert_eq!(decode_cmd(&raw[..i]), None);
        }
        assert!(encode_cmd(1, &vec![0; 65535]).is_err());
        assert!(rpc_header(&[0; 12]).is_err());
        assert!(tls_record(&[0xb0, 255, 255, 0xae]).is_none());
        let tls = encode_tls(&[22, 3, 3, 0, 1, 0]).unwrap();
        assert_eq!(tls_record(&tls), Some(&[22, 3, 3, 0, 1, 0][..]));
        assert_eq!(
            frame_header(&tls[..4].try_into().unwrap(), 64),
            Some((0xb0, 10))
        );
        assert_eq!(
            frame_header(&raw[..4].try_into().unwrap(), 64),
            Some((0xa0, 10))
        );
        assert_eq!(frame_header(&[0xb0, 255, 255, 0xae], 0x7000), None);
        assert_eq!(frame_header(&[0x00, 0, 0, 0], 0x7000), None);
    }
}
