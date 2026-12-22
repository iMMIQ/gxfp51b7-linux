# Changelog

## 0.7.0 — 2026-12-22

- **Hot-path Transport & Cold-Start Optimizations**:
  - Replaced 28 KiB full-mailbox polling with 4-byte frame-header probing (`codec::frame_header()` + `Mailbox::read_rx_frame()`) and pre-allocated kernel `rx_buf` in `kernel/gxfp51b7.c`, eliminating per-ioctl `kvmalloc`/`kvfree` and slashing MMIO reads during idle polling by >1000×.
  - Cached the boot-immutable 885-byte BIOS sealed container in process memory (`OnceLock`) to avoid redundant ACPI `_DSM` evaluations on every capture frame.
  - Added host-persisted SGX Launch Token RPC (`STOK`/`GTOK` stored at `/var/lib/gxfp51b7-vm/wbdi-launch.token`, backward compatible with v0.5/v0.6 guest images) plus standby `WBDI_Enclave` pre-loading in `guest/legacy_load.c` so captures skip per-frame `ECREATE`/`EADD`/`EINIT` and cold boots skip Intel Launch Enclave execution.
  - Tuned MicroVM fast-boot kernel parameters (`tsc=reliable no_timer_check noreplace-smp 8250.nr_uarts=1`) and faster `gzip -1` initramfs decompression in `guest/build-microvm.sh` (retaining SeaBIOS to lock `IA32_FEATURE_CONTROL` MSR for SGX1 guests).
- **Adaptive Recognition & Background Drift Calibration**:
  - Wired upstream ChicagoHS `templateStudy` adaptive learning (`append_study` up to 50 subtemplates + capacity-full `select_capacity_replacement`/`replace_study`) with root-private atomic sidecars (`/var/lib/gxfp51b7/studied/<sha256>.bin`, zero modifications to `fprintd`).
  - Added bounded EMA empty-sensor background drift calibration (`codec::adapt_background()`, clamped to ±250 counts around factory baseline) inside `gxfp_acquire()` to absorb thermal and skin-oil drift without baseline poisoning.
  - Shared prepared ChicagoHS probes across 1:N `identify` candidates that have identical `(background, calibration)` data, and refined retry feedback (`FP_DEVICE_RETRY_CENTER_FINGER` vs `FP_DEVICE_RETRY_GENERAL`).
- **Predictive Pre-warming & Modern KDE Plasma Support**:
  - Added `gxfp51b7 prewarm`, `gxfp51b7 watch-prewarm`, `data/gxfp51b7-prewarm.service` (listening to `org.freedesktop.login1` `Lock` and `PrepareForSleep` signals), and asynchronous post-resume pre-warming in `data/gxfp51b7-sleep` to combine 0 MiB idle RAM with instant wake-to-unlock responsiveness.
  - Added `plasmalogin` PAM target support (`gxfp51b7 pam enable|disable|status plasmalogin`) for KDE Plasma 6.6+ Plasma Login Manager, and expanded `gxfp51b7 doctor` diagnostics (`fast-boot`, `template-study`, standby enclave status).

## 0.6.0 — 2026-12-22

- Modernized the `libfprint-2` TOD driver (`fprint/gxfp51b7.c` and `src/ffi.rs`): added 1:N `identify` multi-finger support, unified GLib logging (`FP_COMPONENT` / `<fpi-log.h>` with Rust FFI log forwarding), `suspend`/`resume` action parking, `fpi_device_add_timeout()` lifecycle timers, and fixed an unspecified C argument evaluation-order bug in `gxfp_print_encode` during enrollment.
- Added `systemd` Socket Activation (`data/gxfp51b7-vm.socket`) and host-side idle auto-shutdown (`GXFP_VM_IDLE_SECS=300`) in `gxfp51b7 vm-exec` so the SGX MicroVM sleeps at 0 MiB RAM when idle and wakes on demand without touching the listening socket.
- Added a unified root-only ACPI/EC `platform_driver` (`kernel/gxfp51b7.c`, `kernel/gxfp51b7_uapi.h`, `MODULE_DEVICE_TABLE(acpi, ...)`, `/dev/gxfp51b7`) and `data/90-gxfp51b7.rules` udev rules, removing the need for `/proc/acpi/call` and `/dev/mem` while retaining automatic fallback to legacy `goodix_bios_read` + `acpi_call`.
- Added community-standard packaging and build support: `meson.build`, `meson_options.txt`, `data/gxfp51b7-sysusers.conf`, and Arch split-package `packaging/arch/PKGBUILD` (`gxfp51b7-tod` + `gxfp51b7-dkms`).
- Added an offline end-to-end `libfprint` TOD replay test (`tests/replay_test.c`, `tests/mock_transport.c`, `make replay-test`) exercising `probe`, `open`, `enroll` (×2), `verify` (+/-), `identify` (1:N +/-), and `suspend`/`resume` without hardware or root privileges.

