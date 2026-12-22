#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Verify pinned vendor DLLs, reconstruct SGXS enclaves and export private assets."""

import argparse
import hashlib
import json
from pathlib import Path
import struct

PAGE = 4096
GF_HASH = "d98e873e02b00d03d90ccdd78ac69624676a6b9c3662ce66dfca220551b675cd"
WBDI_HASH = "8811f32411a236b28c61a0f0d9c134c42357e0dcddd71c2c324873e9219618b4"
LE_HASH = "77a293796bf44cfd39f3b416a9569ac1b424094b3e59eea41af772a3de7a92f6"
CFG_HASH = "5732193758646a9a6baf81e305ee613db34442170b1db4927dd5698846ed3fa4"


def align(n):
    return (n + PAGE - 1) & -PAGE


def reconstruct_sgxs(path):
    import pefile

    raw = Path(path).read_bytes()
    pe = pefile.PE(data=raw)
    if pe.FILE_HEADER.Machine != 0x8664 or pe.OPTIONAL_HEADER.Magic != 0x20B:
        raise ValueError("Requires a 64-bit Intel PE enclave")
    meta_secs = [s for s in pe.sections if s.Name.rstrip(b"\0") == b"sgxmeta"]
    if len(meta_secs) != 1:
        raise ValueError("Expected one sgxmeta section")
    meta = meta_secs[0].get_data()
    fields = struct.unpack_from("<13I", meta)
    if fields[:4] != (0x635D0E4C, 0x86A80294, 2, 1) or fields[4] != 1876:
        raise ValueError("Unsupported SGX metadata layout")
    threads, policy, nssa, ssa_frame, stack, heap = fields[5:11]
    if not 0 < threads <= 64 or nssa != 2 or ssa_frame != 1 or not 0 < stack <= 0x1000000:
        raise ValueError("Unsupported enclave layout")
    sig = meta[68:1876]
    sections = [s for s in pe.sections if s is not meta_secs[0]]
    heap_off = max(s.VirtualAddress + align(s.Misc_VirtualSize) for s in sections)
    tcs_start = heap_off + align(heap) + 0x10000
    tls_dir = pe.DIRECTORY_ENTRY_TLS.struct
    tls_rva = tls_dir.StartAddressOfRawData - pe.OPTIONAL_HEADER.ImageBase
    tls_raw_size = tls_dir.EndAddressOfRawData - tls_dir.StartAddressOfRawData
    tls_size = align(tls_raw_size + tls_dir.SizeOfZeroFill)
    ssa_rel = PAGE + tls_size + 0x10000
    stack_rel = ssa_rel + nssa * PAGE + 0x10000
    thread_size = stack_rel + align(stack)
    enclave_size = 1 << (tcs_start + threads * thread_size - 1).bit_length()

    tls = bytearray(pe.get_data(tls_rva, tls_raw_size))
    struct.pack_into(
        "<5Q", tls, 8, thread_size, thread_size, stack_rel, ssa_rel, ssa_rel + PAGE - 184
    )
    struct.pack_into("<Q", tls, 48, PAGE)
    tls[56] = policy
    struct.pack_into("<QQ", tls, 64, heap_off, enclave_size)
    struct.pack_into("<QII", tls, 88, 0x1030, 1, align(heap))

    relocs = {e.rva // PAGE for b in pe.DIRECTORY_ENTRY_BASERELOC for e in b.entries if e.type}
    header = bytearray(raw[: pe.OPTIONAL_HEADER.SizeOfHeaders])
    struct.pack_into("<I", header, pe.OPTIONAL_HEADER.get_field_absolute_offset("CheckSum"), 0)
    struct.pack_into("<II", header, pe.OPTIONAL_HEADER.DATA_DIRECTORY[4].get_file_offset(), 0, 0)
    pages = [(0, 0x201, True, bytes(header).ljust(PAGE, b"\0")[:PAGE])]

    for sec in sections:
        c = sec.Characteristics
        flags = 0x200 | ((c >> 30) & 1) | (((c >> 31) & 1) << 1) | (((c >> 29) & 1) << 2)
        data = bytearray(sec.get_data().ljust(align(sec.Misc_VirtualSize), b"\0"))
        if sec.VirtualAddress <= tls_rva < sec.VirtualAddress + sec.Misc_VirtualSize:
            start = tls_rva - sec.VirtualAddress
            data[start : start + len(tls)] = tls
        for off in range(0, align(sec.Misc_VirtualSize), PAGE):
            rva = sec.VirtualAddress + off
            pages.append(
                (
                    rva,
                    flags | (2 if rva // PAGE in relocs else 0),
                    True,
                    bytes(data[off : off + PAGE]),
                )
            )
    for off in range(0, align(heap), PAGE):
        pages.append((heap_off + off, 0x203, False, bytes(PAGE)))

    entry = next(s.address for s in pe.DIRECTORY_ENTRY_EXPORT.symbols if s.name == b"enclave_entry")
    for i in range(threads):
        rva = tcs_start + i * thread_size
        tcs = bytearray(PAGE)
        struct.pack_into(
            "<QQQIIQQQQII",
            tcs,
            0,
            0,
            0,
            rva + ssa_rel,
            0,
            nssa,
            entry,
            0,
            rva + PAGE,
            rva + PAGE,
            4095,
            4095,
        )
        pages.append((rva, 0x100, True, bytes(tcs)))
        for off in range(0, tls_size, PAGE):
            pages.append((rva + PAGE + off, 0x203, True, bytes(PAGE)))
        for j in range(nssa):
            pages.append((rva + ssa_rel + j * PAGE, 0x203, True, bytes(PAGE)))
        for off in range(0, align(stack), PAGE):
            pages.append((rva + stack_rel + off, 0x203, True, b"\xcc" * PAGE))

    sgxs = bytearray(b"ECREATE\0" + struct.pack("<IQ", ssa_frame, enclave_size) + bytes(44))
    for rva, flags, measured, data in pages:
        sgxs += b"EADD\0\0\0\0" + struct.pack("<QQ", rva, flags) + bytes(40)
        if measured:
            for off in range(0, PAGE, 256):
                sgxs += (
                    b"EEXTEND\0" + struct.pack("<Q", rva + off) + bytes(48) + data[off : off + 256]
                )
    if hashlib.sha256(sgxs).digest() != sig[960:992]:
        raise ValueError("Reconstructed SGXS measurement does not match SIGSTRUCT")
    return bytes(sgxs), sig


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("goodix", "intel", "output"):
        parser.add_argument("--" + arg, type=Path, required=True)
    args = parser.parse_args()
    import pefile

    output = args.output.resolve()
    repo = Path(__file__).resolve().parents[1]
    if output == repo or repo in output.parents or output.exists():
        parser.error("Output must be a new directory outside the repository")
    paths = [
        (args.goodix / "gfspi.dll", GF_HASH),
        (args.goodix / "WBDI_Enclave.signed.dll", WBDI_HASH),
        (args.intel / "le.signed.dll", LE_HASH),
    ]
    for path, expected in paths:
        if hashlib.sha256(path.read_bytes()).hexdigest() != expected:
            raise ValueError("Unsupported vendor version: " + path.name)
    config = bytearray(pefile.PE(str(paths[0][0])).get_data(0x93510 + 12 * 256, 256))
    checksum = (-sum(struct.unpack("<127H", config[:254])) - 0xA5A5) & 0xFFFF
    config[254:] = struct.pack("<H", checksum)
    if hashlib.sha256(config).hexdigest() != CFG_HASH:
        raise ValueError("Unsupported sensor configuration")
    le_sgxs, _ = reconstruct_sgxs(paths[2][0])
    wbdi_sgxs, wbdi_sig = reconstruct_sgxs(paths[1][0])
    assets = {
        "chicago-default-config.bin": bytes(config),
        "white_list_cert.bin": (args.intel / "white_list_cert.bin").read_bytes(),
        "le.production.sigstruct": (args.intel / "le_prod_css.bin").read_bytes(),
        "le.signed.sgxs": le_sgxs,
        "WBDI_Enclave.signed.sgxs": wbdi_sgxs,
        "WBDI_Enclave.signed.sigstruct": wbdi_sig,
    }
    output.mkdir(mode=0o700, parents=True)
    for name, data in assets.items():
        (output / name).write_bytes(data)
        (output / name).chmod(0o600)
    manifest = {k: hashlib.sha256(v).hexdigest() for k, v in assets.items()}
    (output / "assets.json").write_text(json.dumps(manifest, indent=2) + "\n")
    (output / "assets.json").chmod(0o600)
    print("Verified vendor assets exported.")


if __name__ == "__main__":
    main()
