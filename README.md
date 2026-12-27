# Pertisk Vms

Virtualization control plane in Rust (phases 0–7).
Default driver on macOS is `mock`. Real guests need Linux KVM + Cloud Hypervisor.

Operators use the HTTP API, CLI, or web UI. Do not SSH onto the hypervisor for day-to-day VM work.

Architecture, component, and flow diagrams: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

```bash
cargo test --workspace
PERTISK_ADMIN_PASSWORD=admin cargo run -p pertisk-daemon

cargo run -p pertisk-cli -- login -u admin -p admin
cargo run -p pertisk-cli -- cluster status
```

A 3-node cluster on one machine (mock):

```bash
PERTISK_HOME=/tmp/p1 cargo run -p pertisk-daemon -- --listen 127.0.0.1:7481 --node-name n1 --driver mock
PERTISK_HOME=/tmp/p2 cargo run -p pertisk-daemon -- --listen 127.0.0.1:7482 --node-name n2 --driver mock --join http://127.0.0.1:7481
PERTISK_HOME=/tmp/p3 cargo run -p pertisk-daemon -- --listen 127.0.0.1:7483 --node-name n3 --driver mock --join http://127.0.0.1:7482
```

Join from a running node: `pertisk --url http://127.0.0.1:7482 cluster join --peer http://127.0.0.1:7481 -u admin -p admin`.

Writes require majority quorum. A node that loses quorum fences itself (stops local VMs) so the majority can HA-restart them, unless HA is **disarmed** for maintenance (`pertisk cluster ha-disarm`). `pertisk vm migrate` live-moves a running QEMU guest. Ceph disks are already shared. Local replica disks are mirrored to the destination first, and a library ISO is copied so a CD-ROM can stay attached. A ZFS zvol cannot move. Any other guest is stopped and started on the destination.

**Storage:** default `storage.backend = "replica"` copies sparse files across nodes. Runtime writes stay on the owner and sync on stop / before migrate. **If the owner dies mid-run, unsynced writes can be lost.** Treat replica as lab/single-node. `backend = "zfs"` stores the disk as a local zvol (`zfs` on PATH, `storage.zfs_pool`); that zvol does not move to another node. Production HA needs `backend = "rbd"` (Ceph RBD; `rbd` CLI on PATH). The UI warns when HA is enabled on replica.

