// SPDX-License-Identifier: LGPL-3.0-or-later
use anyhow::{Result, bail, ensure};
use clap::ValueEnum;
use gxfp::{
    codec, hardware,
    security::{self, ADAPTER, BIN_LINK, Config, DISK, ROOT, RPC_SOCK, SHARE, SLEEP_HOOK, STATE},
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
    os::unix::{
        fs::{PermissionsExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use wait_timeout::ChildExt;

const BEGIN: &str = "# BEGIN GXFP51B7 fingerprint login\n";
const END: &str = "# END GXFP51B7 fingerprint login\n";
const RPC_DROPIN: &str = "/etc/systemd/system/fprintd.service.d/20-gxfp51b7-rpc.conf";
const RPC_DROPIN_CONTENT: &[u8] =
    b"# SPDX-License-Identifier: LGPL-3.0-or-later\n[Service]\nReadWritePaths=-/run/gxfp51b7-vm\n";
const ASSETS: [&str; 6] = [
    "le.signed.sgxs",
    "le.production.sigstruct",
    "WBDI_Enclave.signed.sgxs",
    "WBDI_Enclave.signed.sigstruct",
    "white_list_cert.bin",
    "chicago-default-config.bin",
];

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum PamTarget {
    Sddm,
    Sudo,
    Kde,
    #[value(name = "polkit-1", alias = "polkit")]
    Polkit,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum PamAction {
    Enable,
    Disable,
    Status,
}

impl PamTarget {
    const ALL: [Self; 4] = [Self::Sddm, Self::Sudo, Self::Kde, Self::Polkit];

    fn name(self) -> &'static str {
        match self {
            Self::Sddm => "sddm",
            Self::Sudo => "sudo",
            Self::Kde => "kde-fingerprint",
            Self::Polkit => "polkit-1",
        }
    }

    fn etc_path(self) -> PathBuf {
        Path::new("/etc/pam.d").join(self.name())
    }

    fn vendor_path(self) -> PathBuf {
        Path::new("/usr/lib/pam.d").join(self.name())
    }
}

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

fn atomic_copy(src: &Path, dst: &Path, mode: u32) -> Result<()> {
    ensure!(fs::symlink_metadata(src)?.is_file(), "Missing source file");
    atomic_write(dst, &fs::read(src)?, mode)
}

fn ensure_bin_link() -> Result<()> {
    let target = Path::new(ROOT).join("gxfp51b7");
    let link = Path::new(BIN_LINK);
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
        security::trusted(parent)?;
    }
    if fs::symlink_metadata(link).is_ok() {
        if fs::read_link(link).ok().as_deref() == Some(target.as_path()) {
            return Ok(());
        }
        fs::remove_file(link)?;
    }
    symlink(target, link)?;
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
    let exe = fs::canonicalize(std::env::current_exe()?)?;
    ensure!(
        exe == Path::new(ROOT).join("gxfp51b7"),
        "Use installed root command"
    );
    security::trusted(&exe)?;
    security::trusted(Path::new(STATE))
}

fn service_active(unit: &str) -> bool {
    Command::new("/usr/bin/systemctl")
        .args(["is-active", "--quiet", unit])
        .status()
        .is_ok_and(|s| s.success())
}

fn active() -> Result<()> {
    ensure!(service_active("gxfp51b7-vm.service"), "Start runtime first");
    Ok(())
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

fn validate_pam_module(module: &Path) -> Result<()> {
    ensure!(
        module == Path::new("/usr/lib/security/pam_fprintd.so")
            || module == Path::new(ROOT).join("pam_fprintd.so"),
        "Standard PAM module required"
    );
    Ok(())
}

fn test_service(module: &Path) -> String {
    format!(
        "auth required {} max-tries=1 timeout=20\naccount include system-login\n",
        module.display()
    )
}

fn first_auth_line(text: &str) -> Result<&str> {
    text.lines()
        .find(|l| {
            !l.trim_start().starts_with('#')
                && l.split_whitespace()
                    .next()
                    .is_some_and(|t| t.trim_start_matches('-') == "auth")
        })
        .ok_or_else(|| anyhow::anyhow!("Missing auth layout"))
}

fn insert_before_line(text: &str, line: &str, block: &str) -> String {
    let idx: usize = text
        .lines()
        .take_while(|l| *l != line)
        .map(|l| l.len() + 1)
        .sum();
    format!("{}{}{}", &text[..idx], block, &text[idx..])
}

fn enable_text(text: &str, user: &str, module: &Path) -> Result<String> {
    validate_pam_module(module)?;
    ensure!(security::valid_user(user), "Invalid local account");
    ensure!(
        !text.contains(BEGIN) && !text.contains(END),
        "Fingerprint block already present"
    );
    let first = first_auth_line(text)?;
    ensure!(
        first
            .split_whitespace()
            .eq(["auth", "include", "system-login"]),
        "Expected Arch system-login layout"
    );
    let block = format!(
        "{BEGIN}auth required pam_shells.so\nauth requisite pam_nologin.so\nauth required pam_env.so\nauth requisite pam_faillock.so preauth\nauth [success=ok default=1] {} max-tries=3 timeout=20\nauth sufficient pam_faillock.so authsucc\n{END}",
        module.display()
    );
    Ok(insert_before_line(text, first, &block))
}

fn enable_sufficient_text(text: &str, module: &Path) -> Result<String> {
    validate_pam_module(module)?;
    ensure!(
        !text.contains(BEGIN) && !text.contains(END),
        "Fingerprint block already present"
    );
    let first = first_auth_line(text)?;
    let block = format!(
        "{BEGIN}auth sufficient {} max-tries=3 timeout=20\n{END}",
        module.display()
    );
    Ok(insert_before_line(text, first, &block))
}

fn kde_fingerprint_text(module: &Path) -> Result<String> {
    validate_pam_module(module)?;
    Ok(format!(
        "#%PAM-1.0\n\n{BEGIN}auth required pam_shells.so\nauth requisite pam_nologin.so\nauth requisite pam_faillock.so preauth\n-auth required {} max-tries=3 timeout=20\nauth optional pam_permit.so\nauth required pam_env.so\n{END}\naccount include system-local-login\npassword required pam_deny.so\nsession include system-local-login\n",
        module.display()
    ))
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

fn enrolled_prints(user: &str) -> Result<Vec<PathBuf>> {
    let gallery = Path::new("/var/lib/fprint")
        .join(user)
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
    Ok(prints)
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
    let prints = enrolled_prints(&c.user)?;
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

fn backup_once(name: &str, content: &[u8]) -> Result<()> {
    let bdir = Path::new(STATE).join("backups");
    fs::create_dir_all(&bdir)?;
    fs::set_permissions(&bdir, fs::Permissions::from_mode(0o700))?;
    let bak = bdir.join(name);
    if !bak.exists() {
        atomic_write(&bak, content, 0o600)?;
    }
    Ok(())
}

pub(crate) fn calibrate(user: &str) -> Result<()> {
    installed()?;
    let user = security::account(user)?;
    active()?;
    prompt("Clear the sensor, then press Enter to capture the background.")?;
    let bg = codec::decode_image(&hardware::capture(&security::private_dir(), None)?)?;
    codec::validate_pixels(&bg)?;
    save("background.json", &bg)?;
    save(
        "config.json",
        &Config {
            enabled: true,
            user: user.name,
            uid: user.uid.as_raw(),
        },
    )?;
    let _ = fs::remove_file(Path::new(STATE).join("live-validation.json"));
    println!("Calibration stored privately.");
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
    let path = PamTarget::Sddm.etc_path();
    security::trusted(&path)?;
    let orig = fs::read_to_string(&path)?;
    let updated = enable_text(&orig, &c.user, &pam_module()?)?;
    backup_once("sddm-before-fingerprint", orig.as_bytes())?;
    atomic_write(&path, updated.as_bytes(), 0o644)?;
    println!("SDDM fingerprint branch enabled (max-tries=3).");
    Ok(())
}

fn pam_is_enabled(target: PamTarget) -> bool {
    fs::read_to_string(target.etc_path())
        .map(|t| t.contains(BEGIN) && t.contains(END))
        .unwrap_or(false)
}

pub(crate) fn pam(action: PamAction, target: Option<PamTarget>) -> Result<()> {
    if matches!(action, PamAction::Status) {
        let targets: Vec<PamTarget> = target.map_or_else(|| PamTarget::ALL.to_vec(), |t| vec![t]);
        for t in targets {
            let state = if pam_is_enabled(t) {
                "enabled"
            } else {
                "disabled"
            };
            println!("{:<16} {state}", t.name());
        }
        return Ok(());
    }
    let target =
        target.ok_or_else(|| anyhow::anyhow!("Specify PAM target: sddm, sudo, kde, polkit-1"))?;
    installed()?;
    match (action, target) {
        (PamAction::Enable, PamTarget::Sddm) => enable(),
        (PamAction::Disable, PamTarget::Sddm) => {
            let path = target.etc_path();
            security::trusted(&path)?;
            atomic_write(
                &path,
                disable_text(&fs::read_to_string(&path)?)?.as_bytes(),
                0o644,
            )?;
            println!("SDDM fingerprint branch removed.");
            Ok(())
        }
        (PamAction::Enable, PamTarget::Kde) => {
            active()?;
            let c = security::config()?;
            security::verify_account(&c.user, &c)?;
            enrolled_prints(&c.user)?;
            let path = target.etc_path();
            if path.exists() {
                security::trusted(&path)?;
                let orig = fs::read_to_string(&path)?;
                ensure!(!orig.contains(BEGIN), "Fingerprint block already present");
                backup_once("kde-fingerprint-before-fingerprint", orig.as_bytes())?;
            }
            let updated = kde_fingerprint_text(&pam_module()?)?;
            atomic_write(&path, updated.as_bytes(), 0o644)?;
            println!("KDE lockscreen fingerprint PAM enabled (/etc/pam.d/kde-fingerprint).");
            Ok(())
        }
        (PamAction::Disable, PamTarget::Kde) => {
            let path = target.etc_path();
            if !path.exists() {
                return Ok(());
            }
            security::trusted(&path)?;
            let bak = Path::new(STATE).join("backups/kde-fingerprint-before-fingerprint");
            if bak.exists() {
                atomic_write(&path, &fs::read(&bak)?, 0o644)?;
            } else {
                fs::remove_file(&path)?;
            }
            println!("KDE lockscreen fingerprint PAM override removed.");
            Ok(())
        }
        (PamAction::Enable, PamTarget::Sudo | PamTarget::Polkit) => {
            active()?;
            let c = security::config()?;
            security::verify_account(&c.user, &c)?;
            enrolled_prints(&c.user)?;
            let path = target.etc_path();
            let orig = if path.exists() {
                security::trusted(&path)?;
                fs::read_to_string(&path)?
            } else {
                let vendor = target.vendor_path();
                security::trusted(&vendor)?;
                fs::read_to_string(&vendor)?
            };
            let updated = enable_sufficient_text(&orig, &pam_module()?)?;
            backup_once(
                &format!("{}-before-fingerprint", target.name()),
                orig.as_bytes(),
            )?;
            atomic_write(&path, updated.as_bytes(), 0o644)?;
            println!("{} fingerprint PAM enabled (max-tries=3).", target.name());
            Ok(())
        }
        (PamAction::Disable, PamTarget::Sudo | PamTarget::Polkit) => {
            let path = target.etc_path();
            if !path.exists() {
                return Ok(());
            }
            security::trusted(&path)?;
            atomic_write(
                &path,
                disable_text(&fs::read_to_string(&path)?)?.as_bytes(),
                0o644,
            )?;
            println!("{} fingerprint PAM disabled.", target.name());
            Ok(())
        }
        (PamAction::Status, _) => unreachable!(),
    }
}

pub(crate) fn disable() -> Result<()> {
    installed()?;
    for t in [
        PamTarget::Sddm,
        PamTarget::Sudo,
        PamTarget::Polkit,
        PamTarget::Kde,
    ] {
        if pam_is_enabled(t) {
            pam(PamAction::Disable, Some(t))?;
        }
    }
    let mut c = security::config()?;
    c.enabled = false;
    save("config.json", &c)?;
    let _ = fs::remove_file(Path::new(STATE).join("live-validation.json"));
    run_ok(
        "/usr/bin/systemctl",
        &["disable", "--now", "gxfp51b7-vm.service"],
        "Stopping runtime failed",
    )?;
    println!("All fingerprint PAM branches removed; VM stopped.");
    Ok(())
}

pub(crate) fn vm_exec() -> Result<()> {
    let mut cmd = Command::new("/usr/bin/qemu-system-x86_64");
    cmd.args([
        "-no-user-config",
        "-enable-kvm",
        "-cpu",
        "host,+sgx,+sgx-tokenkey,-sgxlc",
        "-machine",
        "q35,sgx-epc.0.memdev=epc,sgx-epc.0.node=0",
        "-object",
        "memory-backend-epc,id=epc,size=48M,prealloc=on",
        "-virtfs",
        &format!("local,path={SHARE},mount_tag=research,security_model=none,readonly=on"),
        "-display",
        "none",
        "-serial",
        &format!("file:{DISK}/serial.log"),
        "-monitor",
        "none",
    ]);
    if hardware::microvm_configured() {
        let _ = fs::remove_file(RPC_SOCK);
        cmd.args([
            "-name",
            "gxfp51b7-microvm",
            "-m",
            "192",
            "-smp",
            "1",
            "-nic",
            "none",
            "-kernel",
            &format!("{DISK}/vmlinuz"),
            "-initrd",
            &format!("{DISK}/initramfs.cpio.gz"),
            "-append",
            "console=ttyS0 quiet panic=1",
            "-chardev",
            &format!("socket,id=rpc,path={RPC_SOCK},server=on,wait=off"),
            "-device",
            "virtio-serial-pci",
            "-device",
            "virtserialport,chardev=rpc,name=gxfp51b7.rpc",
        ]);
    } else {
        cmd.args([
            "-name",
            "gxfp51b7-runtime",
            "-m",
            "1536",
            "-smp",
            "2",
            "-drive",
            &format!("file={DISK}/guest.qcow2,if=virtio,format=qcow2"),
            "-netdev",
            "user,id=n1,restrict=on,hostfwd=tcp:127.0.0.1:2228-:22",
            "-device",
            "virtio-net-pci,netdev=n1",
        ]);
    }
    let err = cmd.exec();
    Err(anyhow::anyhow!("Failed to exec QEMU: {err}"))
}

pub(crate) fn runtime_ready(quick: bool) -> Result<()> {
    security::root()?;
    let limit = Duration::from_secs(if quick { 5 } else { 45 });
    let deadline = Instant::now() + limit;
    if hardware::microvm_configured() || Path::new(RPC_SOCK).exists() {
        while Instant::now() < deadline {
            if let Ok(flags) = hardware::probe_socket(Duration::from_secs(2))
                && (flags & 3) == 3
            {
                let cached = if (flags & 4) != 0 { "yes" } else { "no" };
                println!("GXFP51B7 MicroVM runtime ready (launch token cached: {cached})");
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        bail!("MicroVM runtime readiness timed out")
    }
    let private = security::private_dir();
    for name in ["known_hosts", "id_ed25519"] {
        security::trusted(&private.join(name))?;
    }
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

pub(crate) fn doctor() -> Result<()> {
    let mut fails = 0usize;
    let mut report = |ok: Option<bool>, name: &str, detail: &str| {
        let tag = match ok {
            Some(true) => "OK  ",
            Some(false) => {
                fails += 1;
                "FAIL"
            }
            None => "WARN",
        };
        println!("[{tag}] {name:<18} {detail}");
    };

    match security::check_platform() {
        Ok(()) => report(
            Some(true),
            "platform",
            "HUAWEI MACHC-WAX9 / ACPI GXFP51B7:00",
        ),
        Err(e) => report(Some(false), "platform", &format!("{e}")),
    }

    let drv = Path::new("/sys/devices/platform/GXFP51B7:00/driver");
    if drv.exists() {
        let name = fs::read_link(drv)
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "unknown".into());
        report(
            Some(false),
            "platform-driver",
            &format!(
                "Conflicting driver bound: {name} (fix: echo GXFP51B7:00 | sudo tee /sys/bus/platform/drivers/{name}/unbind)"
            ),
        );
    } else {
        report(Some(true), "platform-driver", "No conflicting driver bound");
    }

    let iomem = fs::read_to_string("/proc/iomem").unwrap_or_default();
    let has_mb = iomem.lines().any(|l| {
        l.split_once(':')
            .is_some_and(|(a, b)| a.trim() == "40200000-40207fff" && b.trim() == "GXFP51B7:00")
    });
    report(
        Some(has_mb),
        "mailbox-iomem",
        if has_mb {
            "40200000-40207fff reserved"
        } else {
            "Reserved mailbox missing in /proc/iomem (run doctor as root)"
        },
    );

    let acpi_ok = Path::new("/proc/acpi/call").exists();
    report(
        Some(acpi_ok),
        "acpi_call",
        if acpi_ok {
            "/proc/acpi/call available"
        } else {
            "Missing (fix: sudo modprobe acpi_call)"
        },
    );

    let bios_ok = Path::new("/dev/goodix_bios_sealed").exists();
    report(
        Some(bios_ok),
        "bios-sealed",
        if bios_ok {
            "/dev/goodix_bios_sealed available"
        } else {
            "Missing (fix: sudo modprobe goodix_bios_read)"
        },
    );

    let vm_up = service_active("gxfp51b7-vm.service");
    if !vm_up {
        report(
            Some(false),
            "runtime-vm",
            "gxfp51b7-vm.service inactive (fix: sudo systemctl start gxfp51b7-vm.service)",
        );
    } else if hardware::microvm_configured() {
        match hardware::probe_socket(Duration::from_secs(2)) {
            Ok(flags) if (flags & 3) == 3 => report(
                Some(true),
                "runtime-vm",
                &format!(
                    "MicroVM active (192 MiB, virtio-serial, launch token cached: {})",
                    if (flags & 4) != 0 { "yes" } else { "no" }
                ),
            ),
            Ok(flags) => report(
                Some(false),
                "runtime-vm",
                &format!("MicroVM unhealthy (flags={flags:#x})"),
            ),
            Err(e) => report(
                Some(false),
                "runtime-vm",
                &format!("MicroVM probe failed: {e}"),
            ),
        }
    } else {
        report(
            None,
            "runtime-vm",
            "Legacy Ubuntu VM active (1.5 GiB SSH mode; build MicroVM with guest/build-microvm.sh for faster boot & 192 MiB RAM)",
        );
    }

    let fp_up = service_active("fprintd.service");
    let adp_ok = Path::new(ADAPTER).is_file();
    report(
        Some(adp_ok),
        "fprintd-adapter",
        if adp_ok {
            if fp_up {
                "TOD adapter installed, fprintd active"
            } else {
                "TOD adapter installed (fprintd activates on demand)"
            }
        } else {
            "Missing libfprint-gxfp51b7.so"
        },
    );

    if nix::unistd::Uid::effective().is_root() {
        match security::config().and_then(|c| {
            security::verify_account(&c.user, &c)?;
            let bg_ok = security::background().is_ok();
            let count = enrolled_prints(&c.user).map(|p| p.len()).unwrap_or(0);
            Ok((c.user, bg_ok, count))
        }) {
            Ok((u, bg_ok, count)) => report(
                Some(bg_ok && count > 0),
                "enrollment",
                &format!(
                    "user={u}, background={}, enrolled_fingers={count}",
                    if bg_ok { "ok" } else { "missing" }
                ),
            ),
            Err(e) => report(Some(false), "enrollment", &format!("{e}")),
        }
    } else {
        report(
            None,
            "enrollment",
            "Run with sudo to inspect root-private state",
        );
    }

    let sleep_ok = Path::new(SLEEP_HOOK).is_file();
    report(
        if sleep_ok { Some(true) } else { None },
        "sleep-hook",
        if sleep_ok {
            "Installed at /usr/lib/systemd/system-sleep/gxfp51b7"
        } else {
            "Not installed (run upgrade to enable resume recovery)"
        },
    );

    let enabled_pams: Vec<&str> = PamTarget::ALL
        .into_iter()
        .filter(|&t| pam_is_enabled(t))
        .map(PamTarget::name)
        .collect();
    let pam_summary = enabled_pams.join(", ");
    report(
        if enabled_pams.is_empty() {
            None
        } else {
            Some(true)
        },
        "pam-targets",
        if enabled_pams.is_empty() {
            "none enabled"
        } else {
            &pam_summary
        },
    );

    ensure!(fails == 0, "{fails} diagnostic check(s) failed");
    Ok(())
}

pub(crate) fn upgrade(source: &Path, restart_vm: bool) -> Result<()> {
    security::root()?;
    let source = source.canonicalize()?;
    for rel in [
        "build/gxfp51b7",
        "build/pam_probe",
        "build/libfprint-gxfp51b7.so",
    ] {
        ensure!(source.join(rel).is_file(), "Missing build artifact: {rel}");
    }
    let ts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let bdir = Path::new(STATE)
        .join("backups")
        .join(format!("upgrade-{ts}"));
    fs::create_dir_all(&bdir)?;
    fs::set_permissions(&bdir, fs::Permissions::from_mode(0o700))?;
    let unit_path = Path::new("/etc/systemd/system/gxfp51b7-vm.service");
    for (p, name) in [
        (Path::new(ROOT).join("gxfp51b7"), "gxfp51b7"),
        (Path::new(ROOT).join("pam_probe"), "pam_probe"),
        (PathBuf::from(ADAPTER), "libfprint-gxfp51b7.so"),
        (unit_path.to_path_buf(), "gxfp51b7-vm.service"),
        (PathBuf::from(SLEEP_HOOK), "gxfp51b7-sleep"),
    ] {
        if p.is_file() {
            atomic_write(&bdir.join(name), &fs::read(&p)?, 0o600)?;
        }
    }
    atomic_copy(
        &source.join("build/gxfp51b7"),
        &Path::new(ROOT).join("gxfp51b7"),
        0o755,
    )?;
    atomic_copy(
        &source.join("build/pam_probe"),
        &Path::new(ROOT).join("pam_probe"),
        0o755,
    )?;
    atomic_copy(
        &source.join("build/libfprint-gxfp51b7.so"),
        Path::new(ADAPTER),
        0o644,
    )?;
    ensure_bin_link()?;

    let new_unit = include_bytes!("../data/gxfp51b7-vm.service");
    let unit_changed = fs::read(unit_path).ok().as_deref() != Some(new_unit.as_slice());
    atomic_write(unit_path, new_unit, 0o644)?;

    let dropin_dir = Path::new("/etc/systemd/system/fprintd.service.d");
    fs::create_dir_all(dropin_dir)?;
    atomic_write(Path::new(RPC_DROPIN), RPC_DROPIN_CONTENT, 0o644)?;

    if let Some(sp) = Path::new(SLEEP_HOOK).parent()
        && sp.is_dir()
    {
        atomic_write(
            Path::new(SLEEP_HOOK),
            include_bytes!("../data/gxfp51b7-sleep"),
            0o755,
        )?;
    }
    run_ok(
        "/usr/bin/systemctl",
        &["daemon-reload"],
        "daemon-reload failed",
    )?;
    run_ok(
        "/usr/bin/systemctl",
        &["restart", "fprintd.service"],
        "fprintd restart failed",
    )?;
    if (unit_changed || restart_vm) && service_active("gxfp51b7-vm.service") {
        run_ok(
            "/usr/bin/systemctl",
            &["restart", "gxfp51b7-vm.service"],
            "gxfp51b7-vm restart failed",
        )?;
    }
    println!("Upgraded cleanly (backup: {}).", bdir.display());
    Ok(())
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
        fs::metadata(bundle.join("chicago-default-config.bin"))?.len() == 256,
        "Invalid config size"
    );
    let has_micro = bundle.join("vmlinuz").is_file() && bundle.join("initramfs.cpio.gz").is_file();
    if !has_micro {
        ensure!(
            fs::read_to_string(bundle.join("known_hosts"))?
                .lines()
                .any(|l| l.starts_with("[127.0.0.1]:2228 ")),
            "Unpinned guest key"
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
    }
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
    copy_new(
        &bundle.join("chicago-default-config.bin"),
        &private.join("chicago-default-config.bin"),
        0o600,
    )?;
    if !has_micro {
        for n in ["id_ed25519", "known_hosts"] {
            copy_new(&bundle.join(n), &private.join(n), 0o600)?;
        }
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
    if has_micro {
        for n in ["vmlinuz", "initramfs.cpio.gz"] {
            let dst = Path::new(DISK).join(n);
            copy_new(&bundle.join(n), &dst, 0o640)?;
            nix::unistd::chown(&dst, Some(svc.uid), Some(svc.gid))?;
        }
    } else {
        let qcow2 = Path::new(DISK).join("guest.qcow2");
        copy_new(&bundle.join("guest.qcow2"), &qcow2, 0o600)?;
        nix::unistd::chown(&qcow2, Some(svc.uid), Some(svc.gid))?;
    }
    nix::unistd::chown(Path::new(DISK), Some(svc.uid), Some(svc.gid))?;
    for n in ["gxfp51b7", "pam_probe"] {
        copy_new(
            &source.join("build").join(n),
            &Path::new(ROOT).join(n),
            0o755,
        )?;
    }
    ensure_bin_link()?;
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
    if let Some(sp) = Path::new(SLEEP_HOOK).parent()
        && sp.is_dir()
    {
        atomic_write(
            Path::new(SLEEP_HOOK),
            include_bytes!("../data/gxfp51b7-sleep"),
            0o755,
        )?;
    }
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
    const SUDO: &str = "#%PAM-1.0\nauth include system-auth\naccount include system-auth\n";

    #[test]
    fn pam_and_bounded_guards() {
        let m = Path::new("/usr/lib/security/pam_fprintd.so");
        let en = enable_text(ORIG, "testuser", m).unwrap();
        assert!(en.contains("pam_fprintd.so max-tries=3 timeout=20\n"));
        assert_eq!(
            disable_text(&(en.clone() + "# x\n")).unwrap(),
            ORIG.to_owned() + "# x\n"
        );
        let sudo_en = enable_sufficient_text(SUDO, m).unwrap();
        assert!(
            sudo_en.contains(
                "auth sufficient /usr/lib/security/pam_fprintd.so max-tries=3 timeout=20\n"
            )
        );
        assert_eq!(disable_text(&sudo_en).unwrap(), SUDO);
        let kde = kde_fingerprint_text(m).unwrap();
        assert!(
            kde.contains(
                "-auth required /usr/lib/security/pam_fprintd.so max-tries=3 timeout=20\n"
            )
        );
        assert!(
            enable_text(&en, "testuser", m).is_err()
                && enable_sufficient_text(&sudo_en, m).is_err()
                && disable_text(&en.replace(END, "")).is_err()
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
