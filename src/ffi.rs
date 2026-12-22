// SPDX-License-Identifier: LGPL-3.0-or-later
//! Minimal C-ABI linked directly into the libfprint TOD adapter.
use crate::{codec, hardware, security};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, c_char},
    slice,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const MAX_PRINT: usize = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Print {
    version: u32,
    background: Vec<u16>,
    calibration: Vec<u8>,
    gallery: Vec<u8>,
}

/// Validates root privileges, account state and optionally loads the background.
///
/// # Safety
/// `user` must be a valid NUL-terminated C string; if non-null, `bg_out` must
/// point to writable space for 5120 `u16` pixels.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gxfp_prepare(user: *const c_char, bg_out: *mut u16) -> i32 {
    if user.is_null() {
        return -1;
    }
    // SAFETY: non-null caller-supplied NUL-terminated C string.
    let Ok(name) = unsafe { CStr::from_ptr(user) }.to_str() else {
        return -1;
    };
    let ok = (|| -> anyhow::Result<()> {
        security::root()?;
        security::verify_account(name, &security::config()?)?;
        if !bg_out.is_null() {
            // SAFETY: caller provides writable space for 5120 u16 pixels.
            unsafe { slice::from_raw_parts_mut(bg_out, codec::PIXELS) }
                .copy_from_slice(&security::background()?);
        }
        Ok(())
    })();
    if let Err(e) = ok {
        eprintln!("gxfp51b7: prepare failed: {e:#}");
        return -1;
    }
    0
}

/// Acquires one decoded frame matching `mode`: `1` waits for finger contact,
/// `0` waits for complete lift, `-1` captures once and requires clear sensor.
/// Returns `0` on success, `-2` on cancel, `-3` on timeout, `-1` on error.
///
/// # Safety
/// `bg` must point to 5120 `u16` pixels; `out` (if non-null) to writable space
/// for 5120 `u16` pixels; `cancel` (if non-null) must remain valid during call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gxfp_acquire(
    bg: *const u16,
    mode: i32,
    timeout_secs: u32,
    cancel: *const AtomicBool,
    out: *mut u16,
) -> i32 {
    if bg.is_null() {
        return -1;
    }
    // SAFETY: caller keeps background slice and optional cancel flag alive.
    let (bg, flag) = unsafe { (slice::from_raw_parts(bg, codec::PIXELS), cancel.as_ref()) };
    let deadline = Instant::now() + Duration::from_secs(u64::from(timeout_secs));
    let private = security::private_dir();
    while Instant::now() < deadline {
        let res = hardware::capture(&private, flag).and_then(|s| codec::decode_image(&s));
        let px = match res {
            Ok(px) => match codec::validate_pixels(&px) {
                Ok(()) => px,
                Err(e) => {
                    eprintln!("gxfp51b7: invalid frame: {e:#}");
                    return -1;
                }
            },
            Err(_) if flag.is_some_and(|f| f.load(Ordering::Relaxed)) => return -2,
            Err(e) => {
                eprintln!("gxfp51b7: capture failed: {e:#}");
                return -1;
            }
        };
        let Ok((drop, contrast)) = codec::quality(&px, bg) else {
            return -1;
        };
        let matched = if mode > 0 {
            drop >= 900.0 && contrast >= 40.0
        } else {
            drop < 300.0 && contrast < 20.0
        };
        if matched {
            if !out.is_null() {
                // SAFETY: caller provides writable buffer of 5120 u16 pixels.
                unsafe { slice::from_raw_parts_mut(out, codec::PIXELS) }.copy_from_slice(&px);
            }
            return 0;
        }
        if mode < 0 {
            return -1;
        }
    }
    -3
}

/// Encodes a v1 JSON print payload compatible with existing fprintd prints.
///
/// # Safety
/// Input and output slices must remain valid for the specified lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gxfp_print_encode(
    bg: *const u16,
    cal: *const u8,
    cal_len: usize,
    gal: *const u8,
    gal_len: usize,
    out: *mut u8,
    cap: usize,
) -> usize {
    if bg.is_null()
        || cal.is_null()
        || gal.is_null()
        || out.is_null()
        || cal_len == 0
        || gal_len == 0
    {
        return 0;
    }
    // SAFETY: caller guarantees valid slices for the given lengths.
    let (bg, cal, gal) = unsafe {
        (
            slice::from_raw_parts(bg, codec::PIXELS),
            slice::from_raw_parts(cal, cal_len),
            slice::from_raw_parts(gal, gal_len),
        )
    };
    if codec::validate_pixels(bg).is_err() {
        return 0;
    }
    let Ok(bytes) = serde_json::to_vec(&Print {
        version: 1,
        background: bg.to_vec(),
        calibration: cal.to_vec(),
        gallery: gal.to_vec(),
    }) else {
        return 0;
    };
    if bytes.is_empty() || bytes.len() > cap || bytes.len() > MAX_PRINT {
        return 0;
    }
    // SAFETY: `bytes.len() <= cap` and `out` is writable for `cap` bytes.
    unsafe { slice::from_raw_parts_mut(out, bytes.len()) }.copy_from_slice(&bytes);
    bytes.len()
}

/// Decodes a v1 JSON print payload compatible with existing fprintd prints.
///
/// # Safety
/// All pointers must be valid for their declared capacities.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gxfp_print_decode(
    data: *const u8,
    len: usize,
    bg_out: *mut u16,
    cal_out: *mut u8,
    cal_len: *mut usize,
    gal_out: *mut u8,
    gal_len: *mut usize,
) -> i32 {
    if data.is_null()
        || len == 0
        || len > MAX_PRINT
        || bg_out.is_null()
        || cal_out.is_null()
        || cal_len.is_null()
        || gal_out.is_null()
        || gal_len.is_null()
    {
        return -1;
    }
    // SAFETY: caller supplies `data` of `len` bytes and valid length pointers.
    let raw = unsafe { slice::from_raw_parts(data, len) };
    let Ok(p) = serde_json::from_slice::<Print>(raw) else {
        return -1;
    };
    // SAFETY: non-null capacity pointers checked above.
    let (cal_cap, gal_cap) = unsafe { (*cal_len, *gal_len) };
    if p.version != 1
        || codec::validate_pixels(&p.background).is_err()
        || p.calibration.is_empty()
        || p.gallery.is_empty()
        || p.calibration.len() > cal_cap
        || p.gallery.len() > gal_cap
    {
        return -1;
    }
    // SAFETY: slice lengths validated against caller buffer capacities above.
    unsafe {
        slice::from_raw_parts_mut(bg_out, codec::PIXELS).copy_from_slice(&p.background);
        slice::from_raw_parts_mut(cal_out, p.calibration.len()).copy_from_slice(&p.calibration);
        slice::from_raw_parts_mut(gal_out, p.gallery.len()).copy_from_slice(&p.gallery);
        *cal_len = p.calibration.len();
        *gal_len = p.gallery.len();
    }
    0
}