Web UI: [http://127.0.0.1:7480/](http://127.0.0.1:7480/)  
HTTPS: `https://<host>:7443/` (HTTP/1.1, HTTP/2, and HTTP/3 over QUIC). Browsers upgrade through `Alt-Svc`. Console and live-event WebSockets stay on TCP. Open UDP 7443 for HTTP/3.  
OpenAPI: [http://127.0.0.1:7480/v1/openapi.json](http://127.0.0.1:7480/v1/openapi.json)

**Terraform:** Datacenter → Terraform in the UI, or the provider in `terraform-provider-pertisk-vms/`. Build with `cd terraform-provider-pertisk-vms && go build`, then `dev_overrides` in `~/.terraformrc` (see that README). Resources: `pertisk_vms_vm`, `pertisk_vms_template`, `pertisk_vms_network`, `pertisk_vms_volume`.

The UI is a React app in `web/ui`. Rebuild it into the daemon with:

```bash
cd web/ui && npm install && npm run build
cargo run -p pertisk-daemon
```

Vite dev (proxies `/v1` to the daemon): `cd web/ui && npm run dev`.

Serial console is a websocket at `/v1/vms/{id}/console/ws?token=...`. The UI attaches after you click **console**. CLI: `pertisk vm console <id> --attach`.

Guest power: `POST /v1/vms/{id}/start|stop|shutdown|restart`. **Stop** force-kills the hypervisor; **shutdown** sends ACPI (waits up to 120s); **restart** hard-resets (QEMU) or stop+start (Cloud Hypervisor). CLI: `pertisk vm shutdown|restart <id>`.

**Terminal console:** on the node, run `pertisk-tui` (serial/SSH). It refreshes about once a second and shows host CPU, memory, disk, and network, cluster quorum, and the selected guest (HA, group, addresses, backup). Keys start, stop, shut down, restart, or delete a guest. Default bootstrap password is **`admin`** unless `PERTISK_ADMIN_PASSWORD` is set before first boot.

Default bootstrap user is `admin`. Password is `PERTISK_ADMIN_PASSWORD` if set, otherwise `admin`. Restart `pertiskd` after upgrades.

Home directory: `~/.pertisk`. On Linux, `apply_host_links = true` creates bridge/TAP devices with `ip`. qcow2 needs `qemu-img`.

**Linux KVM guest (v0.1 gate):** install Cloud Hypervisor, then from the repo root:

```bash
PERTISK_ADMIN_PASSWORD=admin ./scripts/linux-guest.sh
```

That fetches Alpine virt netboot (`vmlinuz-virt` + `initramfs-virt`), creates the guest with `--kernel` / `--initramfs`, starts it, and attaches serial. This Mac cannot close that gate (`/dev/kvm` is absent; the daemon stays on `mock`).

**Linux ISO guest (v1.0 gate):** same host, plus firmware. On a test box (e.g. 16c / 64G):

```bash
./scripts/linux-host.sh
PERTISK_ADMIN_PASSWORD=admin ./scripts/linux-iso-guest.sh
```

`linux-host.sh` checks KVM, fetches Cloud Hypervisor + `hypervisor-fw`, and writes `~/.pertisk/config.toml` (`0.0.0.0:7480`, replica_count 1). Then either the script above, Storage → Import ISO + guest wizard, or:

```bash
pertisk iso import /path/to/alpine-virt.iso
pertisk vm create --name alpine --cpus 4 --memory 4096 --iso alpine-virt.iso --disk-size 32G --start
pertisk vm console <id> --attach
```

Alpine virt / cloud images use **serial**. Graphical Ubuntu/Windows installers need VGA (not in Cloud Hypervisor).

Ubuntu/Debian **installer ISOs** cannot EFI-boot: Cloud Hypervisor firmware (`hypervisor-fw`) does not implement shim/Secure Boot (`import_mok_state Unsupported`). On start, pertisk extracts `casper/vmlinuz` (or Debian `install.amd`) and kernel-boots with `console=ttyS0`. After install, detach the ISO and start again to boot the disk. Prefer Alpine virt, or a cloud image + cloud-init.

**Cloud-init ISO** (Linux cloud images, not Proxmox/ESXi installers): Storage → Import ISO → Cloud-init, or:

```bash
pertisk iso cloud-init --name web-1 --hostname web-1 --user ubuntu --password ubuntu
pertisk vm cdrom attach --iso web-1-cidata.iso <id>
```

Attach that seed last; firmware boots an installer ISO or the OS disk, not the cidata volume.

**Cloud templates:** import a cloud disk image once, then clone guests with unique cloud-init identity.

```bash
pertisk template import ubuntu-24.04-server-cloudimg-amd64.img --name ubuntu-24.04 --cpus 1 --memory 1024
pertisk vm clone 100 --name web-1 --cloud-init --user ubuntu --password ubuntu --ssh-key "$(cat ~/.ssh/id_ed25519.pub)" --start
```

UI: Datacenter → Templates → Import image, then Clone. Or convert a stopped guest from Options → Convert to template. Templates cannot be started.

**Node install (phase 7):** flash like Proxmox. No tarball, no `br0` by hand.

Pick the image for the **machine**, not only the CPU architecture:

| Machine | Image | Notes |
|---|---|---|
| x86_64 UEFI PC (recommended) | `pertisk-node-VERSION-x86_64.iso` | AlmaLinux 10. Boot USB → Pertisk installer, then Anaconda writes the disk. Secure Boot **off**. |
| x86_64 UEFI PC (legacy raw) | `pertisk-node-VERSION-amd64.raw.xz` | Debian live USB → `pertisk-install` to NVMe. Kept until Alma ISO is fully rolled out. |
| UEFI ARM server | `pertisk-node-VERSION-arm64.raw.xz` | Same as amd64 raw; GRUB EFI |
| Orange Pi 5 Plus | `pertisk-node-VERSION-orangepi5plus.img.xz` | Vendor U-Boot + kernel |
| Orange Pi 5 Max | `pertisk-node-VERSION-orangepi5max.img.xz` | Not the Plus image |
| Raspberry Pi 5 | `pertisk-node-VERSION-rpi5.img.xz` | 64-bit; needs `/dev/kvm` |

**Do not** flash `pertisk-node-*-arm64.raw` onto Orange Pi or Raspberry Pi. That file is generic Debian EFI/GRUB and will not boot vendor firmware.

### x86_64 UEFI PC — AlmaLinux installer ISO (preferred)

Build on AlmaLinux/RHEL (needs `lorax`, `rpm-build`, cargo, npm):

```bash
make release-alma-iso VERSION=0.1.0
# → release/pertisk-node-0.1.0-x86_64.iso
# → release/pertisk-vms-0.1.0-1.*.x86_64.rpm
```

Flash and boot (UEFI, Secure Boot disabled):

```bash
sudo dd if=release/pertisk-node-0.1.0-x86_64.iso of=/dev/sdX bs=4M status=progress conv=fsync
# or: sudo ./scripts/flash.sh --image release/pertisk-node-0.1.0-x86_64.iso --disk /dev/sdX --yes
```

The Pertisk installer on the console asks for disk, network, and the admin password, then Anaconda installs AlmaLinux 10 + the embedded `pertisk-vms` RPM and enables `pertiskd`. Reboot from the installer when it finishes. Open **https://\<ip\>:7443/** or **http://\<ip\>:7480/** with user `admin` and that password. Headless installs can add `pertisk.autodisk` (Anaconda, largest disk).

QEMU smoke steps: `./scripts/test-alma-iso.sh`.

RPM only: `make release-rpm VERSION=0.1.0`.

### SBC (download → dd → boot):

```bash
VER=0.1.2
BOARD=orangepi5plus   # or orangepi5max / rpi5
curl -fL -O https://github.com/pertisktech/pertisk-vms/releases/download/${VER}/pertisk-node-${VER}-${BOARD}.img.xz
xzcat pertisk-node-${VER}-${BOARD}.img.xz | sudo dd of=/dev/sdX bs=4M status=progress conv=fsync
```

Insert the SD, boot, open **http://board-ip:7480/** (`admin` / password in `/etc/pertisk/admin`). First boot creates LAN `br0` and a `lan` network on it.

Move the OS to NVMe (one command, then pull the SD):

```bash
pertisk-install --disk /dev/nvme0n1 --yes
```

Power off, remove the SD, power on. If it does not start, put the SD back.

Build a board image on Linux: `sudo make release-sbc BOARD=orangepi5plus VERSION=0.1.2` (or `--base-image` with a vendor `.img` if the Armbian URL is missing).

RK3588 is mixed A55+A76; QEMU pins guests to one cluster. Raspberry Pi 5 is all A76 (prefer kernel 6.6).

### x86_64 UEFI PC — Debian raw (alternate)

```bash
make release-amd VERSION=0.1.0
sudo ./scripts/flash.sh --image release/pertisk-node-0.1.0-amd64.raw --disk /dev/sdX --yes
```

Then boot the USB (UEFI, Secure Boot off). First boot can install onto the largest NVMe when `PERTISK_AUTO_INSTALL=1` in `/etc/pertisk/install`. Otherwise run `pertisk-install --auto` (or `--list` then `--disk /dev/nvme0n1 --yes`). Unplug USB after it reboots.

**In-place updates** (do not reflash): Node → Updates → Refresh, then Upgrade. That runs `apt-get dist-upgrade` on the hypervisor and keeps guests in `/var/lib/pertisk`. Repositories is the apt sources list. CLI: `pertisk updates list|refresh|upgrade` and `pertisk repo list`. Rebuild Pertisk binaries from source with `sudo ./upgrade.sh`.

**Host shell:** Node → Shell opens a root terminal on that hypervisor (same idea as Proxmox). Use the UI on the node you want to type on.

Admin password: `/etc/pertisk/admin`. Existing Ubuntu/Debian with KVM can still use `sudo ./upgrade.sh` instead of flashing.

See `node.txt`. Guests stay in `/var/lib/pertisk`.

Test the image in QEMU before flashing (AlmaLinux: `dnf install qemu-system-x86 edk2-ovmf`):

```bash
ip link add name br0 type bridge
ip link set br0 up
ip addr flush dev eth0
ip link set eth0 master br0
ip addr add 10.1.1.16/24 dev br0
ip route add default via 10.1.1.10 dev br0
./scripts/test-qemu.sh --bridge br0
```

The appliance opens a local root shell on its physical or QEMU serial console. Debian's interactive first-boot wizard is disabled; Pertisk initializes itself automatically. On a USB stick, first boot copies the OS to the largest NVMe. The Pertisk web account remains `admin`; its password is in `/etc/pertisk/admin`.

To test remote LAN access through a Proxmox bridge, run `sudo ./scripts/test-qemu.sh --bridge vmbr0`. The guest receives an address from the bridge's DHCP network.

Boot the USB in UEFI mode. First boot installs to NVMe by itself (no IP needed). On the console if it does not:

```bash
pertisk-install --list
pertisk-install --disk /dev/nvme0n1 --yes
```

Guests need SVM/VT-x in firmware; the disk copy does not. Optional cluster join: put `PERTISK_JOIN=http://<peer>:7480` in `/etc/pertisk/join` before first boot.
