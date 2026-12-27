#!/usr/bin/env bash
# Build AlmaLinux 10 Kickstart installer ISO with embedded pertisk-vms RPM.
# Usage: ./scripts/build-alma-iso.sh [VERSION]
#        make release-alma-iso VERSION=0.1.0
#
# Requires: Linux x86_64, lorax (mkksiso), rpm-build, cargo, npm.
# Downloads AlmaLinux 10.2 boot ISO on first run (override with PERTISK_ALMA_ISO).
#
# Default base is the ~1 GiB network boot.iso (needs net during Anaconda).
# For offline installs with enough disk (~12 GiB free), use the DVD:
#   PERTISK_ALMA_ISO_URL=https://repo.almalinux.org/almalinux/10/isos/x86_64/AlmaLinux-10.2-x86_64-dvd.iso \
#     make release-alma-iso VERSION=0.1.0
# and switch kickstart url/repo → cdrom.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
RELEASE_DIR="$ROOT/release"
CACHE="${PERTISK_HOME:-$HOME/.pertisk}/images"
KS="$ROOT/packaging/kickstart/pertisk-node.ks"
VERSION="${1:-${PERTISK_VERSION:-}}"

# AlmaLinux 10 boot (x86_64) — small; packages pulled over the network at install.
# Mirror listing: https://repo.almalinux.org/almalinux/10/isos/x86_64/
ALMA_ISO_URL="${PERTISK_ALMA_ISO_URL:-https://repo.almalinux.org/almalinux/10/isos/x86_64/AlmaLinux-10.2-x86_64-boot.iso}"
ALMA_ISO="${PERTISK_ALMA_ISO:-}"

die() { echo "build-alma-iso: $*" >&2; exit 1; }

cargo_version() {
  awk '/^\[workspace.package\]/{p=1} p && /^version =/{gsub(/"/,"",$3); print $3; exit}' "$ROOT/Cargo.toml"
}

git_version() {
  git -C "$ROOT" describe --tags --always --dirty 2>/dev/null | sed 's/^v//' || true
}

# Require enough free bytes on the filesystem hosting $1 for an output ≈ $2 bytes.
need_free_space() {
  local dir="$1" need="$2"
  local avail
  avail="$(df -PB1 "$dir" | awk 'NR==2{print $4}')"
  if [[ "$avail" -lt "$need" ]]; then
    local need_h avail_h
    need_h="$(numfmt --to=iec --suffix=B "$need" 2>/dev/null || echo "${need}B")"
    avail_h="$(numfmt --to=iec --suffix=B "$avail" 2>/dev/null || echo "${avail}B")"
    die "not enough free space under $dir (need ~$need_h, have $avail_h). Free disk, set RELEASE_DIR elsewhere, or use boot.iso (default) instead of the DVD."
  fi
}

[[ "$(uname -s)" == "Linux" ]] || die "build on Linux"
[[ "$(uname -m)" == "x86_64" ]] || die "x86_64 required"
command -v mkksiso >/dev/null || die "install lorax (provides mkksiso): dnf install lorax"
command -v curl >/dev/null || die "curl not in PATH"
command -v createrepo_c >/dev/null || command -v createrepo >/dev/null \
  || die "install createrepo_c: dnf install createrepo_c"
[[ -f "$KS" ]] || die "missing $KS"

VERSION="${VERSION:-$(git_version)}"
VERSION="${VERSION:-$(cargo_version)}"
[[ -n "$VERSION" ]] || die "set VERSION"
VERSION="${VERSION#v}"

mkdir -p "$CACHE" "$RELEASE_DIR"

if [[ -z "$ALMA_ISO" ]]; then
  ALMA_ISO="$CACHE/$(basename "$ALMA_ISO_URL")"
fi
if [[ ! -f "$ALMA_ISO" ]]; then
  echo "downloading AlmaLinux ISO → $ALMA_ISO"
  curl -fL --retry 3 -o "$ALMA_ISO.partial" "$ALMA_ISO_URL"
  mv "$ALMA_ISO.partial" "$ALMA_ISO"
fi
[[ -f "$ALMA_ISO" ]] || die "AlmaLinux ISO not found at $ALMA_ISO"

