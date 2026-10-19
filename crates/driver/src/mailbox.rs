// SPDX-License-Identifier: LGPL-3.0-or-later
use super::timing::{Backoff, Deadline};
use anyhow::{Result, ensure};
use gxfp_core::protocol::{self, encode};
use memmap2::{MmapOptions, MmapRaw};
use nix::fcntl::{Flock, FlockArg};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use std::{
    cell::Cell,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    ptr,
    time::Duration,
};

pub(crate) const SIZE: usize = 0x8000;
pub(crate) const RX: usize = 0x1000;
#[derive(Clone, Copy, serde::Serialize)]
pub(crate) struct TransportStats {
    pub(crate) backend: &'static str,
    pub(crate) read_calls: u64,
    pub(crate) read_bytes: u64,
    pub(crate) doorbells: u64,
}

// Re-read the header after copying the body. This detects a changed envelope,
// not arbitrary body tearing: large-record stability and enclave validation
// remain mandatory. Always read the body even if a previous header was equal.
fn read_packet(
    mut snapshot: impl FnMut(usize, usize) -> Result<Vec<u8>>,
) -> Result<Option<Vec<u8>>> {
    let header: [u8; 4] = snapshot(RX, 4)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("Short mailbox header"))?;
    let Some(length) = protocol::packet_len(&header, SIZE - RX) else {
        return Ok(None);
    };
    let body = snapshot(RX + 4, length - 4)?;
    ensure!(body.len() == length - 4, "Short mailbox body");
    if snapshot(RX, 4)? != header {
        return Ok(None);
    }
    let mut packet = Vec::with_capacity(length);
    packet.extend_from_slice(&header);
    packet.extend_from_slice(&body);
    Ok(Some(packet))
}

