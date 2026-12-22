// SPDX-License-Identifier: LGPL-3.0-or-later
use crate::codec;
use anyhow::{Result, ensure};
use nix::{
    sys::resource::{Resource, setrlimit},
    unistd::{Uid, User},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const ROOT: &str = "/usr/local/lib/gxfp51b7";
pub const BIN_LINK: &str = "/usr/local/bin/gxfp51b7";
pub const ADAPTER: &str = "/usr/lib/libfprint-2/tod-1/libfprint-gxfp51b7.so";
pub const STATE: &str = "/var/lib/gxfp51b7";
pub const STUDIED_DIR: &str = "/var/lib/gxfp51b7/studied";
pub const SHARE: &str = "/usr/local/share/gxfp51b7-guest";
pub const DISK: &str = "/var/lib/gxfp51b7-vm";
pub const LAUNCH_TOKEN: &str = "/var/lib/gxfp51b7-vm/wbdi-launch.token";
pub const RPC_SOCK: &str = "/run/gxfp51b7-vm/rpc.sock";
pub const SLEEP_HOOK: &str = "/usr/lib/systemd/system-sleep/gxfp51b7";
pub const UNIFIED_DEV: &str = "/dev/gxfp51b7";
pub const LEGACY_BIOS_DEV: &str = "/dev/goodix_bios_sealed";
pub const UDEV_RULE: &str = "/etc/udev/rules.d/90-gxfp51b7.rules";

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub enabled: bool,
    pub user: String,
    pub uid: u32,
}

pub fn root() -> Result<()> {
    ensure!(Uid::effective().is_root(), "Requires root");
    setrlimit(Resource::RLIMIT_CORE, 0, 0)?;
    Ok(())
}

pub fn check_platform() -> Result<()> {
    ensure!(
        fs::read_to_string("/sys/class/dmi/id/sys_vendor")?.trim() == "HUAWEI"
            && fs::read_to_string("/sys/class/dmi/id/product_name")?.trim() == "MACHC-WAX9"
            && Path::new("/sys/bus/acpi/devices/GXFP51B7:00").exists(),
        "Expected HUAWEI MACHC-WAX9 with GXFP51B7"
    );
    Ok(())
}

pub fn trusted(path: &Path) -> Result<()> {
    for c in path.ancestors() {
        let m = fs::symlink_metadata(c)?;
        ensure!(
            m.uid() == 0 && m.mode() & 0o022 == 0 && !m.file_type().is_symlink(),
            "Unsafe path: {}",
            c.display()
        );
    }
    Ok(())
}

pub fn trusted_vm_socket(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Missing socket parent"))?;
    let grand = parent
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Missing socket root"))?;
    trusted(grand)?;
    let vm_uid = User::from_name("gxfpvm")?.map(|u| u.uid.as_raw());
    let allowed = |uid: u32| uid == 0 || vm_uid == Some(uid);
    let pm = fs::symlink_metadata(parent)?;
    ensure!(
        pm.is_dir() && !pm.file_type().is_symlink() && allowed(pm.uid()) && pm.mode() & 0o027 == 0,
        "Unsafe VM socket directory: {}",
        parent.display()
    );
    let sm = fs::symlink_metadata(path)?;
    ensure!(
        sm.file_type().is_socket() && allowed(sm.uid()) && sm.mode() & 0o077 == 0,
        "Unsafe VM RPC socket: {}",
        path.display()
    );
    Ok(())
}

pub fn trusted_char_dev(path: &Path) -> Result<()> {
    let m = fs::symlink_metadata(path)?;
    ensure!(
        !m.file_type().is_symlink()
            && m.file_type().is_char_device()
            && m.uid() == 0
            && m.mode() & 0o077 == 0,
        "Unsafe device node: {}",
        path.display()
    );
    Ok(())
}

pub fn open_private(path: &Path) -> Result<File> {
    trusted(path)?;
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(
        m.uid() == 0 && m.mode() & 0o022 == 0 && m.is_file(),
        "Unsafe file"
    );
    Ok(f)
}

pub fn config() -> Result<Config> {
    Ok(serde_json::from_reader(open_private(
        &Path::new(STATE).join("config.json"),
    )?)?)
}

pub fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user != "root"
        && user.bytes().enumerate().all(|(i, b)| {
            b.is_ascii_lowercase()
                || b == b'_'
                || (i > 0
                    && (b.is_ascii_digit() || b == b'-' || (b == b'$' && i + 1 == user.len())))
        })
}

pub fn account(user: &str) -> Result<User> {
    ensure!(valid_user(user), "Invalid local account name");
    let u = User::from_name(user)?.ok_or_else(|| anyhow::anyhow!("Unknown local user"))?;
    ensure!(!u.uid.is_root(), "Expected regular local account");
    Ok(u)
}

pub fn verify_account(user: &str, c: &Config) -> Result<()> {
    let acc = account(user)?;
    ensure!(
        c.enabled && acc.name == c.user && acc.uid.as_raw() == c.uid,
        "Inactive enrollment"
    );
    let shadow = fs::read_to_string("/etc/shadow")?;
    let pw = shadow
        .lines()
        .find_map(|l| {
            let mut p = l.split(':');
            (p.next() == Some(user)).then(|| p.next()).flatten()
        })
        .ok_or_else(|| anyhow::anyhow!("Missing shadow entry"))?;
    ensure!(
        !pw.is_empty() && !pw.starts_with(['!', '*']),
        "Account password is locked"
    );
    Ok(())
}

pub fn private_dir() -> PathBuf {
    let p = Path::new(ROOT).join("guest-private");
    if p.is_dir() {
        p
    } else {
        Path::new(ROOT).join("work/research/sgx-vm")
    }
}

pub fn background_path() -> PathBuf {
    Path::new(STATE).join("background.json")
}

pub fn background() -> Result<Vec<u16>> {
    let px: Vec<u16> = serde_json::from_reader(open_private(&background_path())?.take(128 * 1024))?;
    codec::validate_pixels(&px)?;
    Ok(px)
}

pub fn sha256_update(hash: &mut Sha256, file: &mut File) -> Result<()> {
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        hash.update(&buf[..n]);
    }
}

pub fn sha256_path(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    sha256_update(&mut hash, &mut File::open(path)?)?;
    Ok(format!("{:x}", hash.finalize()))
}