echo "=== Pertisk installer UI ==="
if [[ ! -f "$ROOT/web/installer/node_modules/vite/package.json" ]]; then
  (cd "$ROOT/web/installer" && npm ci)
fi
(cd "$ROOT/web/installer" && npm run build)
[[ -f "$ROOT/web/installer/dist/index.html" ]] || die "installer UI build failed"
export PERTISK_REQUIRE_INSTALLER=1

echo "=== WebKit for the installer kiosk ==="
WEBKIT_CACHE="$CACHE/alma10-webkit2gtk4.1"
mkdir -p "$WEBKIT_CACHE"
if ! compgen -G "$WEBKIT_CACHE/*.rpm" >/dev/null; then
  dnf download --resolve --destdir "$WEBKIT_CACHE" webkit2gtk4.1
fi
compgen -G "$WEBKIT_CACHE/*.rpm" >/dev/null || die "failed to download webkit2gtk4.1"

echo "=== building RPM ==="
chmod +x "$ROOT/scripts/build-rpm.sh"
"$ROOT/scripts/build-rpm.sh" "$VERSION"

RPM="$(ls -1t "$RELEASE_DIR"/pertisk-vms-*.rpm 2>/dev/null | head -n1 || true)"
[[ -n "$RPM" && -f "$RPM" ]] || die "no RPM in $RELEASE_DIR"

ADD_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pertisk-iso-XXXXXX")"
VERIFY_DIR=""
cleanup() { rm -rf "$ADD_DIR" ${VERIFY_DIR:+"$VERIFY_DIR"}; }
trap cleanup EXIT

mkdir -p "$ADD_DIR/pertisk" "$ADD_DIR/pertisk-webkit" "$ADD_DIR/images"
cp -f "$RPM" "$ADD_DIR/pertisk/"
cp -f "$WEBKIT_CACHE"/*.rpm "$ADD_DIR/pertisk-webkit/"
# Anaconda installs pertisk-vms from file:///run/pertisk-repo (see kickstart %pre).
if command -v createrepo_c >/dev/null; then
  createrepo_c "$ADD_DIR/pertisk"
elif command -v createrepo >/dev/null; then
  createrepo "$ADD_DIR/pertisk"
else
  die "install createrepo_c (dnf install createrepo_c) so the ISO can ship a local RPM repo"
fi

OUT_ISO="$RELEASE_DIR/pertisk-node-${VERSION}-x86_64.iso"
rm -f "$OUT_ISO"

echo "=== Anaconda product.img (Pertisk branding) ==="
chmod +x "$ROOT/packaging/anaconda-branding/build-product-img.sh"
PRODUCT_IMG="$ADD_DIR/product.img"
"$ROOT/packaging/anaconda-branding/build-product-img.sh" "$VERSION" "$PRODUCT_IMG"
[[ -f "$PRODUCT_IMG" ]] || die "failed to build product.img"
# Ship under /images/product.img in the same mkksiso pass. A second xorriso
# rewrite of the finished ISO has dropped the UEFI El Torito boot image on
# some hosts ("no boot loader" on USB).
cp -f "$PRODUCT_IMG" "$ADD_DIR/images/product.img"

# xorriso writes a full new image ≈ input size + payload; need that free on $RELEASE_DIR.
ISO_BYTES="$(stat -c%s "$ALMA_ISO" 2>/dev/null || stat -f%z "$ALMA_ISO")"
PAYLOAD_BYTES="$(du -sb "$ADD_DIR" | awk '{print $1}')"
# +64 MiB slack for EFI/boot rebuild overhead
need_free_space "$RELEASE_DIR" "$((ISO_BYTES + PAYLOAD_BYTES + 64*1024*1024))"

# The Pertisk installer replaces the Anaconda spokes on a normal boot.
# inst.graphical stays so rescue and pertisk.autodisk still get the Anaconda GUI.
# Do NOT attach console=ttyS0 here — dual consoles scramble the installer UI into
# scattered "1. 2. 3. 4." lines on serial/framebuffer.
# Serial headless: at grub edit, add pertisk.autodisk (auto largest disk) and console=ttyS0.
# inst.nogpgcheck: local unsigned pertisk-vms RPM.
CMDLINE="inst.ks=cdrom:/pertisk-node.ks ip=dhcp rd.neednet=1 inst.waitfornet=60 inst.graphical inst.nogpgcheck console=tty0"

echo "=== mkksiso (base=$(basename "$ALMA_ISO")) ==="
# --ks injects the Kickstart onto the ISO; --add places RPMs at /pertisk/.
# GRUB menu labels: AlmaLinux → Pertisk Vms.
# --updates: also loads product.img as updates.img (cmdline inst.updates=...).
# --add images: Anaconda auto-loads /images/product.img without a second rewrite.
mkksiso \
  --ks "$KS" \
  --add "$ADD_DIR/pertisk" \
  --add "$ADD_DIR/pertisk-webkit" \
  --add "$ADD_DIR/images" \
  --updates "$PRODUCT_IMG" \
  --cmdline "$CMDLINE" \
  --replace "Install AlmaLinux 10.2" "Install Pertisk Vms" \
  --replace "Test this media & install AlmaLinux 10.2" "Test this media & install Pertisk Vms" \
  --replace "Install AlmaLinux 10.2 in FIPS mode" "Install Pertisk Vms in FIPS mode" \
  --replace "Install AlmaLinux 10.2 in basic graphics mode" "Install Pertisk Vms in basic graphics mode" \
  --replace "Rescue an AlmaLinux system" "Rescue a Pertisk Vms system" \
  "$ALMA_ISO" \
  "$OUT_ISO"

if command -v implantisomd5 >/dev/null; then
  implantisomd5 "$OUT_ISO" >/dev/null || true
fi

echo "=== verify UEFI bootloader ==="
VERIFY_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pertisk-iso-verify-XXXXXX")"
# UEFI firmware boots the hidden El Torito EFI FAT, not ISO9660 /EFI alone.
efi_line="$(xorriso -indev "$OUT_ISO" -toc 2>&1 | grep 'EFI image start and size' | head -1 || true)"
efi_lba="$(printf '%s\n' "$efi_line" | sed -n 's/.*start and size: \([0-9]*\) \* 2048.*/\1/p')"
efi_secs="$(printf '%s\n' "$efi_line" | sed -n 's/.*, \([0-9]*\) \* 512.*/\1/p')"
[[ -n "$efi_lba" && -n "$efi_secs" ]] || die "ISO is missing the UEFI El Torito boot image"
dd if="$OUT_ISO" of="$VERIFY_DIR/efi.fat" bs=2048 skip="$efi_lba" \
  count="$(( (efi_secs * 512 + 2047) / 2048 ))" status=none
