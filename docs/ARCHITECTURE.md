# Architecture and protocol

## Data path

```mermaid
flowchart LR
  S[GXFP51B7 / EC] <-->|ACPI mailbox, TLS records| H[Rust capture bridge]
  B[BIOS sealed container] --> H
  H <-->|virtio-serial RPC (or SSH fallback)| G[Same-machine KVM MicroVM]
  G --> E[Original signed Intel / Goodix enclaves]
  H -->|CRC-validated source| D[80 × 64 decoder]
  D --> M[ChicagoHS matcher]
  T[Private fprintd print] --> M
  M --> F[libfprint TOD / fprintd]
  F --> P[Standard pam_fprintd]
  P --> L[SDDM / password fallback]
```

The original enclave unseals the communication key on the same physical SGX
platform. The guest provides the signed enclave's compatible launch environment.

## Hardware and framing

ACPI device `GXFP51B7:00` uses namespace `\_SB.SPBA`. The reserved host mailbox
starts at `0x40200000`, spans `0x8000` bytes and has receive offset `0x1000`.
DSM GUID `cc58b68a-4479-4893-a8bb-961209db59e5`, revision 0, function 1 returns
the sealed container; function 2 rings the EC doorbell. The unified ACPI/EC
platform driver (`kernel/gxfp51b7.c`, matched via `MODULE_DEVICE_TABLE(acpi, ...)`)
validates DMI identity and resource bounds, maps the mailbox inside the kernel,
and exposes a root-only (`0600`, `CAP_SYS_ADMIN`) `/dev/gxfp51b7` device with
read-only DSM-1 `read()` and bounded mailbox `ioctl`s (`kernel/gxfp51b7_uapi.h`),
eliminating `/proc/acpi/call` and `/dev/mem`. When `/dev/gxfp51b7` is absent,
Rust falls back to the legacy `/dev/goodix_bios_sealed` + `/dev/mem` +
`/proc/acpi/call` path.

Rust validates the DMI model, ACPI resource and reserved mapping before acquiring
an exclusive root-owned capture lock. The lock name remains compatible with the
commissioned deployment. The guest RPC uses three little-endian 32-bit words:
magic `0x43505247`, operation and length/status. Both directions have bounded
record sizes and capture deadlines. Large mailbox records must remain stable for
30 milliseconds before consumption.

TLS uses the observed TLS 1.2 `PSK-AES128-CBC-SHA256` suite. The host forwards
records and the original enclave performs cryptographic verification. The
256-byte volatile sensor configuration requires acknowledgement `90 / 01 01`
before capture `20 / 01 00`. The enclave's final integrity result and original
component CRC success are required before decoding.

## Image and enrollment

The exported image source is 10560 bytes: 80 column slots of 132 bytes, each
containing 96 packed 12-bit pixel bytes and 36 zero-padding bytes. Four pixels
occupy six bytes. The decoder verifies padding and produces 5120 row-major
pixels. A compact 7680-byte representation supports synthetic tests.

Presence quality measures mean background drop and ridge contrast after upper
row and column medians are removed. Contact requires drop at least 900 and
contrast at least 40. Complete lift requires drop below 300 and contrast below 20.
The initial commissioning background resides in `background.json`; a
background-only NPZ reader supports previously commissioned installations.

The pinned upstream ChicagoHS algorithm supplies calibration, preprocessing,
features, enrollment-position policy, type-24 matching, and adaptive
`templateStudy` learning (expanding galleries from 12 up to 50 subtemplates,
with redundancy-based slot replacement once full). Enrollment refreshes the
background after confirming an empty sensor and accepts 12 positions, bounded
to 50 attempts and ten minutes. Verification and 1:N identification use upstream
selector 207, share prepared probes across candidates with matching
background/calibration, and atomically persist eligible `templateStudy` updates
under `/var/lib/gxfp51b7/studied/<sha256>.bin` keyed by the immutable base
print in `fprintd`. During finger-wait acquisition, bounded EMA background
adaptation absorbs empty-sensor thermal/oil drift within ±250 counts of the
enrolled baseline.

## Libraries and boundaries

The single Rust crate `gxfp` (`src/`) builds both the static library `libgxfp.a`
linked directly into `libfprint-gxfp51b7.so` and the administration binary `gxfp51b7`.
Upstream ChicagoHS lives in the pinned submodule `third_party/libfprint-goodix-spi`
and is linked directly with `--gc-sections`.

| Library | Responsibility |
| --- | --- |
| clap, serde, serde_json | CLI commands, configuration and v1 print encoding |
| nix, memmap2, wait-timeout | Privileges, volatile mailbox mapping and deadlines |
| tempfile, sha2 | Atomic private writes and commissioning digests |
| GLib/GIO, libfprint TOD | In-process ChicagoHS glue and fingerprint device API |
| fprintd, Linux-PAM | Standard print storage, authorization and login integration |

The C TOD adapter (`fprint/gxfp51b7.c`) links ChicagoHS and `libgxfp.a` directly
in-process via five C-ABI calls (`src/ffi.rs`), implementing `enroll`, `verify`,
1:N `identify`, `cancel`, and `suspend`/`resume`. It uses `<fpi-log.h>`
(`G_LOG_DOMAIN="libfprint-gxfp51b7"`), forwards Rust diagnostic logs through
`gxfp_set_logger`, binds action deadlines via `fpi_device_add_timeout()`
(30 seconds for verification/identification and 660 seconds for enrollment),
and parks completion cleanly across suspend/resume.

The real EC sensor is discovered through the fixed environment value
`FP_GXFP51B7_DEVICE=/dev/gxfp51b7` (or legacy `/dev/goodix_bios_sealed`). This
uses libfprint's virtual discovery entry because its native udev paths cover USB,
spidev and hidraw, while `data/90-gxfp51b7.rules` manages `/dev/gxfp51b7`
permissions and systemd tagging. When activated through `gxfp51b7-vm.socket`,
`gxfp51b7 vm-exec` launches the 192 MiB MicroVM with `qboot.rom` (when
available) over a private tmpdir socket, syncs the host-persisted 304-byte SGX
Launch Token (`STOK`/`GTOK`) so the guest pre-loads a standby `WBDI_Enclave`
without running Intel's Launch Enclave on cold boot, proxies requests cleanly,
and powers the VM down after `GXFP_VM_IDLE_SECS` (default 300s) for 0 MiB idle
memory. Optional `gxfp51b7-prewarm.service` and `data/gxfp51b7-sleep` listen
for lock/resume signals to warm the MicroVM before finger contact.

## Authentication and commissioning

The worker checks the root-owned enabled configuration, exact local username/UID
and unlocked account password. The standard PAM module used by commissioning
must match the module selected for SDDM. Commissioning checks an empty sensor,
the enrolled finger and three different fingers. Its digest binds configuration,
background, executable, adapter, PAM module, probes and fprintd prints.

SDDM shell, nologin, environment and faillock checks precede the fingerprint
branch. A successful fingerprint invokes `pam_faillock authsucc`; a failed branch
continues to the original password path and normal account/session includes.

The QEMU service uses a dedicated non-root account, restricted devices and a
read-only vendor share. SSH pins the guest host key and uses a dedicated identity.
Root helpers and the fprintd service disable core dumps. The trusted computing
base includes host root, the reviewed guest and ChicagoHS. See
[security scope](../SECURITY.md) and [validation](VALIDATION.md).
