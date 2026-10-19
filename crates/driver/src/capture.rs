// SPDX-License-Identifier: LGPL-3.0-or-later
use super::{
    mailbox::{Mailbox, TransportStats},
    timing::{Backoff, Deadline},
};
use anyhow::{Result, bail, ensure};
use gxfp_core::protocol::{self, encode};
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use std::{
    collections::VecDeque,
    fs,
    io::{Read, Write},
    os::fd::AsFd,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use wait_timeout::ChildExt;

struct Guest(Child);
impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.0.stdin.take();
        // EOF lets an idle session release its enclave before SSH is reaped.
        // Keep a bound for guests that are blocked or no longer cooperating.
        if self
            .0
            .wait_timeout(Duration::from_millis(50))
            .ok()
            .flatten()
            .is_none()
        {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
fn wait_pipe(pipe: &impl AsFd, flags: PollFlags, deadline: Deadline) -> Result<()> {
    loop {
        let mut descriptors = [PollFd::new(pipe.as_fd(), flags)];
        match poll(
            &mut descriptors,
            PollTimeout::try_from(deadline.remaining()?)?,
        ) {
            Ok(0) => bail!("Guest pipe timed out"),
            Ok(_) => return Ok(()),
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}
fn nonblocking(pipe: &impl AsFd) -> Result<()> {
    let flags = OFlag::from_bits_retain(fcntl(pipe, FcntlArg::F_GETFL)?);
    fcntl(pipe, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(())
}
fn exact(p: &mut Child, n: usize, deadline: Deadline) -> Result<Vec<u8>> {
    let out = p
        .stdout
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("Missing guest pipe"))?;
    let mut result = vec![0; n];
    let mut got = 0;
    while got < n {
        wait_pipe(out, PollFlags::POLLIN, deadline)?;
        match out.read(&mut result[got..]) {
            Ok(0) => bail!("Guest exited unexpectedly"),
            Ok(count) => got += count,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(result)
}
fn respond(p: &mut Child, mut data: &[u8], deadline: Deadline) -> Result<()> {
    let input = p
        .stdin
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("Missing guest input"))?;
    while !data.is_empty() {
        wait_pipe(input, PollFlags::POLLOUT, deadline)?;
        match input.write(data) {
            Ok(0) => bail!("Guest input closed"),
            Ok(count) => data = &data[count..],
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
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
    fn poll(&mut self, device: &Mailbox) -> Result<bool> {
        self.observe_packet(
            device.packet()?.as_deref(),
            Instant::now(),
            device.published_packets(),
        )
    }
    #[cfg(test)]
    fn observe(&mut self, raw: Option<&[u8]>, now: Instant) -> Result<bool> {
        self.observe_packet(raw, now, false)
    }
    fn observe_packet(
        &mut self,
        raw: Option<&[u8]>,
        now: Instant,
        published: bool,
    ) -> Result<bool> {
        let Some(raw) = raw else {
            self.candidate = None;
            return Ok(false);
        };
        let mut progress = false;
        if protocol::decode(raw) == Some((0x90, &[1, 1][..])) {
            progress = !self.configured;
            self.configured = true;
        }
        if let Some(record) = protocol::tls_record(raw) {
            if self.previous.as_deref() == Some(record) {
                self.candidate = None;
                return Ok(progress);
            }
            // IRQ packets have a firmware publication boundary and a kernel
            // copy made before GPIO ACK. Mapped reads need temporal stability.
            if record.len() > 512 && !published {
                if self.candidate.as_ref().is_none_or(|(c, _)| c != record) {
                    self.candidate = Some((record.to_vec(), now));
                    return Ok(true);
                }
                if now.saturating_duration_since(self.candidate.as_ref().unwrap().1)
                    < Duration::from_millis(30)
                {
                    return Ok(progress);
                }
            }
            ensure!(self.pending.len() < 16, "Capture record queue overflow");
            self.pending.push_back(record.to_vec());
            self.previous = Some(record.to_vec());
            self.candidate = None;
            progress = true;
        } else {
            self.candidate = None;
        }
        Ok(progress)
    }
    fn wait_for(
        &mut self,
        device: &Mailbox,
        deadline: Deadline,
        ready: impl Fn(&Self) -> bool,
    ) -> Result<()> {
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        while !ready(self) {
            deadline.remaining()?;
            let progress = self.poll(device)?;
            if !ready(self) {
                device.wait(deadline, backoff.delay(progress))?;
            }
        }
        Ok(())
    }
}
pub(crate) fn ssh(private: &Path, timeout: u32) -> Command {
    let mut command = Command::new("/usr/bin/ssh");
    command
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            &format!("ConnectTimeout={timeout}"),
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "IdentityAgent=none",
            "-o",
            "ForwardAgent=no",
            "-o",
        ])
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
    command
}
pub(crate) struct CaptureSession {
    private: PathBuf,
    device: Mailbox,
    sealed: Vec<u8>,
    config: Vec<u8>,
    operation_deadline: Deadline,
    runtime: Option<GuestRuntime>,
}
struct GuestRuntime {
    guest: Guest,
    records: Records,
    handshake: Option<u32>,
    finished: bool,
    configured: bool,
    frames: usize,
}
impl CaptureSession {
    pub(crate) fn open(private: &Path, operation_deadline: Deadline) -> Result<Self> {
        operation_deadline.remaining()?;
        super::security::root()?;
        for name in ["id_ed25519", "known_hosts", "chicago-default-config.bin"] {
            super::security::trusted(&private.join(name))?;
        }
        let sealed = fs::read("/dev/goodix_bios_sealed")?;
        ensure!(
            sealed.len() == 885 && sealed[..4] == [4, 0, 2, 0],
            "Unexpected BIOS sealed container"
        );
        let config = fs::read(private.join("chicago-default-config.bin"))?;
        ensure!(config.len() == 256, "Invalid configuration");
        Ok(Self {
            private: private.to_owned(),
            device: Mailbox::open()?,
            sealed,
            config,
            operation_deadline,
            runtime: None,
        })
    }
    pub(crate) fn stats(&self) -> TransportStats {
        self.device.stats()
    }
    pub(crate) fn capture(&mut self, deadline: Deadline) -> Result<Vec<u8>> {
        let deadline = deadline.capped(Duration::from_secs(12));
        deadline.remaining()?;
        let mut runtime = match self.runtime.take() {
            Some(runtime) => runtime,
            None => self.start_guest(deadline)?,
        };
        // An error destroys the entire TLS session. Never continue with a
        // partially consumed stream or reuse its previous image/integrity log.
        let result = self.capture_frame(&mut runtime, deadline);
        if result.is_ok() {
            self.runtime = Some(runtime);
        }
        result
    }
    fn start_guest(&self, deadline: Deadline) -> Result<GuestRuntime> {
        let remaining = self.operation_deadline.remaining()?;
        let mut command = ssh(&self.private, 3);
        command.arg(format!("sudo timeout --signal=KILL {:.6}s /home/ubuntu/legacy_load /mnt/research/sgxs/le.signed.sgxs /mnt/research/sgxs/le.production.sigstruct /mnt/research/windows-psw218/white_list_cert.bin /mnt/research/sgxs/WBDI_Enclave.signed.sigstruct /mnt/research/sgxs/WBDI_Enclave.signed.sgxs --session", remaining.as_secs_f64().max(0.000001)))
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut guest = Guest(command.spawn()?);
        let p = &mut guest.0;
        nonblocking(
            p.stdin
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Missing guest input"))?,
        )?;
        nonblocking(
            p.stdout
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Missing guest output"))?,
        )?;
        respond(p, &self.sealed, deadline)?;
        let greeting: [u8; 12] = exact(p, 12, deadline)?.try_into().unwrap();
        ensure!(
            protocol::rpc_header(&greeting)? == (7, 2),
            "Guest session protocol v2 required"
        );
        Ok(GuestRuntime {
            guest,
            records: Records::default(),
            handshake: None,
            finished: false,
            configured: false,
            frames: 0,
        })
    }
    fn capture_frame(&mut self, runtime: &mut GuestRuntime, deadline: Deadline) -> Result<Vec<u8>> {
        let p = &mut runtime.guest.0;
        if runtime.frames != 0 {
            respond(p, &1_u32.to_le_bytes(), deadline)?;
        }
        let device = &mut self.device;
        let records = &mut runtime.records;
        let mut source = None;
        let mut integrity = None;
        let mut handshake = runtime.handshake;
        let mut finished = runtime.finished;
        let mut sent = false;
        loop {
            let header: [u8; 12] = exact(p, 12, deadline)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("Invalid RPC"))?;
            let (kind, n) = protocol::rpc_header(&header)?;
            match kind {
                2 => {
                    ensure!(runtime.frames == 0, "Unexpected TLS session restart");
                    let hello = device.tls_hello(deadline)?;
                    records.observe_packet(
                        Some(&hello),
                        Instant::now(),
                        device.published_packets(),
                    )?;
                    respond(p, &0_i64.to_le_bytes(), deadline)?;
                }
                0 => {
                    ensure!(n > 0 && n <= 65536, "Invalid receive length");
                    if finished && !sent {
                        if !runtime.configured {
                            records.configured = false;
                            device.send(&encode(0x90, &self.config)?, deadline)?;
                            records.wait_for(
                                device,
                                deadline.capped(Duration::from_millis(300)),
                                |r| r.configured,
                            )?;
                            runtime.configured = true;
                        }
                        device.send(&encode(0x20, &[1, 0])?, deadline)?;
                        sent = true;
                    }
                    records.wait_for(device, deadline, |r| !r.pending.is_empty())?;
                    let record = records.pending.pop_front().unwrap();
                    let take = (n as usize).min(record.len());
                    if take < record.len() {
                        records.pending.push_front(record[take..].to_vec());
                    }
                    respond(p, &(take as i64).to_le_bytes(), deadline)?;
                    respond(p, &record[..take], deadline)?;
                }
                1 => {
                    ensure!(n > 0 && n <= 4092, "Oversized transmit");
                    let record = exact(p, n as usize, deadline)?;
                    records.poll(device)?;
                    let mut packet = vec![0xb0];
                    packet.extend((n as u16).to_le_bytes());
                    packet.push(packet.iter().fold(0_u8, |s, &v| s.wrapping_add(v)));
                    packet.extend(&record);
                    device.send(&packet, deadline)?;
                    if record[0] == 22 && n == 85 {
                        finished = true;
                    }
                    let until = Instant::now() + Duration::from_millis(3);
                    while Instant::now() < until {
                        records.poll(device)?;
                        deadline.sleep(Duration::from_millis(1))?;
                    }
                    respond(p, &(n as i64).to_le_bytes(), deadline)?;
                }
                4 => handshake = Some(n),
                8 => {
                    ensure!(
                        integrity.is_none() && n == 1,
                        "Frame integrity validation failed (flags={n})"
                    );
                    integrity = Some(n);
                }
                5 => {
                    ensure!(
                        n == 10560 && source.is_none() && integrity == Some(1),
                        "Invalid image source length"
                    );
                    source = Some(exact(p, n as usize, deadline)?);
                }
                3 => {
                    ensure!(
                        n == 10573
                            && handshake == Some(16)
                            && source.is_some()
                            && integrity == Some(1),
                        "Enclave capture failed"
                    );
                    break;
                }
                _ => bail!("Unexpected guest RPC operation"),
            }
        }
        deadline.remaining()?;
        ensure!(p.try_wait()?.is_none(), "Guest session exited unexpectedly");
        runtime.frames += 1;
        runtime.handshake = handshake;
        runtime.finished = finished;
        source.ok_or_else(|| anyhow::anyhow!("Missing source"))
    }
}
pub(crate) fn capture(private: &Path) -> Result<Vec<u8>> {
    let deadline = Deadline::after(Duration::from_secs(12));
    CaptureSession::open(private, deadline)?.capture(deadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tls(fill: u8, length: usize) -> Vec<u8> {
        let mut packet = vec![0xb0];
        packet.extend_from_slice(&(length as u16).to_le_bytes());
        packet.push(packet.iter().fold(0_u8, |s, &v| s.wrapping_add(v)));
        packet.resize(length + 4, fill);
        packet
    }

    #[test]
    fn large_records_restart_stability_on_body_changes_or_invalid_samples() {
        let start = Instant::now();
        let mut records = Records::default();
        let a = tls(1, 10602);
        let b = tls(2, 10602); // Same envelope, different ciphertext.
        for (millis, packet) in [
            (0, Some(&a)),
            (29, Some(&b)),
            (58, None),
            (59, Some(&b)),
            (88, Some(&b)),
        ] {
            records
                .observe(
                    packet.map(Vec::as_slice),
                    start + Duration::from_millis(millis),
                )
                .unwrap();
            assert!(records.pending.is_empty());
        }
        records
            .observe(Some(&b), start + Duration::from_millis(89))
            .unwrap();
        assert_eq!(records.pending.pop_front().unwrap(), b[4..]);
        records
            .observe(Some(&b), start + Duration::from_secs(1))
            .unwrap();
        assert!(records.pending.is_empty());
    }

    #[test]
    fn short_records_and_config_ack_are_immediate_and_queue_overflow_fails() {
        let mut records = Records::default();
        let now = Instant::now();
        let config = encode(0x90, &[1, 1]).unwrap();
        records.observe(Some(&config), now).unwrap();
        assert!(records.configured);
        for value in 0..16 {
            records.observe(Some(&tls(value, 48)), now).unwrap();
        }
        assert!(records.observe(Some(&tls(17, 48)), now).is_err());
        assert_eq!(records.pending.len(), 16);
        assert_eq!(records.pending.front().unwrap(), &vec![0; 48]);
    }

    #[test]
    fn published_irq_packets_are_consumed_once_without_resampling_memory() {
        let mut records = Records::default();
        let now = Instant::now();
        let first = tls(1, 10602);
        let second = tls(2, 10602);
        records.observe_packet(Some(&first), now, true).unwrap();
        assert_eq!(records.pending.pop_front().unwrap(), first[4..]);
        records.observe_packet(None, now, true).unwrap();
        records.observe_packet(Some(&second), now, true).unwrap();
        assert_eq!(records.pending.pop_front().unwrap(), second[4..]);
        records.observe_packet(None, now, true).unwrap();
        assert!(records.pending.is_empty());
    }

    fn sleeping_guest() -> Guest {
        let guest = Guest(
            Command::new("/bin/sleep")
                .arg("2")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        nonblocking(guest.0.stdin.as_ref().unwrap()).unwrap();
        nonblocking(guest.0.stdout.as_ref().unwrap()).unwrap();
        guest
    }

    #[test]
    fn silent_guest_and_full_input_pipe_obey_deadlines() {
        let mut guest = sleeping_guest();
        let start = Instant::now();
        assert!(exact(&mut guest.0, 12, Deadline::after(Duration::from_millis(30))).is_err());
        assert!(
            respond(
                &mut guest.0,
                &vec![0; 1024 * 1024],
                Deadline::after(Duration::from_millis(30))
            )
            .is_err()
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn pipe_transport_handles_partial_reads_and_rejects_truncation() {
        let mut guest = Guest(
            Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        nonblocking(guest.0.stdin.as_ref().unwrap()).unwrap();
        nonblocking(guest.0.stdout.as_ref().unwrap()).unwrap();
        let deadline = Deadline::after(Duration::from_secs(1));
        respond(&mut guest.0, &[1, 2, 3], deadline).unwrap();
        guest.0.stdin.take();
        assert_eq!(exact(&mut guest.0, 2, deadline).unwrap(), [1, 2]);
        assert!(exact(&mut guest.0, 2, deadline).is_err());
    }
}