## 0.5.0 — 2026-12-22

- Added a minimal read-only SGX MicroVM runtime (`guest/build-microvm.sh`, 192 MiB RAM, 1 vCPU, ~15.6 MB image, ~1s cold boot, zero network/SSH) communicating over `virtio-serial` (`/run/gxfp51b7-vm/rpc.sock`), while keeping automatic fallback to legacy Ubuntu SSH guests (enhanced with SSH `ControlMaster` multiplexing).
- Added hardware-verified SGX Launch Token caching and persistent `--daemon` mode (`FASYNC` zero-CPU idle sleep) in `guest/legacy_load.c` to eliminate per-frame Launch Enclave reloads.
- Removed `Before=display-manager.service` boot blocking and added a `systemd-sleep` resume recovery hook (`data/gxfp51b7-sleep`).
- Added `gxfp51b7 doctor` diagnostics, `gxfp51b7 upgrade` atomic upgrades with automatic backups, `/usr/local/bin/gxfp51b7` CLI symlink, online background recalibration, and `drop`/`contrast` metrics in `capture-check`.
- Expanded PAM management (`gxfp51b7 pam enable|disable|status [sddm|sudo|kde|polkit-1]`) with `max-tries=3`, logged sanitized capture/prepare failure reasons to `fprintd` stderr/journal, and fixed the verification lift-wait timeout calculation in `fprint/gxfp51b7.c`.

## 0.4.0 — 2026-12-22

- De-vendorized upstream ChicagoHS into a pinned Git submodule (`third_party/libfprint-goodix-spi @ 010a665f`) with linker `--gc-sections` dead-code elimination.
- Linked ChicagoHS and Rust `libgxfp.a` directly inside `libfprint-gxfp51b7.so`, removing the subprocess pipe worker protocol and multi-layer FFI bridge while preserving v0.3 private print compatibility.
- Consolidated the three-crate workspace into a single Rust crate and removed `ndarray`, `ndarray-npy`, `cc`, `pkg-config`, `numpy`, and `cryptography` dependencies.
- Slimmed `guest/legacy_load.c`, merged `tools/sgx_pe.py` into `tools/prepare_assets.py`, inlined QEMU `ExecStart` in `gxfp51b7-vm.service`, and removed redundant probes and Python reference duplicates.

## 0.3.0 — 2026-10-08

- Consolidated authentication on ChicagoHS, libfprint TOD and standard fprintd/PAM.
- Removed affine NCC, RootSIFT, the custom PAM crate and duplicated research tooling.
- Added independent background calibration and standard PAM commissioning.
- Pinned Rust 1.99.0 and aligned Rust, C and Python quality checks with CI.
- Hardened worker events and added malformed-stream/cancellation tests.

## 0.2.0 — 2026-10-08

- Introduced the Rust capture worker and guided 12-position ChicagoHS enrollment.
- Integrated standard fprintd and validated actual SDDM authentication/account checks.

## 0.1.0 — 2026-10-08

Initial public-source preparation for GXFP51B7 Linux support.

- ACPI mailbox transport, read-only BIOS helper and guest-isolated signed-enclave capture.
- 80×64 image decoder and bounded affine NCC matcher.
- Optional SDDM PAM branch with timeout and password fallback.
- Parameterized private-bundle installation, local enrollment, live validation and rollback tools.
- English/Chinese README, reproduction/design/security documentation and offline CI.

Hardware results apply to the original deployment. Clean-installation qualification of the generalized tooling is the next validation step.