mkdir -p "$VERIFY_DIR/esp"
mount -o loop,ro "$VERIFY_DIR/efi.fat" "$VERIFY_DIR/esp"
[[ -f "$VERIFY_DIR/esp/EFI/BOOT/BOOTX64.EFI" ]] || {
  umount "$VERIFY_DIR/esp" || true
  die "UEFI bootloader BOOTX64.EFI missing from El Torito ESP"
}
grep -q "Install Pertisk Vms" "$VERIFY_DIR/esp/EFI/BOOT/grub.cfg" || {
  umount "$VERIFY_DIR/esp" || true
  die "UEFI GRUB menu is missing Install Pertisk Vms"
}
umount "$VERIFY_DIR/esp"
xorriso -osirrox on -indev "$OUT_ISO" -extract /images/product.img "$VERIFY_DIR/product.img" >/dev/null \
  || die "ISO is missing /images/product.img"
echo "UEFI bootloader OK (El Torito ESP + Install Pertisk Vms)"

echo
echo "=== iso ==="
ls -lh "$OUT_ISO"
echo "Build host only: copy $OUT_ISO to a machine with the USB stick, then flash there."
echo "  sudo dd if=pertisk-node-${VERSION}-x86_64.iso of=/dev/sdY bs=4M status=progress conv=fsync"
echo "Boot UEFI with Secure Boot disabled. The Pertisk installer (not the Anaconda spokes) collects disk, network, and the admin password, then Anaconda installs AlmaLinux + pertiskd."
echo "Network is required for the boot.iso package download. Rescue and pertisk.autodisk still open Anaconda directly."
