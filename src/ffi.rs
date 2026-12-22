// SPDX-License-Identifier: LGPL-3.0-or-later
//! Minimal C-ABI linked directly into the libfprint TOD adapter.
use crate::{codec, hardware, security};
use nix::unistd::Uid;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    slice,
    sync::atomic::{AtomicBool, AtomicPtr, Ordering},
    time::{Duration, Instant},
};

const MAX_PRINT: usize = 2 * 1024 * 1024;
const LOG_DEBUG: i32 = 0;
const LOG_WARN: i32 = 1;

/// C logging callback invoked by the Rust FFI layer (`level`: 0=debug, 1=warn).
pub type LogCallback = unsafe extern "C" fn(level: i32, msg: *const c_char);

static LOGGER: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Registers an optional C logging callback (e.g., libfprint `fp_dbg`/`fp_warn`).
///
/// # Safety
/// `cb` must remain a valid function pointer for the lifetime of the library or
/// until replaced/cleared with `None`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gxfp_set_logger(cb: Option<LogCallback>) {
    let ptr = cb.map_or(std::ptr::null_mut(), |f| f as *mut c_void);
    LOGGER.store(ptr, Ordering::Release);
}

fn log_msg(level: i32, msg: &str) {
    let ptr = LOGGER.load(Ordering::Acquire);
    if !ptr.is_null() {
        let clean = msg.replace('\0', " ");
        if let Ok(cstr) = CString::new(clean) {
            // SAFETY: `ptr` was stored from a valid `LogCallback` in `gxfp_set_logger`.
            let cb: LogCallback = unsafe { std::mem::transmute(ptr) };
            // SAFETY: `cstr` is a valid NUL-terminated C string for the duration of the call.
            unsafe { cb(level, cstr.as_ptr()) };
            return;
        }
    }
    if level > LOG_DEBUG {
        eprintln!("gxfp51b7: {msg}");
    }
}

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
        log_msg(LOG_WARN, &format!("prepare failed: {e:#}"));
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
    let mut active_bg = bg.to_vec();
    while Instant::now() < deadline {
        let res = hardware::capture(&private, flag).and_then(|s| codec::decode_image(&s));
        let px = match res {
            Ok(px) => match codec::validate_pixels(&px) {
                Ok(()) => px,
                Err(e) => {
                    log_msg(LOG_WARN, &format!("invalid frame: {e:#}"));
                    return -1;
                }
            },
            Err(_) if flag.is_some_and(|f| f.load(Ordering::Relaxed)) => return -2,
            Err(e) => {
                log_msg(LOG_WARN, &format!("capture failed: {e:#}"));
                return -1;
            }
        };
        let Ok((drop, contrast)) = codec::quality(&px, &active_bg) else {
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
        if mode > 0 {
            let _ = codec::adapt_background(&mut active_bg, bg, &px);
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
        log_msg(
            LOG_WARN,
            &format!(
                "print encode overflow: bytes={} cap={} max={MAX_PRINT} (cal={cal_len}, gal={gal_len})",
                bytes.len(),
                cap
            ),
        );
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

fn resolve_study_dir(override_dir: *const c_char, create: bool) -> anyhow::Result<PathBuf> {
    if !override_dir.is_null() {
        anyhow::ensure!(
            !Uid::effective().is_root(),
            "Custom study directory disallowed for root"
        );
        // SAFETY: caller supplied valid NUL-terminated C string.
        let s = unsafe { CStr::from_ptr(override_dir) }.to_str()?;
        let p = PathBuf::from(s);
        if create {
            fs::create_dir_all(&p)?;
        }
        return Ok(p);
    }
    security::root()?;
    let state = Path::new(security::STATE);
    security::trusted(state)?;
    let dir = PathBuf::from(security::STUDIED_DIR);
    if !dir.exists() {
        if !create {
            return Ok(dir);
        }
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    security::trusted(&dir)?;
    Ok(dir)
}

fn study_key(base_data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(base_data);
    format!("{:x}.bin", h.finalize())
}

/// Loads an adaptively updated (`templateStudy`) print sidecar keyed by SHA-256
/// of the immutable base print stored by `fprintd`. Returns 0 if no sidecar exists.
///
/// # Safety
/// `base_data` must be valid for `base_len` bytes, `out` writable for `cap` bytes,
/// and `study_dir` must be null or a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gxfp_study_load(
    base_data: *const u8,
    base_len: usize,
    out: *mut u8,
    cap: usize,
    study_dir: *const c_char,
) -> usize {
    if base_data.is_null() || base_len == 0 || base_len > MAX_PRINT || out.is_null() || cap == 0 {
        return 0;
    }
    // SAFETY: caller guarantees `base_data` is readable for `base_len` bytes.
    let base = unsafe { slice::from_raw_parts(base_data, base_len) };
    let Ok(dir) = resolve_study_dir(study_dir, false) else {
        return 0;
    };
    let path = dir.join(study_key(base));
    if !path.is_file() {
        return 0;
    }
    let data = if study_dir.is_null() {
        let Ok(mut f) = security::open_private(&path) else {
            return 0;
        };
        let mut buf = Vec::new();
        if std::io::Read::read_to_end(&mut f, &mut buf).is_err() {
            return 0;
        }
        buf
    } else {
        let Ok(buf) = fs::read(&path) else {
            return 0;
        };
        buf
    };
    if data.is_empty() || data.len() > cap || data.len() > MAX_PRINT {
        return 0;
    }
    // SAFETY: `data.len() <= cap` and `out` is writable for `cap` bytes.
    unsafe { slice::from_raw_parts_mut(out, data.len()) }.copy_from_slice(&data);
    data.len()
}

/// Atomically persists an adaptively updated (`templateStudy`) print sidecar
/// keyed by SHA-256 of the base print. Returns 0 on success, -1 on error.
///
/// # Safety
/// `base_data` and `updated_data` must be readable for their lengths, and
/// `study_dir` must be null or a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gxfp_study_save(
    base_data: *const u8,
    base_len: usize,
    updated_data: *const u8,
    updated_len: usize,
    study_dir: *const c_char,
) -> i32 {
    if base_data.is_null()
        || base_len == 0
        || base_len > MAX_PRINT
        || updated_data.is_null()
        || updated_len == 0
        || updated_len > MAX_PRINT
    {
        return -1;
    }
    // SAFETY: caller guarantees valid slices for the given lengths.
    let (base, updated) = unsafe {
        (
            slice::from_raw_parts(base_data, base_len),
            slice::from_raw_parts(updated_data, updated_len),
        )
    };
    let Ok(p) = serde_json::from_slice::<Print>(updated) else {
        return -1;
    };
    if p.version != 1
        || codec::validate_pixels(&p.background).is_err()
        || p.calibration.is_empty()
        || p.gallery.is_empty()
    {
        return -1;
    }
    let save_res = (|| -> anyhow::Result<()> {
        let dir = resolve_study_dir(study_dir, true)?;
        let dst = dir.join(study_key(base));
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        tmp.write_all(updated)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&dst)?;
        Ok(())
    })();
    if let Err(e) = save_res {
        log_msg(LOG_WARN, &format!("templateStudy save failed: {e:#}"));
        return -1;
    }
    0
}
