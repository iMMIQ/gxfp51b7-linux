// SPDX-License-Identifier: LGPL-3.0-or-later
use crate::{codec, security};
use anyhow::{Result, bail, ensure};
use memmap2::{MmapOptions, MmapRaw};
use nix::{
    fcntl::{Flock, FlockArg},
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::{
        fd::AsFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use wait_timeout::ChildExt;

const SIZE: usize = 0x8000;
const RX: usize = 0x1000;
const SSH_BASE: [&str; 10] = [
    "-o",
    "BatchMode=yes",
    "-o",
    "StrictHostKeyChecking=yes",
    "-o",
    "IdentitiesOnly=yes",
    "-o",
    "IdentityAgent=none",
    "-o",
    "ForwardAgent=no",
];

struct Mailbox {
    map: MmapRaw,
    _lock: Flock<File>,
}

impl Mailbox {
    fn open() -> Result<Self> {
        security::root()?;
        security::check_platform()?;
        ensure!(
            !Path::new("/sys/devices/platform/GXFP51B7:00/driver").exists(),
            "Diagnostic driver bound"
        );
        ensure!(
            fs::read_to_string("/proc/iomem")?.lines().any(|l| {
                l.split_once(':').is_some_and(|(a, b)| {
                    a.trim() == "40200000-40207fff" && b.trim() == "GXFP51B7:00"
                })
            }),
            "Reserved mailbox missing"
        );
        ensure!(
            Path::new("/proc/acpi/call").exists(),
            "acpi_call unavailable"
        );
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open("/run/lock/gxfp51b7-research.lock")?;
        let m = lock.metadata()?;
        ensure!(
            m.uid() == 0 && m.mode() & 0o022 == 0 && m.is_file(),
            "Unsafe capture lock"
        );
        let lock = Flock::lock(lock, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| e)?;
        let mem = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(nix::libc::O_SYNC)
            .open("/dev/mem")?;
        Ok(Self {
            map: MmapOptions::new()
                .offset(0x40200000)
                .len(SIZE)
                .map_raw(&mem)?,
            _lock: lock,
        })
    }

    fn snapshot(&self, offset: usize, len: usize) -> Result<Vec<u8>> {
        ensure!(
            offset <= SIZE && len <= SIZE - offset,
            "Read outside mailbox"
        );
        // SAFETY: validated offsets inside reserved EC mapping; volatile reads avoid aliasing.
        Ok((offset..offset + len)
            .map(|i| unsafe { std::ptr::read_volatile(self.map.as_ptr().add(i)) })
            .collect())
    }

    fn send(&mut self, packet: &[u8]) -> Result<()> {
        ensure!(packet.len() <= RX, "Transmit outside mailbox");
        for (i, &v) in packet.iter().enumerate() {
            // SAFETY: validated TX bounds under exclusive host lock; volatile byte write.
            unsafe { std::ptr::write_volatile(self.map.as_mut_ptr().add(i), v) };
        }
        fs::write(
            "/proc/acpi/call",
            r"\_SB.SPBA._DSM b8ab658cc79449348a8bb961209db59e5 0 2 {}",
        )?;
        ensure!(
            !fs::read_to_string("/proc/acpi/call")?.starts_with("Error"),
            "ACPI doorbell failed"
        );
        Ok(())
    }

    fn tls_hello(&mut self, cancel: Option<&AtomicBool>) -> Result<()> {
        let before = self.snapshot(RX, 0x1000)?;
        self.send(&codec::encode_cmd(0xd0, &[0, 0])?)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            check_cancel(cancel)?;
            let raw = self.snapshot(RX, 0x1000)?;
            if raw != before
                && let Some(rec) = codec::tls_record(&raw)
                && rec.len() >= 48
                && rec[0] == 22
                && rec[5] == 1
                && raw[..rec.len() + 4] != before[..rec.len() + 4]
            {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        bail!("TLS ClientHello timed out")
    }
}

struct Guest(Child);
impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.0.stdin.take();
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    ensure!(
        !cancel.is_some_and(|f| f.load(Ordering::Relaxed)),
        "Cancelled"
    );
    Ok(())
}

fn exact(
    p: &mut Child,
    n: usize,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>> {
    let out = p
        .stdout
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("Missing guest pipe"))?;
    let (mut result, mut got) = (vec![0; n], 0);
    while got < n {
        check_cancel(cancel)?;
        let rem = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| anyhow::anyhow!("Timed out"))?;
        let mut fds = [PollFd::new(out.as_fd(), PollFlags::POLLIN)];
        if poll(
            &mut fds,
            PollTimeout::try_from(rem.min(Duration::from_millis(100)))?,
        )? == 0
        {
            continue;
        }
        match out.read(&mut result[got..]) {
            Ok(0) => bail!("Guest exited unexpectedly"),
            Ok(k) => got += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(result)
}

fn respond(p: &mut Child, data: &[u8]) -> Result<()> {
    let input = p
        .stdin
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("Missing guest input"))?;
    input.write_all(data)?;
    input.flush()?;
    Ok(())
}

#[derive(Default)]
struct Records {
    pending: VecDeque<Vec<u8>>,
    previous: Option<Vec<u8>>,
    candidate: Option<(Vec<u8>, Instant)>,
    configured: bool,
}

impl Records {
    fn poll(&mut self, device: &Mailbox) -> Result<()> {
        let raw = device.snapshot(RX, SIZE - RX)?;
        if codec::decode_cmd(&raw) == Some((0x90, &[1, 1][..])) {
            self.configured = true;
        }
        if let Some(rec) = codec::tls_record(&raw) {
            if self.previous.as_deref() == Some(rec) {
                return Ok(());
            }
            if rec.len() > 512 {
                if self.candidate.as_ref().is_none_or(|(c, _)| c != rec) {
                    self.candidate = Some((rec.to_vec(), Instant::now()));
                    return Ok(());
                }
                if self.candidate.as_ref().unwrap().1.elapsed() < Duration::from_millis(30) {
                    return Ok(());
                }
            }
            self.pending.push_back(rec.to_vec());
            self.previous = Some(rec.to_vec());
        }
        Ok(())
    }
}

pub fn ssh(private: &Path, timeout: u32) -> Command {
    let mut cmd = Command::new("/usr/bin/ssh");
    cmd.args(SSH_BASE)
        .args(["-o", &format!("ConnectTimeout={timeout}"), "-o"])
        .arg(format!(
            "UserKnownHostsFile={}",
            private.join("known_hosts").display()
        ))
        .arg("-i")
        .arg(private.join("id_ed25519"))
        .args(["-p", "2228", "ubuntu@127.0.0.1"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8");
    cmd
}

pub fn capture(private: &Path, cancel: Option<&AtomicBool>) -> Result<Vec<u8>> {
    security::root()?;
    for name in ["id_ed25519", "known_hosts", "chicago-default-config.bin"] {
        security::trusted(&private.join(name))?;
    }
    let sealed = fs::read("/dev/goodix_bios_sealed")?;
    ensure!(
        sealed.len() == 885 && sealed[..4] == [4, 0, 2, 0],
        "Unexpected BIOS sealed container"
    );
    let mut log = tempfile::tempfile()?;
    let mut cmd = ssh(private, 3);
    cmd.arg("sudo timeout 12 /home/ubuntu/legacy_load /mnt/research/sgxs/le.signed.sgxs /mnt/research/sgxs/le.production.sigstruct /mnt/research/windows-psw218/white_list_cert.bin /mnt/research/sgxs/WBDI_Enclave.signed.sigstruct /mnt/research/sgxs/WBDI_Enclave.signed.sgxs")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(log.try_clone()?);
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut guest = Guest(cmd.spawn()?);
    let p = &mut guest.0;
    respond(p, &sealed)?;
    let mut dev = Mailbox::open()?;
    let mut recs = Records::default();
    let (mut source, mut handshake, mut finished, mut sent) = (None, None, false, false);
    loop {
        let hdr: [u8; 12] = exact(p, 12, deadline, cancel)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("Invalid RPC"))?;
        match codec::rpc_header(&hdr)? {
            (2, _) => {
                dev.tls_hello(cancel)?;
                recs.poll(&dev)?;
                respond(p, &0_i64.to_le_bytes())?;
            }
            (0, n) => {
                ensure!(n > 0 && n <= 65536, "Invalid receive length");
                if finished && !sent {
                    recs.configured = false;
                    let cfg = fs::read(private.join("chicago-default-config.bin"))?;
                    ensure!(cfg.len() == 256, "Invalid configuration");
                    dev.send(&codec::encode_cmd(0x90, &cfg)?)?;
                    let until = Instant::now() + Duration::from_millis(300);
                    while !recs.configured && Instant::now() < until {
                        check_cancel(cancel)?;
                        recs.poll(&dev)?;
                        std::thread::sleep(Duration::from_micros(300));
                    }
                    ensure!(recs.configured, "Sensor configuration unacknowledged");
                    dev.send(&codec::encode_cmd(0x20, &[1, 0])?)?;
                    sent = true;
                }
                while recs.pending.is_empty() {
                    check_cancel(cancel)?;
                    ensure!(Instant::now() < deadline, "No capture record");
                    recs.poll(&dev)?;
                    std::thread::sleep(Duration::from_micros(300));
                }
                let rec = recs.pending.pop_front().unwrap();
                let take = (n as usize).min(rec.len());
                if take < rec.len() {
                    recs.pending.push_front(rec[take..].to_vec());
                }
                respond(p, &(take as i64).to_le_bytes())?;
                respond(p, &rec[..take])?;
            }
            (1, n) => {
                ensure!(n > 0 && n <= 4092, "Oversized transmit");
                let rec = exact(p, n as usize, deadline, cancel)?;
                recs.poll(&dev)?;
                dev.send(&codec::encode_tls(&rec)?)?;
                if rec[0] == 22 && n == 85 {
                    finished = true;
                }
                let until = Instant::now() + Duration::from_millis(3);
                while Instant::now() < until {
                    recs.poll(&dev)?;
                    std::thread::sleep(Duration::from_micros(100));
                }
                respond(p, &(n as i64).to_le_bytes())?;
            }
            (4, n) => handshake = Some(n),
            (5, n) => {
                ensure!(
                    n == 10560 && source.is_none(),
                    "Invalid image source length"
                );
                source = Some(exact(p, n as usize, deadline, cancel)?);
            }
            (3, n) => {
                ensure!(
                    n == 10573 && handshake == Some(16) && source.is_some(),
                    "Enclave capture failed"
                );
                break;
            }
            _ => bail!("Unexpected guest RPC operation"),
        }
    }
    p.stdin.take();
    let status = p
        .wait_timeout(Duration::from_secs(2))?
        .ok_or_else(|| anyhow::anyhow!("Guest exit timed out"))?;
    log.seek(SeekFrom::Start(0))?;
    let mut msgs = Vec::new();
    log.take(65536).read_to_end(&mut msgs)?;
    let has = |s: &[u8]| msgs.windows(s.len()).any(|w| w == s);
    ensure!(
        status.success()
            && has(b"data_from_device_ecall crc check ok")
            && !has(b"0x7180")
            && !has(b"crc check failed"),
        "Capture integrity validation failed"
    );
    source.ok_or_else(|| anyhow::anyhow!("Missing source"))
}
