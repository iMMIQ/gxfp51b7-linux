# Changelog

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
