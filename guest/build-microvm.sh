#!/bin/bash
# SPDX-License-Identifier: LGPL-3.0-or-later
# Build a minimal read-only SGX MicroVM (vmlinuz + initramfs.cpio.gz, ~15 MB on disk,
# 192 MiB RAM, ~1-2s boot, virtio-serial RPC) from an existing Ubuntu SGX guest or local assets.
set -euo pipefail

usage() {
    cat <<'EOF'
Usage:
  sudo guest/build-microvm.sh --from-running-vm [--out /var/lib/gxfp51b7-vm]
  sudo guest/build-microvm.sh --assets-dir DIR  [--out /var/lib/gxfp51b7-vm]

Options:
  --from-running-vm  Build static legacy_load and extract kernel + modules + busybox
                     from the currently running legacy Ubuntu SGX guest over loopback SSH.
  --assets-dir DIR   Use pre-extracted DIR containing vmlinuz, legacy_load (static),
                     busybox (static), gxfp51b7-isgx.ko, fscache.ko, 9pnet.ko,
                     9pnet_virtio.ko, and 9p.ko.
  --out DIR          Destination directory (default: /var/lib/gxfp51b7-vm).
EOF
}

MODE=""
ASSETS_DIR=""
OUT_DIR="/var/lib/gxfp51b7-vm"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

while [ $# -gt 0 ]; do
    case "$1" in
        --from-running-vm) MODE="vm"; shift ;;
        --assets-dir) MODE="dir"; ASSETS_DIR="${2:?missing path}"; shift 2 ;;
        --out) OUT_DIR="${2:?missing path}"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
done

