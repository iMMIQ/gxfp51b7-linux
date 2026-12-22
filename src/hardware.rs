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
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use wait_timeout::ChildExt;

const SIZE: usize = 0x8000;
const RX: usize = 0x1000;
const SSH_CTRL: &str = "/run/lock/gxfp51b7-ssh.sock";
const SSH_BASE: [&str; 16] = [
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
    "-o",
    "ControlMaster=auto",
    "-o",
    "ControlPersist=120",
    "-o",
    "ControlPath=/run/lock/gxfp51b7-ssh.sock",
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

fn exact<R: Read + AsFd>(
    out: &mut R,
    n: usize,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>> {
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
            Ok(0) => bail!("Guest disconnected unexpectedly"),
            Ok(k) => got += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(result)
}

fn respond<W: Write>(input: &mut W, data: &[u8]) -> Result<()> {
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

pub fn microvm_configured() -> bool {
    let d = Path::new(security::DISK);
    d.join("vmlinuz").is_file() && d.join("initramfs.cpio.gz").is_file()
}

pub fn probe_socket(timeout: Duration) -> Result<u32> {
    security::root()?;
    let sock = Path::new(security::RPC_SOCK);
    security::trusted_vm_socket(sock)?;
    let mut s = UnixStream::connect(sock)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    s.write_all(b"PING")?;
    s.flush()?;
    let mut rep = [0u8; 8];
    s.read_exact(&mut rep)?;
    ensure!(&rep[..4] == b"PONG", "Unexpected MicroVM ping reply");
    Ok(u32::from_le_bytes(rep[4..8].try_into()?))
}

pub fn ssh(private: &Path, timeout: u32) -> Command {
    let mut cmd = Command::new("/usr/bin/ssh");
    if Path::new(SSH_CTRL).exists() && security::trusted(Path::new(SSH_CTRL)).is_err() {
        let _ = fs::remove_file(SSH_CTRL);
    }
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

fn verify_logs(msgs: &[u8]) -> Result<()> {
    let has = |s: &[u8]| msgs.windows(s.len()).any(|w| w == s);
    ensure!(
        has(b"data_from_device_ecall crc check ok") && !has(b"0x7180") && !has(b"crc check failed"),
        "Capture integrity validation failed"
    );
    Ok(())
}

fn run_rpc<R: Read + AsFd, W: Write>(
    reader: &mut R,
    writer: &mut W,
    dev: &mut Mailbox,
    cfg: &[u8],
    deadline: Instant,
    cancel: Option<&AtomicBool>,
    logs: &mut Vec<u8>,
) -> Result<Vec<u8>> {
    let mut recs = Records::default();
    let (mut source, mut handshake, mut finished, mut sent) = (None, None, false, false);
    loop {
        let hdr: [u8; 12] = exact(reader, 12, deadline, cancel)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("Invalid RPC"))?;
        match codec::rpc_header(&hdr)? {
            (2, _) => {
                dev.tls_hello(cancel)?;
                recs.poll(dev)?;
                respond(writer, &0_i64.to_le_bytes())?;
            }
            (0, n) => {
                ensure!(n > 0 && n <= 65536, "Invalid receive length");
                if finished && !sent {
                    recs.configured = false;
                    dev.send(&codec::encode_cmd(0x90, cfg)?)?;
                    let until = Instant::now() + Duration::from_millis(300);
                    while !recs.configured && Instant::now() < until {
                        check_cancel(cancel)?;
                        recs.poll(dev)?;
                        std::thread::sleep(Duration::from_micros(300));
                    }
                    ensure!(recs.configured, "Sensor configuration unacknowledged");
                    dev.send(&codec::encode_cmd(0x20, &[1, 0])?)?;
                    sent = true;
                }
                while recs.pending.is_empty() {
                    check_cancel(cancel)?;
                    ensure!(Instant::now() < deadline, "No capture record");
                    recs.poll(dev)?;
                    std::thread::sleep(Duration::from_micros(300));
                }
                let rec = recs.pending.pop_front().unwrap();
                let take = (n as usize).min(rec.len());
                if take < rec.len() {
                    recs.pending.push_front(rec[take..].to_vec());
                }
                respond(writer, &(take as i64).to_le_bytes())?;
                respond(writer, &rec[..take])?;
            }
            (1, n) => {
                ensure!(n > 0 && n <= 4092, "Oversized transmit");
                let rec = exact(reader, n as usize, deadline, cancel)?;
                recs.poll(dev)?;
                dev.send(&codec::encode_tls(&rec)?)?;
                if rec[0] == 22 && n == 85 {
                    finished = true;
                }
                let until = Instant::now() + Duration::from_millis(3);
                while Instant::now() < until {
                    recs.poll(dev)?;
                    std::thread::sleep(Duration::from_micros(100));
                }
                respond(writer, &(n as i64).to_le_bytes())?;
            }
            (4, n) => handshake = Some(n),
            (5, n) => {
                ensure!(
                    n == 10560 && source.is_none(),
                    "Invalid image source length"
                );
                source = Some(exact(reader, n as usize, deadline, cancel)?);
            }
            (6, n) => {
                ensure!(n <= 4096, "Oversized enclave log");
                let chunk = exact(reader, n as usize, deadline, cancel)?;
                if logs.len() < 65536 {
                    let keep = chunk.len().min(65536 - logs.len());
                    logs.extend_from_slice(&chunk[..keep]);
                }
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
    source.ok_or_else(|| anyhow::anyhow!("Missing source"))
}

fn connect_microvm(cancel: Option<&AtomicBool>, deadline: Instant) -> Result<UnixStream> {
    let sock = Path::new(security::RPC_SOCK);
    let wait_until = (Instant::now() + Duration::from_secs(4)).min(deadline);
    loop {
        check_cancel(cancel)?;
        if sock.exists() {
            security::trusted_vm_socket(sock)?;
            if let Ok(stream) = UnixStream::connect(sock) {
                return Ok(stream);
            }
        }
        ensure!(
            Instant::now() < wait_until,
            "MicroVM RPC socket unavailable"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn capture(private: &Path, cancel: Option<&AtomicBool>) -> Result<Vec<u8>> {
    security::root()?;
    security::trusted(&private.join("chicago-default-config.bin"))?;
    let cfg = fs::read(private.join("chicago-default-config.bin"))?;
    ensure!(cfg.len() == 256, "Invalid configuration");
    let sealed = fs::read("/dev/goodix_bios_sealed")?;
    ensure!(
        sealed.len() == 885 && sealed[..4] == [4, 0, 2, 0],
        "Unexpected BIOS sealed container"
    );
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut dev = Mailbox::open()?;

    if Path::new(security::RPC_SOCK).exists() || microvm_configured() {
        let mut writer = connect_microvm(cancel, deadline)?;
        let mut reader = writer.try_clone()?;
        let mut req = Vec::with_capacity(8 + sealed.len());
        req.extend_from_slice(b"CAPR");
        req.extend_from_slice(&(sealed.len() as u32).to_le_bytes());
        req.extend_from_slice(&sealed);
        respond(&mut writer, &req)?;
        let mut logs = Vec::new();
        let src = run_rpc(
            &mut reader,
            &mut writer,
            &mut dev,
            &cfg,
            deadline,
            cancel,
            &mut logs,
        )?;
        verify_logs(&logs)?;
        return Ok(src);
    }

    for name in ["id_ed25519", "known_hosts"] {
        security::trusted(&private.join(name))?;
    }
    let mut log = tempfile::tempfile()?;
    let mut cmd = ssh(private, 3);
    cmd.arg("sudo timeout 12 /home/ubuntu/legacy_load /mnt/research/sgxs/le.signed.sgxs /mnt/research/sgxs/le.production.sigstruct /mnt/research/windows-psw218/white_list_cert.bin /mnt/research/sgxs/WBDI_Enclave.signed.sigstruct /mnt/research/sgxs/WBDI_Enclave.signed.sgxs")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(log.try_clone()?);
    let mut guest = Guest(cmd.spawn()?);
    let p = &mut guest.0;
    let mut stdin = p
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("Missing guest input"))?;
    let mut stdout = p
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("Missing guest pipe"))?;
    respond(&mut stdin, &sealed)?;
    let mut rpc_logs = Vec::new();
    let src = run_rpc(
        &mut stdout,
        &mut stdin,
        &mut dev,
        &cfg,
        deadline,
        cancel,
        &mut rpc_logs,
    )?;
    drop(stdin);
    let status = p
        .wait_timeout(Duration::from_secs(2))?
        .ok_or_else(|| anyhow::anyhow!("Guest exit timed out"))?;
    log.seek(SeekFrom::Start(0))?;
    let mut msgs = Vec::new();
    log.take(65536).read_to_end(&mut msgs)?;
    msgs.extend_from_slice(&rpc_logs);
    ensure!(status.success(), "Capture integrity validation failed");
    verify_logs(&msgs)?;
    Ok(src)
}
