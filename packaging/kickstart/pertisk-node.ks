# pertisk-node.ks - AlmaLinux 10 node install for Pertisk Vms.
# Embedded by scripts/build-alma-iso.sh (mkksiso).
#
# Interactive install: the Pertisk web installer (packaging/installer) collects
# disk, network, hostname, and passwords, then asks Anaconda to run cmdline
# with a generated kickstart. This file is the package/%post template for that
# kickstart, and the fallback Anaconda UI for rescue / pertisk.autodisk.
# Boot cmdline still has ip=dhcp so packages can download.
# Serial/headless: add pertisk.autodisk on the kernel cmdline (largest disk, Anaconda GUI).
# After reboot: pertiskd + web UI (no console pertisk-setup wizard).

graphical
lang en_US.UTF-8
keyboard --vckeymap=us
timezone Etc/UTC --utc
# Intentionally omitted so Anaconda GUI asks:
#   rootpw, network, user, clearpart/part (unless pertisk.autodisk)
url --url="https://repo.almalinux.org/almalinux/10/BaseOS/x86_64/os/"
repo --name=alma-appstream --baseurl="https://repo.almalinux.org/almalinux/10/AppStream/x86_64/os/"
repo --name=pertisk --baseurl=file:///run/pertisk-repo --cost=1
firewall --enabled --service=ssh --port=7443:tcp,7443:udp,7480:tcp
selinux --permissive
firstboot --disable
reboot
services --disabled=kdump

%addon com_redhat_kdump --disable
%end

bootloader --location=mbr --append="console=tty0 crashkernel=no"

# Optional auto disk layout (only when pertisk.autodisk on kernel cmdline).
%include /tmp/pertisk-disk.ks

%pre --erroronfail --log=/tmp/pertisk-kickstart-pre.log
#!/bin/bash
set -euo pipefail

: >/tmp/pertisk-disk.ks

mkdir -p /run/pertisk-repo
RPM="$(find /run/install /run/media /media -name 'pertisk-vms-*.rpm' 2>/dev/null | head -n1 || true)"
if [[ -z "${RPM}" ]]; then
  echo "pertisk kickstart: ERROR - pertisk-vms RPM not on boot media" >&2
  find /run/install /run/media /media -maxdepth 5 -type d 2>/dev/null || true
  exit 1
fi
echo "pertisk kickstart: found ${RPM}"
SRC="$(dirname "${RPM}")"
cp -a "${SRC}/." /run/pertisk-repo/
ls -la /run/pertisk-repo/

if [[ -c /dev/tty0 ]]; then
  printf '\n*** Pertisk Vms 0.1.29 - Anaconda GUI: disk, network, hostname, root/user ***\n' >/dev/tty0 || true
fi

if ! grep -qw pertisk.autodisk /proc/cmdline 2>/dev/null; then
  echo "pertisk kickstart: Anaconda GUI for disk/network/hostname/passwords"
  exit 0
fi

DISK=""
DISK_BYTES=0
while read -r name size rem; do
  [[ -n "$name" ]] || continue
  [[ "$name" =~ ^[a-zA-Z0-9]+$ ]] || continue
  tran="$(lsblk -dn -o TRAN "/dev/${name}" 2>/dev/null | tr -d '\r' || true)"
  case "$tran" in usb|mmc) continue ;; esac
  [[ "${rem:-0}" == "1" ]] && continue
  if lsblk -dn -o TYPE "/dev/${name}" 2>/dev/null | tr -d '\r' | grep -qx rom; then
    continue
  fi
  [[ "$size" =~ ^[0-9]+$ ]] || continue
  if [[ "$size" -gt "$DISK_BYTES" ]]; then
    DISK_BYTES=$size
    DISK=$name
  fi
done < <(lsblk -dn -b -o NAME,SIZE,RM,TYPE | awk '$4=="disk"{print $1,$2,$3}')

if [[ -z "${DISK}" ]]; then
  echo "pertisk kickstart: ERROR - no suitable HDD/NVMe for pertisk.autodisk" >&2
  lsblk -o NAME,SIZE,TYPE,TRAN,RM,MODEL >&2 || true
  exit 1
fi

echo "pertisk kickstart: pertisk.autodisk → /dev/${DISK}"
cat >/tmp/pertisk-disk.ks <<EOF
ignoredisk --only-use=${DISK}
zerombr
clearpart --all --initlabel --disklabel=gpt --drives=${DISK}
part biosboot --fstype=biosboot --size=1
part /boot/efi --fstype=efi --size=512
part /boot --fstype=xfs --size=1024
part swap --fstype=swap --size=2048
part / --fstype=xfs --size=1 --grow
EOF
%end

%packages
@^minimal-environment
pertisk-vms
qemu-img
qemu-kvm
iproute
iptables-nft
openssh-server
NetworkManager
NetworkManager-tui
firewalld
-kexec-tools
-kdump-utils
%end

%post --erroronfail --log=/root/pertisk-kickstart-post.log
set -euo pipefail