[ -n "$MODE" ] || { usage >&2; exit 2; }
[ "$(id -u)" -eq 0 ] || { echo "Run as root" >&2; exit 1; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
STAGE="$WORK/assets"
ROOTFS="$WORK/rootfs"
mkdir -p "$STAGE" "$ROOTFS"/{bin,dev,lib/modules,mnt/research,proc,run,sys}

if [ "$MODE" = "vm" ]; then
    PRIVATE="/usr/local/lib/gxfp51b7/guest-private"
    [ -d "$PRIVATE" ] || PRIVATE="/usr/local/lib/gxfp51b7/work/research/sgx-vm"
    SSH_OPTS=(
        -o BatchMode=yes -o StrictHostKeyChecking=yes -o IdentitiesOnly=yes
        -o IdentityAgent=none -o ForwardAgent=no -o ConnectTimeout=5
        -o "UserKnownHostsFile=$PRIVATE/known_hosts"
        -i "$PRIVATE/id_ed25519" -p 2228
    )
    echo "Building static legacy_load and extracting kernel/modules from running guest..."
    ssh "${SSH_OPTS[@]}" ubuntu@127.0.0.1 'rm -rf /tmp/gxfp-micro && mkdir -p /tmp/gxfp-micro'
    tar -C "$SCRIPT_DIR" -cf - legacy_load.c enter.S Makefile \
        | ssh "${SSH_OPTS[@]}" ubuntu@127.0.0.1 'tar -C /tmp/gxfp-micro -xf -'
    ssh "${SSH_OPTS[@]}" ubuntu@127.0.0.1 '
        set -eu
        cd /tmp/gxfp-micro
        make SGX_DRIVER=/home/ubuntu/legacy-driver STATIC=1 legacy_load
        KVER="$(uname -r)"
        sudo cp "/boot/vmlinuz-$KVER" /tmp/gxfp-micro/vmlinuz
        sudo chmod 0644 /tmp/gxfp-micro/vmlinuz
        cp /usr/bin/busybox /tmp/gxfp-micro/busybox
        cp "/lib/modules/$KVER/extra/gxfp51b7-isgx.ko" /tmp/gxfp-micro/
        cp "/lib/modules/$KVER/kernel/fs/fscache/fscache.ko" /tmp/gxfp-micro/
        cp "/lib/modules/$KVER/kernel/net/9p/9pnet.ko" /tmp/gxfp-micro/
        cp "/lib/modules/$KVER/kernel/net/9p/9pnet_virtio.ko" /tmp/gxfp-micro/
        cp "/lib/modules/$KVER/kernel/fs/9p/9p.ko" /tmp/gxfp-micro/
    '
    ssh "${SSH_OPTS[@]}" ubuntu@127.0.0.1 '
        tar -C /tmp/gxfp-micro -cf - \
            vmlinuz legacy_load busybox \
            gxfp51b7-isgx.ko fscache.ko 9pnet.ko 9pnet_virtio.ko 9p.ko
    ' | tar -C "$STAGE" -xf -
    ssh "${SSH_OPTS[@]}" ubuntu@127.0.0.1 'rm -rf /tmp/gxfp-micro'
else
    for f in vmlinuz legacy_load busybox gxfp51b7-isgx.ko fscache.ko 9pnet.ko 9pnet_virtio.ko 9p.ko; do
        cp "$ASSETS_DIR/$f" "$STAGE/$f"
    done
fi

for bin in legacy_load busybox; do
    if ldd "$STAGE/$bin" >/dev/null 2>&1; then
        echo "Expected static binary: $bin" >&2
        exit 1
    fi
done

install -m 0755 "$STAGE/busybox" "$ROOTFS/bin/busybox"
install -m 0755 "$STAGE/legacy_load" "$ROOTFS/bin/legacy_load"
for m in gxfp51b7-isgx.ko fscache.ko 9pnet.ko 9pnet_virtio.ko 9p.ko; do
    install -m 0644 "$STAGE/$m" "$ROOTFS/lib/modules/$m"
done

cat > "$ROOTFS/init" <<'EOF'
#!/bin/busybox sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
/bin/busybox mount -o remount,exec /dev
/bin/busybox mount -t tmpfs -o mode=0755 tmpfs /run
/bin/busybox mkdir -p /mnt/research
for m in gxfp51b7-isgx.ko fscache.ko 9pnet.ko 9pnet_virtio.ko 9p.ko; do
    /bin/busybox insmod "/lib/modules/$m" || echo "gxfp51b7-init: insmod $m failed"
done
/bin/busybox mount -t 9p -o trans=virtio,version=9p2000.L,msize=262144,cache=loose,ro research /mnt/research
echo "GXFP51B7 MicroVM init ready"
PORT=""
for p in /sys/class/virtio-ports/*; do
    if [ -f "$p/name" ] && [ "$(/bin/busybox cat "$p/name")" = "gxfp51b7.rpc" ]; then
        PORT="/dev/$(/bin/busybox basename "$p")"
        break
    fi
done
echo "gxfp51b7-init: rpc port=${PORT:-none} virtio-ports=$(/bin/busybox ls /sys/class/virtio-ports 2>/dev/null || echo none)"
[ -n "$PORT" ] || PORT="/dev/vport0p1"
while true; do
    /bin/legacy_load --daemon "$PORT" \
        /mnt/research/sgxs/le.signed.sgxs \
        /mnt/research/sgxs/le.production.sigstruct \
        /mnt/research/windows-psw218/white_list_cert.bin \
        /mnt/research/sgxs/WBDI_Enclave.signed.sigstruct \
        /mnt/research/sgxs/WBDI_Enclave.signed.sgxs
    /bin/busybox sleep 1
done
EOF
chmod 0755 "$ROOTFS/init"

(cd "$ROOTFS" && find . -print0 | cpio --null -o --format=newc --owner=0:0 2>/dev/null | gzip -9 > "$WORK/initramfs.cpio.gz")

mkdir -p "$OUT_DIR"
install -m 0640 "$STAGE/vmlinuz" "$OUT_DIR/vmlinuz.new"
install -m 0640 "$WORK/initramfs.cpio.gz" "$OUT_DIR/initramfs.cpio.gz.new"
if id gxfpvm >/dev/null 2>&1; then
    chown gxfpvm:gxfpvm "$OUT_DIR/vmlinuz.new" "$OUT_DIR/initramfs.cpio.gz.new"
fi
mv -f "$OUT_DIR/vmlinuz.new" "$OUT_DIR/vmlinuz"
mv -f "$OUT_DIR/initramfs.cpio.gz.new" "$OUT_DIR/initramfs.cpio.gz"

echo "MicroVM ready:"
ls -lh "$OUT_DIR/vmlinuz" "$OUT_DIR/initramfs.cpio.gz"
echo "Restart gxfp51b7-vm.service to switch to 192 MiB MicroVM."