enum Transport {
    Mapped(MmapRaw),
    Interrupt(File),
}
pub(crate) struct Mailbox {
    transport: Transport,
    _lock: Flock<File>,
    read_calls: Cell<u64>,
    read_bytes: Cell<u64>,
    doorbells: Cell<u64>,
}
impl Mailbox {
    pub(crate) fn open() -> Result<Self> {
        super::security::root()?;
        ensure!(
            fs::read_to_string("/sys/class/dmi/id/sys_vendor")?.trim() == "HUAWEI"
                && fs::read_to_string("/sys/class/dmi/id/product_name")?.trim() == "MACHC-WAX9",
            "Unsupported machine"
        );
        ensure!(
            std::path::Path::new("/sys/bus/acpi/devices/GXFP51B7:00").exists(),
            "GXFP51B7 absent"
        );
        ensure!(
            fs::read_to_string("/proc/iomem")?.lines().any(|line| {
                line.split_once(':').is_some_and(|(a, b)| {
                    a.trim() == "40200000-40207fff" && b.trim() == "GXFP51B7:00"
                })
            }),
            "Reserved mailbox missing"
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
        let transport = if std::path::Path::new("/dev/gxfp51b7").exists() {
            let path = std::path::Path::new("/dev/gxfp51b7");
            super::security::trusted(path)?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
                .open(path)?;
            ensure!(
                file.metadata()?.file_type().is_char_device(),
                "IRQ transport must be a device"
            );
            Transport::Interrupt(file)
        } else {
            ensure!(
                !std::path::Path::new("/sys/bus/platform/devices/GXFP51B7:00/driver").exists(),
                "A sensor driver is bound without its IRQ transport"
            );
            ensure!(
                std::path::Path::new("/proc/acpi/call").exists(),
                "acpi_call unavailable"
            );
            let memory = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(nix::libc::O_SYNC)
                .open("/dev/mem")?;
            // Platform/resource checks select this exact reserved EC range.
            // MmapRaw exposes pointers, allowing volatile I/O without Rust slices.
            let map = MmapOptions::new()
                .offset(0x40200000)
                .len(SIZE)
                .map_raw(&memory)?;
            Transport::Mapped(map)
        };
        Ok(Self {
            transport,
            _lock: lock,
            read_calls: Cell::new(0),
            read_bytes: Cell::new(0),
            doorbells: Cell::new(0),
        })
    }
    pub(crate) fn stats(&self) -> TransportStats {
        TransportStats {
            backend: if self.published_packets() {
                "irq"
            } else {
                "mapped"
            },
            read_calls: self.read_calls.get(),
            read_bytes: self.read_bytes.get(),
            doorbells: self.doorbells.get(),
        }
    }
    pub(crate) fn packet(&self) -> Result<Option<Vec<u8>>> {
        match &self.transport {
            Transport::Mapped(_) => read_packet(|offset, len| self.snapshot(offset, len)),
            Transport::Interrupt(file) => {
                let mut packet = vec![0; SIZE - RX];
                self.read_calls.set(self.read_calls.get().saturating_add(1));
                match (&*file).read(&mut packet) {
                    Ok(0) => anyhow::bail!("IRQ transport closed"),
                    Ok(count) => {
                        packet.truncate(count);
                        ensure!(
                            count >= 4
                                && protocol::packet_len(packet[..4].try_into()?, SIZE - RX)
                                    == Some(count),
                            "Invalid IRQ packet envelope"
                        );
                        self.read_bytes
                            .set(self.read_bytes.get().saturating_add(count as u64));
                        Ok(Some(packet))
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        Ok(None)
                    }
                    Err(error) => Err(error.into()),
                }
            }
        }
    }
    pub(crate) fn published_packets(&self) -> bool {
        matches!(self.transport, Transport::Interrupt(_))
    }
    pub(crate) fn wait(&self, deadline: Deadline, delay: Duration) -> Result<()> {
        let Transport::Interrupt(file) = &self.transport else {
            return deadline.sleep(delay);
        };
        let mut descriptors = [PollFd::new(file.as_fd(), PollFlags::POLLIN)];
        match poll(
            &mut descriptors,
            PollTimeout::try_from(deadline.remaining()?.min(delay))?,
        ) {
            Ok(_) | Err(nix::errno::Errno::EINTR) => {
                deadline.remaining()?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }
    pub(crate) fn snapshot(&self, offset: usize, len: usize) -> Result<Vec<u8>> {
        ensure!(
            offset <= SIZE && len <= SIZE - offset,
            "Read outside mailbox"
        );
        let Transport::Mapped(map) = &self.transport else {
            anyhow::bail!("IRQ transport has no userspace memory mapping");
        };
        self.read_calls.set(self.read_calls.get().saturating_add(1));
        self.read_bytes
            .set(self.read_bytes.get().saturating_add(len as u64));
        // SAFETY: byte-aligned offsets stay within the checked mapping. Volatile
        // reads observe EC updates; packet stability is checked by the caller.
        Ok((offset..offset + len)
            .map(|i| unsafe { ptr::read_volatile(map.as_ptr().add(i)) })
            .collect())
    }
    pub(crate) fn send(&mut self, packet: &[u8], deadline: Deadline) -> Result<()> {
        deadline.remaining()?;
        ensure!(packet.len() <= RX, "Transmit outside mailbox");
        if let Transport::Interrupt(file) = &self.transport {
            ensure!(
                (&*file).write(packet)? == packet.len(),
                "Short IRQ transport write"
            );
            self.doorbells.set(self.doorbells.get().saturating_add(1));
            deadline.remaining()?;
            return Ok(());
        }
        let Transport::Mapped(map) = &self.transport else {
            unreachable!()
        };
        for (i, &value) in packet.iter().enumerate() {
            // SAFETY: validated TX bounds and exclusive host lock; device memory
            // has byte access semantics and is not exposed as a Rust slice.
            unsafe { ptr::write_volatile(map.as_mut_ptr().add(i), value) };
        }
        self.doorbell()?;
        deadline.remaining()?;
        Ok(())
    }
    fn doorbell(&self) -> Result<()> {
        self.doorbells.set(self.doorbells.get().saturating_add(1));
        fs::write(
            "/proc/acpi/call",
            r"\_SB.SPBA._DSM b8ab658cc79449348a8bb961209db59e5 0 2 {}",
        )?;
        let result = fs::read_to_string("/proc/acpi/call")?;
        ensure!(!result.starts_with("Error"), "ACPI doorbell failed");
        Ok(())
    }
    pub(crate) fn tls_hello(&mut self, deadline: Deadline) -> Result<Vec<u8>> {
        let deadline = deadline.capped(Duration::from_secs(2));
        deadline.remaining()?;
        let before = self.packet()?;
        self.send(&encode(0xd0, &[0, 0])?, deadline)?;
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        loop {
            deadline.remaining()?;
            let raw = self.packet()?;
            if raw != before
                && let Some(raw) = raw
                && let Some(record) = protocol::tls_record(&raw)
                && record.len() >= 48
                && record[0] == 22
                && record[5] == 1
            {
                return Ok(raw);
            }
            self.wait(deadline, backoff.delay(false))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(fill: u8, length: usize) -> Vec<u8> {
        let mut result = vec![0xb0];
        result.extend_from_slice(&(length as u16).to_le_bytes());
        result.push(result.iter().fold(0_u8, |s, &v| s.wrapping_add(v)));
        result.resize(length + 4, fill);
        result
    }

    #[test]
    fn reads_only_the_declared_packet_and_observes_same_header_updates() {
        for fill in [1, 2] {
            let source = packet(fill, 10602);
            let mut reads = Vec::new();
            let result = read_packet(|offset, length| {
                reads.push((offset, length));
                Ok(source[offset - RX..offset - RX + length].to_vec())
            })
            .unwrap()
            .unwrap();
            assert_eq!(result, source);
            assert_eq!(reads, [(RX, 4), (RX + 4, 10602), (RX, 4)]);
        }
    }

    #[test]
    fn invalid_or_oversized_headers_do_not_trigger_body_reads() {
        for header in [[0; 4], [0xb0, 255, 255, 0xae], [0xb0, 5, 0, 0]] {
            let mut calls = 0;
            assert!(
                read_packet(|_, length| {
                    calls += 1;
                    assert_eq!(length, 4);
                    Ok(header.to_vec())
                })
                .unwrap()
                .is_none()
            );
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn rejects_changed_envelopes_and_truncated_reads() {
        let source = packet(1, 20);
        let mut calls = 0;
        assert!(
            read_packet(|offset, length| {
                calls += 1;
                if calls == 3 {
                    Ok(packet(1, 21)[..4].to_vec())
                } else {
                    Ok(source[offset - RX..offset - RX + length].to_vec())
                }
            })
            .unwrap()
            .is_none()
        );
        assert!(read_packet(|_, _| Ok(vec![0; 3])).is_err());
        assert!(read_packet(|_, length| Ok(source[..length.min(4)].to_vec())).is_err());
    }
}