mkdir -p /etc/pertisk /var/lib/pertisk
printf 'almalinux\n' >/etc/pertisk/os-flavor
cat >/etc/pertisk/install <<'EOF'
# AlmaLinux Kickstart: disk/network/hostname/passwords set in Anaconda GUI.
PERTISK_AUTO_INSTALL=0
EOF
touch /var/lib/pertisk/.installed-to-disk
# No needs-setup — Anaconda GUI already configured the node.
rm -f /etc/pertisk/needs-setup
touch /var/lib/pertisk/.setup-done

mkdir -p /etc/NetworkManager/system-connections

# Ensure Anaconda-written keyfiles autoconnect after reboot (nmcli may be unavailable in %post).
for f in /etc/NetworkManager/system-connections/*; do
  [[ -f "$f" ]] || continue
  grep -q '^\[connection\]' "$f" 2>/dev/null || continue
  if grep -q '^autoconnect=' "$f" 2>/dev/null; then
    sed -i 's/^autoconnect=.*/autoconnect=true/' "$f" || true
  else
    sed -i '/^\[connection\]/a autoconnect=true' "$f" || true
  fi
  if grep -q '^\[ipv4\]' "$f" 2>/dev/null; then
    if grep -qE '^method=(disabled|link-local)' "$f" 2>/dev/null; then
      sed -i 's/^method=disabled$/method=auto/;s/^method=link-local$/method=auto/' "$f" || true
    elif ! grep -q '^method=' "$f" 2>/dev/null; then
      sed -i '/^\[ipv4\]/a method=auto' "$f" || true
    fi
  fi
  chmod 600 "$f" || true
done
# Low-priority fallback if the GUI left no ethernet connection.
if [[ ! -f /etc/NetworkManager/system-connections/pertisk-ethernet-fallback.nmconnection ]]; then
  cat >/etc/NetworkManager/system-connections/pertisk-ethernet-fallback.nmconnection <<'EOF'
[connection]
id=pertisk-ethernet-fallback
uuid=a1b2c3d4-e5f6-7890-abcd-ef1234567890
type=ethernet
autoconnect=true
autoconnect-priority=-900
multi-connect=3

[ethernet]

[ipv4]
method=auto

[ipv6]
method=auto
EOF
  chmod 600 /etc/NetworkManager/system-connections/pertisk-ethernet-fallback.nmconnection
fi

if command -v firewall-offline-cmd >/dev/null 2>&1; then
  firewall-offline-cmd --add-service=ssh || true
  firewall-offline-cmd --add-port=7443/tcp || true
  firewall-offline-cmd --add-port=7443/udp || true
  firewall-offline-cmd --add-port=7480/tcp || true
elif command -v firewall-cmd >/dev/null 2>&1; then
  firewall-cmd --offline --add-service=ssh || true
  firewall-cmd --offline --add-port=7443/tcp || true
  firewall-cmd --offline --add-port=7443/udp || true
  firewall-cmd --offline --add-port=7480/tcp || true
fi

systemctl disable kdump.service 2>/dev/null || true
systemctl mask kdump.service 2>/dev/null || true
if command -v grubby >/dev/null 2>&1; then
  grubby --update-kernel=ALL --remove-args="crashkernel=auto" --args="crashkernel=no" 2>/dev/null || true
fi
for f in /etc/default/grub /etc/kernel/cmdline /boot/loader/entries/*.conf; do
  [[ -e "$f" ]] || continue
  if grep -q 'crashkernel=' "$f" 2>/dev/null; then
    sed -i -E 's/crashkernel=[^ ]+/crashkernel=no/g' "$f" 2>/dev/null || true
  fi
done

systemctl enable NetworkManager.service sshd.service firewalld.service \
  pertisk-firstboot.service pertisk-bootfix.service \
  pertisk-net.service pertiskd.service || true
# Console wizard not required when Anaconda GUI did setup.
systemctl disable pertisk-setup.service 2>/dev/null || true

# Normal getty (root password from Anaconda); keep a helpful console banner via profile.
mkdir -p /etc/systemd/system/getty@tty1.service.d \
  /etc/systemd/system/serial-getty@ttyS0.service.d
rm -f /etc/systemd/system/getty@tty1.service.d/autologin.conf \
  /etc/systemd/system/serial-getty@ttyS0.service.d/autologin.conf 2>/dev/null || true
cat >/etc/systemd/system/getty@tty1.service.d/autologin.conf <<'EOF'
[Service]
ExecStart=
ExecStart=-/usr/sbin/pertisk-console
Restart=no
EOF
cat >/etc/systemd/system/serial-getty@ttyS0.service.d/autologin.conf <<'EOF'
[Service]
ExecStart=
ExecStart=-/usr/sbin/pertisk-console
Restart=no
EOF

if [[ -x /usr/sbin/pertisk-fix-hosts ]]; then
  /usr/sbin/pertisk-fix-hosts || true
fi

echo "pertisk kickstart: done (Anaconda GUI config; pertiskd starts on boot)"
%end
