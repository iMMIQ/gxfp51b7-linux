// SPDX-License-Identifier: LGPL-3.0-or-later
use anyhow::{Result, bail, ensure};
use gxfp::{
    codec, hardware,
    security::{self, ADAPTER, Config, DISK, ROOT, SHARE, STATE},
};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};
use wait_timeout::ChildExt;

const BEGIN: &str = "# BEGIN GXFP51B7 fingerprint login\n";
const END: &str = "# END GXFP51B7 fingerprint login\n";
const ASSETS: [&str; 6] = [
    "le.signed.sgxs",
    "le.production.sigstruct",
    "WBDI_Enclave.signed.sgxs",
    "WBDI_Enclave.signed.sigstruct",
    "white_list_cert.bin",
    "chicago-default-config.bin",
];

fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Missing parent"))?;
    security::trusted(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn save(name: &str, value: &impl serde::Serialize) -> Result<()> {
    let mut data = serde_json::to_vec_pretty(value)?;
    data.push(b'\n');
    atomic_write(&Path::new(STATE).join(name), &data, 0o600)
}

fn run_ok(bin: &str, args: &[&str], msg: &str) -> Result<()> {
    ensure!(Command::new(bin).args(args).status()?.success(), "{msg}");
    Ok(())
}

fn installed() -> Result<()> {
    security::root()?;
    let exe = std::env::current_exe()?;
    ensure!(
        exe == Path::new(ROOT).join("gxfp51b7"),
        "Use installed root command"
    );
    security::trusted(&exe)?;
    security::trusted(Path::new(STATE))
}

fn active() -> Result<()> {
    run_ok(
        "/usr/bin/systemctl",
        &["is-active", "--quiet", "gxfp51b7-vm.service"],
        "Start runtime first",
    )
}

fn prompt(msg: &str) -> Result<()> {
    print!("{msg} ");
    io::stdout().flush()?;
    ensure!(io::stdin().read_line(&mut String::new())? > 0, "Cancelled");
    Ok(())
}

fn pam_module() -> Result<PathBuf> {
    let local = Path::new(ROOT).join("pam_fprintd.so");
    let path = if local.exists() {
        local
    } else {
        PathBuf::from("/usr/lib/security/pam_fprintd.so")
    };
    security::trusted(&path)?;
    Ok(path)
}

fn test_service(module: &Path) -> String {
    format!(
        "auth required {} max-tries=1 timeout=20\naccount include system-login\n",
        module.display()
    )
}

fn enable_text(text: &str, user: &str, module: &Path) -> Result<String> {
    ensure!(
        module == Path::new("/usr/lib/security/pam_fprintd.so")
            || module == Path::new(ROOT).join("pam_fprintd.so"),
        "Standard PAM module required"
    );
    ensure!(security::valid_user(user), "Invalid local account");
    ensure!(
        !text.contains(BEGIN) && !text.contains(END),
        "Fingerprint block already present"
    );
    let first = text
        .lines()
        .find(|l| {
            !l.trim_start().starts_with('#')
                && l.split_whitespace()
                    .next()
                    .is_some_and(|t| t.trim_start_matches('-') == "auth")
        })
        .ok_or_else(|| anyhow::anyhow!("Missing auth layout"))?;
    ensure!(
        first
            .split_whitespace()
            .eq(["auth", "include", "system-login"]),
        "Expected Arch system-login layout"
    );
    let block = format!(
        "{BEGIN}auth required pam_shells.so\nauth requisite pam_nologin.so\nauth required pam_env.so\nauth requisite pam_faillock.so preauth\nauth [success=ok default=1] {} max-tries=1 timeout=20\nauth sufficient pam_faillock.so authsucc\n{END}",
        module.display()
    );
    let idx: usize = text
        .lines()
        .take_while(|l| *l != first)
        .map(|l| l.len() + 1)
        .sum();
    Ok(format!("{}{}{}", &text[..idx], block, &text[idx..]))
}

fn disable_text(text: &str) -> Result<String> {
    if !text.contains(BEGIN) && !text.contains(END) {
        return Ok(text.to_owned());
    }
    ensure!(
        text.matches(BEGIN).count() == 1 && text.matches(END).count() == 1,
        "Ambiguous fingerprint block"
    );
    let (start, stop) = (text.find(BEGIN).unwrap(), text.find(END).unwrap());
    ensure!(stop > start, "Invalid block order");
    Ok(format!("{}{}", &text[..start], &text[stop + END.len()..]))
}

fn bounded(cmd: &mut Command, limit: Duration) -> Result<ExitStatus> {
    let mut child = cmd
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    match child.wait_timeout(limit) {
        Ok(Some(st)) => Ok(st),
        other => {
            let _ = killpg(Pid::from_raw(child.id().try_into()?), Signal::SIGKILL);
            let _ = child.kill();
            let _ = child.wait();
            match other {
                Err(e) => Err(e.into()),
                _ => bail!("Helper timed out"),
            }
        }
    }
}

fn fingerprint() -> Result<String> {
    let c = security::config()?;
    let mut svc = String::new();
    security::open_private(Path::new("/etc/pam.d/gxfp51b7-test"))?
        .take(8192)
        .read_to_string(&mut svc)?;
    ensure!(
        svc == test_service(&pam_module()?),
        "PAM test service mismatch"
    );
    let gallery = Path::new("/var/lib/fprint")
        .join(&c.user)
        .join("gxfp51b7/gxfp51b7-ec-chicagohs");
    security::trusted(&gallery)?;
    let mut prints = Vec::new();
    for entry in fs::read_dir(&gallery)? {
        let p = entry?.path();
        let f: u8 = p
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid print"))?
            .parse()?;
        ensure!(
            (1..=10).contains(&f) && p.metadata()?.len() <= 4 * 1024 * 1024,
            "Invalid fprintd print"
        );
        prints.push(p);
    }
    ensure!(
        !prints.is_empty() && prints.len() <= 10,
        "Enroll a fingerprint with fprintd first"
    );
    prints.sort();
    let mut paths = vec![
        Path::new(STATE).join("config.json"),
        security::background_path(),
        Path::new(ROOT).join("gxfp51b7"),
        pam_module()?,
        PathBuf::from(ADAPTER),
        Path::new(ROOT).join("pam_probe"),
        PathBuf::from("/etc/pam.d/gxfp51b7-test"),
    ];
    paths.extend(prints);
    let mut hash = Sha256::new();
    for p in paths {
        let mut f = security::open_private(&p)?;
        hash.update(p.as_os_str().as_encoded_bytes());
        hash.update(f.metadata()?.len().to_le_bytes());
        security::sha256_update(&mut hash, &mut f)?;
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub(crate) fn calibrate(user: &str) -> Result<()> {
    installed()?;
    let user = security::account(user)?;
    ensure!(
        !fs::read_to_string("/etc/pam.d/sddm")?.contains(BEGIN),
        "Calibrate before enabling SDDM"
    );
    active()?;
    prompt("Clear the sensor, then press Enter to capture the background.")?;
    let bg = codec::decode_image(&hardware::capture(&security::private_dir(), None)?)?;
    codec::validate_pixels(&bg)?;
    let mut cfg = Config {
        enabled: false,
        user: user.name,
        uid: user.uid.as_raw(),
    };
    save("config.json", &cfg)?;
    save("background.json", &bg)?;
    let _ = fs::remove_file(Path::new(STATE).join("live-validation.json"));
    cfg.enabled = true;
    save("config.json", &cfg)?;
    println!("Calibration stored privately. Enroll with fprintd-enroll, then run check.");
    Ok(())
}

pub(crate) fn check() -> Result<()> {
    installed()?;
    active()?;
    let c = security::config()?;
    security::verify_account(&c.user, &c)?;
    let _ = fs::remove_file(Path::new(STATE).join("live-validation.json"));
    let initial = fingerprint()?;
    let mut results = Vec::new();
    for (label, expected, want, msg) in [
        ("empty", false, 9, "Remove all fingers"),
        ("same", true, 0, "Place the enrolled index finger"),
        ("middle", false, 11, "Place a different middle finger"),
        ("ring", false, 11, "Place a different ring finger"),
        ("little", false, 11, "Place a different little finger"),
    ] {
        prompt(&format!("{msg}, then press Enter."))?;
        let pam = bounded(
            Command::new(Path::new(ROOT).join("pam_probe"))
                .arg(&c.user)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("LANG", "C.UTF-8"),
            Duration::from_secs(30),
        )?;
        ensure!(
            pam.code() == Some(want),
            "Unexpected PAM result for {label}"
        );
        results.push(json!({"case": label, "accepted": expected}));
    }
    ensure!(
        initial == fingerprint()?,
        "Runtime changed during validation"
    );
    save(
        "live-validation.json",
        &json!({"fingerprint": initial, "results": results}),
    )?;
    println!("Five standard PAM checks passed.");
    Ok(())
}

pub(crate) fn enable() -> Result<()> {
    installed()?;
    active()?;
    let c = security::config()?;
    security::verify_account(&c.user, &c)?;
    let report: Value = serde_json::from_reader(security::open_private(
        &Path::new(STATE).join("live-validation.json"),
    )?)?;
    let expected = json!([
        {"case":"empty","accepted":false},{"case":"same","accepted":true},
        {"case":"middle","accepted":false},{"case":"ring","accepted":false},{"case":"little","accepted":false}
    ]);
    ensure!(
        report["fingerprint"] == fingerprint()? && report["results"] == expected,
        "Fresh check required"
    );
    let path = Path::new("/etc/pam.d/sddm");
    security::trusted(path)?;
    let orig = fs::read_to_string(path)?;
    let updated = enable_text(&orig, &c.user, &pam_module()?)?;
    let bdir = Path::new(STATE).join("backups");
    fs::create_dir_all(&bdir)?;
    fs::set_permissions(&bdir, fs::Permissions::from_mode(0o700))?;
    let bak = bdir.join("sddm-before-fingerprint");
    if !bak.exists() {
        atomic_write(&bak, orig.as_bytes(), 0o600)?;
    }
    atomic_write(path, updated.as_bytes(), 0o644)?;
    println!("SDDM fingerprint branch enabled.");
    Ok(())
}

pub(crate) fn disable() -> Result<()> {
    installed()?;
    let path = Path::new("/etc/pam.d/sddm");
    security::trusted(path)?;
    atomic_write(
        path,
        disable_text(&fs::read_to_string(path)?)?.as_bytes(),
        0o644,
    )?;
    let mut c = security::config()?;
    c.enabled = false;
    save("config.json", &c)?;
    let _ = fs::remove_file(Path::new(STATE).join("live-validation.json"));
    run_ok(
        "/usr/bin/systemctl",
        &["disable", "--now", "gxfp51b7-vm.service"],
        "Stopping runtime failed",
    )?;
    println!("Fingerprint branch removed; VM stopped.");
    Ok(())
}

pub(crate) fn runtime_ready() -> Result<()> {
    security::root()?;
    let private = security::private_dir();
    for name in ["known_hosts", "id_ed25519"] {
        security::trusted(&private.join(name))?;
    }
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        let mut child = hardware::ssh(&private, 1)
            .arg("test -e /dev/isgx && test -x /home/ubuntu/legacy_load && test -f /mnt/research/sgxs/WBDI_Enclave.signed.sgxs && systemctl is-active --quiet gxfp51b7-guest && echo GXFP_READY")
            .stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped()).spawn()?;
        if child.wait_timeout(Duration::from_secs(4))?.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        } else if let Ok(o) = child.wait_with_output()
            && o.status.success()
            && o.stdout == b"GXFP_READY\n"
        {
            println!("GXFP51B7 isolated runtime ready");
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    bail!("Isolated runtime readiness timed out")
}

fn copy_new(src: &Path, dst: &Path, mode: u32) -> Result<()> {
    ensure!(
        fs::symlink_metadata(src)?.is_file() && fs::symlink_metadata(dst).is_err(),
        "Invalid install path"
    );
    fs::copy(src, dst)?;
    fs::set_permissions(dst, fs::Permissions::from_mode(mode))?;
    Ok(())
}

pub(crate) fn install(bundle: &Path, user: &str, source: &Path) -> Result<()> {
    security::root()?;
    security::check_platform()?;
    let user = security::account(user)?;
    for p in [
        ROOT,
        STATE,
        SHARE,
        DISK,
        "/etc/systemd/system/gxfp51b7-vm.service",
        ADAPTER,
        "/etc/systemd/system/fprintd.service.d/gxfp51b7.conf",
        "/etc/pam.d/gxfp51b7-test",
    ] {
        ensure!(fs::symlink_metadata(p).is_err(), "Target exists: {p}");
    }
    let (bundle, source) = (bundle.canonicalize()?, source.canonicalize()?);
    let manifest: Value = serde_json::from_reader(fs::File::open(bundle.join("assets.json"))?)?;
    for name in ASSETS {
        ensure!(
            manifest[name].as_str() == Some(security::sha256_path(&bundle.join(name))?.as_str()),
            "Digest mismatch: {name}"
        );
    }
    ensure!(
        fs::read_to_string(bundle.join("known_hosts"))?
            .lines()
            .any(|l| l.starts_with("[127.0.0.1]:2228 ")),
        "Unpinned guest key"
    );
    ensure!(
        fs::metadata(bundle.join("chicago-default-config.bin"))?.len() == 256,
        "Invalid config size"
    );
    let disk = Command::new("/usr/bin/qemu-img")
        .args(["info", "--output=json"])
        .arg(bundle.join("guest.qcow2"))
        .output()?;
    let info: Value = serde_json::from_slice(&disk.stdout)?;
    ensure!(
        disk.status.success()
            && info["format"] == "qcow2"
            && info.get("backing-filename").is_none(),
        "Invalid qcow2"
    );
    let pam_mod = pam_module()?;
    security::trusted(Path::new(ADAPTER).parent().unwrap())?;
    if nix::unistd::User::from_name("gxfpvm")?.is_none() {
        run_ok(
            "/usr/bin/useradd",
            &[
                "--system",
                "--user-group",
                "--home-dir",
                DISK,
                "--shell",
                "/usr/bin/nologin",
                "--groups",
                "kvm,sgx",
                "gxfpvm",
            ],
            "useradd failed",
        )?;
    }
    let svc =
        nix::unistd::User::from_name("gxfpvm")?.ok_or_else(|| anyhow::anyhow!("Missing gxfpvm"))?;
    ensure!(!svc.uid.is_root(), "Unsafe VM account");
    let private = Path::new(ROOT).join("guest-private");
    for (p, m) in [
        (PathBuf::from(ROOT), 0o755),
        (PathBuf::from(STATE), 0o700),
        (PathBuf::from(DISK), 0o750),
        (private.clone(), 0o700),
        (Path::new(SHARE).join("sgxs"), 0o755),
        (Path::new(SHARE).join("windows-psw218"), 0o755),
        (
            PathBuf::from("/etc/systemd/system/fprintd.service.d"),
            0o755,
        ),
    ] {
        fs::create_dir_all(&p)?;
        security::trusted(&p)?;
        fs::set_permissions(&p, fs::Permissions::from_mode(m))?;
    }
    for n in ["id_ed25519", "known_hosts", "chicago-default-config.bin"] {
        copy_new(&bundle.join(n), &private.join(n), 0o600)?;
    }
    for n in ASSETS
        .iter()
        .filter(|&&n| n != "chicago-default-config.bin")
    {
        let sub = if *n == "white_list_cert.bin" {
            "windows-psw218"
        } else {
            "sgxs"
        };
        copy_new(&bundle.join(n), &Path::new(SHARE).join(sub).join(n), 0o644)?;
    }
    let qcow2 = Path::new(DISK).join("guest.qcow2");
    copy_new(&bundle.join("guest.qcow2"), &qcow2, 0o600)?;
    nix::unistd::chown(&qcow2, Some(svc.uid), Some(svc.gid))?;
    nix::unistd::chown(Path::new(DISK), Some(svc.uid), Some(svc.gid))?;
    for n in ["gxfp51b7", "pam_probe"] {
        copy_new(
            &source.join("build").join(n),
            &Path::new(ROOT).join(n),
            0o755,
        )?;
    }
    copy_new(
        &source.join("build/libfprint-gxfp51b7.so"),
        Path::new(ADAPTER),
        0o644,
    )?;
    atomic_write(
        Path::new("/etc/systemd/system/gxfp51b7-vm.service"),
        include_bytes!("../data/gxfp51b7-vm.service"),
        0o644,
    )?;
    atomic_write(
        Path::new("/etc/systemd/system/fprintd.service.d/gxfp51b7.conf"),
        include_bytes!("../data/fprintd-gxfp51b7.conf"),
        0o644,
    )?;
    atomic_write(
        Path::new("/etc/pam.d/gxfp51b7-test"),
        test_service(&pam_mod).as_bytes(),
        0o644,
    )?;
    save(
        "config.json",
        &Config {
            enabled: false,
            user: user.name,
            uid: user.uid.as_raw(),
        },
    )?;
    run_ok(
        "/usr/bin/systemctl",
        &["daemon-reload"],
        "Service reload failed",
    )?;
    println!("Installed. Start VM, calibrate, enroll with fprintd, check and enable.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const ORIG: &str = "#%PAM-1.0\nauth include system-login\naccount include system-login\n";

    #[test]
    fn pam_and_bounded_guards() {
        let m = Path::new("/usr/lib/security/pam_fprintd.so");
        let en = enable_text(ORIG, "testuser", m).unwrap();
        assert!(en.contains("pam_fprintd.so max-tries=1 timeout=20\n"));
        assert_eq!(
            disable_text(&(en.clone() + "# x\n")).unwrap(),
            ORIG.to_owned() + "# x\n"
        );
        assert!(
            enable_text(&en, "testuser", m).is_err() && disable_text(&en.replace(END, "")).is_err()
        );
        assert!(enable_text(ORIG, "root", m).is_err() && enable_text(ORIG, "bad name", m).is_err());
        assert!(enable_text(ORIG, "testuser", Path::new("/tmp/pam_fprintd.so")).is_err());
        assert!(enable_text("auth include common-auth\n", "testuser", m).is_err());
        assert_eq!(
            bounded(
                Command::new("/bin/sh").args(["-c", "exit 1"]),
                Duration::from_secs(1)
            )
            .unwrap()
            .code(),
            Some(1)
        );
        assert!(
            bounded(
                Command::new("/bin/sh").args(["-c", "sleep 5"]),
                Duration::from_millis(80)
            )
            .is_err()
        );
    }
}
