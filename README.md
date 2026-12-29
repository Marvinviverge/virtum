<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./assets/readme/hero-dark.png">
    <img alt="Virtum — VMs, made simple. A Virtumfile describes a two-VM lab; virtum up creates it, virtum shell opens a session in the VM." src="./assets/readme/hero-light.png" width="100%">
  </picture>
</p>

<p align="center">
  <a href="https://virtum.dev/en/"><b>Website</b></a> &nbsp;·&nbsp;
  <a href="https://virtum.dev/en/docs/installation"><b>Documentation</b></a> &nbsp;·&nbsp;
  <a href="https://virtum.dev/en/download"><b>Download</b></a> &nbsp;·&nbsp;
  <a href="./CHANGELOG.md"><b>Changelog</b></a> &nbsp;·&nbsp;
  <a href="./README.fr.md"><b>Français</b></a>
</p>

<p align="center">
  <a href="https://github.com/Marvinviverge/virtum/releases/latest"><img alt="Release" src="https://img.shields.io/github/v/release/Marvinviverge/virtum?color=007ec6"></a>
  <a href="https://github.com/Marvinviverge/virtum/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/Marvinviverge/virtum/actions/workflows/ci.yml/badge.svg?branch=develop"></a>
  <a href="./LICENSE"><img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-007ec6"></a>
  <img alt="Platform: Linux, KVM" src="https://img.shields.io/badge/platform-Linux%20%C2%B7%20KVM-0f766e">
  <img alt="Made with Rust" src="https://img.shields.io/badge/made%20with-Rust-dea584">
</p>

Virtum runs local virtual machines and multi-VM labs with a Docker-like experience: `virtum run`, `virtum ps`, `virtum shell`, and a `Virtumfile` to describe a whole lab. VMs run on KVM and libvirt, on your own Linux machine.

```bash
virtum run --os debian-13 --name web   # a Debian VM, ready in about a minute
virtum shell web                       # SSH session
virtum up                              # the lab described in ./Virtumfile
```

![Demo: virtum up creates a two-VM lab, nginx answers on the forwarded port, virtum shell opens a session in the VM](./assets/demo.en.gif)

## What's new

| Version | What it brings |
| :--- | :--- |
| [**1.5.3**](https://github.com/Marvinviverge/virtum/releases/tag/v1.5.3) · 2026-12-24 | **Security**: a VM can no longer plant a setuid program in an `rw` share, nor block `virtum up`, `start` or `stop` with a hostile guest agent. Upgrading is recommended; stop and start running VMs afterwards. |
| [**1.5.2**](https://github.com/Marvinviverge/virtum/releases/tag/v1.5.2) · 2026-12-24 | **Fixes**: Virtum works on hosts set to a language other than English and on Fedora with `setfacl`; snapshots of running VMs work again on Debian, Fedora and Arch (broken by 1.5.1). |
| [**1.5.1**](https://github.com/Marvinviverge/virtum/releases/tag/v1.5.1) · 2026-12-24 | **Security**: fifteen fixes from a new audit (Ansible sources, shares, VM files, SSH sessions, Ansible output, ports). Upgrading is recommended. |
| [**1.5.0**](https://github.com/Marvinviverge/virtum/releases/tag/v1.5.0) · 2026-12-20 | **Fault injection** (`virtum chaos`): latency, loss, partition, bandwidth, link cut, freeze, crash and slow disk on a running lab, then fix everything with one command. |
| [**1.4.3**](https://github.com/Marvinviverge/virtum/releases/tag/v1.4.3) · 2026-12-20 | **Windows 11 (WSL2)** validated, Windows Home included; a VM powered off abruptly right after creation no longer loses its network. |
| [**1.4.2**](https://github.com/Marvinviverge/virtum/releases/tag/v1.4.2) · 2026-11-28 | **Ubuntu 22.04 and 26.04** validated: VMs start on QEMU older than 7.2. |
| [**1.4.1**](https://github.com/Marvinviverge/virtum/releases/tag/v1.4.1) · 2026-11-26 | **Fedora and Arch Linux** validated; ports fixed on systems without `which`; shared folders on Arch. |
| [**1.4.0**](https://github.com/Marvinviverge/virtum/releases/tag/v1.4.0) · 2026-11-24 | **Virtum in English or French**, help included, following the system language; `virtum config set language en` to choose. |
| [**1.3.0**](https://github.com/Marvinviverge/virtum/releases/tag/v1.3.0) · 2026-11-23 | **Debian 13 and Ubuntu 26.04** by default; installation fixed on Debian 12; images pinned to dated versions. |
| [**1.2.0**](https://github.com/Marvinviverge/virtum/releases/tag/v1.2.0) · 2026-11-22 | **Each VM's SSH host key pinned from creation**; a VM can no longer send sequences to your terminal. |
| [**1.1.0**](https://github.com/Marvinviverge/virtum/releases/tag/v1.1.0) · 2026-11-20 | **Debian package** (`.deb`) with every release, with build provenance attestations. |

Full history: [CHANGELOG.md](./CHANGELOG.md) (in French).

## Why Virtum

- **Simple**: one command for a VM, one YAML file for a lab. No Ruby Vagrantfile, no web console.
- **Fast**: official cloud images, copy-on-write disks, machines created in parallel.
- **Reproducible**: `plan` shows what will change, `apply` applies it, snapshots bring a lab back to a known state.
- **Secure by default**: read-only shares, SSH host key pinned per VM, local-only ports unless exposure is confirmed. See [SECURITY.md](./SECURITY.md).
- **Open source**: Apache-2.0 license.

## Installation

Requirements: Linux x86_64 with KVM (virtualization enabled in the BIOS/UEFI), glibc 2.34 or newer. Tested end to end on Ubuntu 26.04, Ubuntu 24.04, Ubuntu 22.04, Debian 13, Debian 12, Fedora 45 and Arch Linux (Fedora and Arch: Virtum 1.4.1 or newer; Ubuntu 22.04: 1.4.2 or newer).

KVM is required: a Linux workstation or a dedicated server works, but a regular VPS usually does not expose KVM. Check that `/dev/kvm` exists.

**Debian**: the libvirt `default` network does not start on its own there. After installing, once:

```bash
virsh -c qemu:///system net-autostart default && virsh -c qemu:///system net-start default
```

On Debian 12 and Ubuntu 22.04, shared folders (`mounts:`) are not available: the `virtiofsd` package does not exist there. VMs, labs, ports, Ansible and snapshots work. The same goes for Fedora with SELinux in enforcing mode (see below). On Ubuntu 24.04, only `rw` shares work: its `virtiofsd` (1.10) has no `--readonly`, and the fallback (bubblewrap) is blocked by AppArmor's user namespace restriction. An AppArmor profile can lift this, at a security cost for the whole machine: see [SECURITY.md](./SECURITY.md#ubuntu-2404--partages-en-lecture-seule-et-apparmor) (in French).

**Inside a VM (nested virtualization)**: Virtum also runs inside a Linux VM, as long as the hypervisor exposes virtualization to it (`/dev/kvm` exists in the VM: CPU in `host-passthrough` mode, `nested=1` on the host's `kvm_intel` or `kvm_amd` module). Validated with Virtum 1.4.0 in a Debian 13 VM on an Ubuntu 24.04 host running KVM/libvirt (Proxmox, VMware and Hyper-V not tested): VMs, labs with ports and provisioning, snapshots, shared folders and `make smoke-lab`. Creating a VM takes about 40% longer than on the bare host (measured on one laptop: 16 s → 22 s for a single VM, 24 s → 34 s for a lab VM without provisioning). The bridge network was not tested in this setup. This does not make Virtum multi-user: each VM runs its own Virtum, for one person. For a shared server with one VM per person, see [SECURITY.md](./SECURITY.md) (in French).

If the VM is itself on a `192.168.122.0/24` network (libvirt's `default` network on the host), the `default` network inside the VM cannot start (`Network is already in use`). Move it to another subnet, once:

```bash
virsh -c qemu:///system net-dumpxml default | sed 's/192\.168\.122\./192.168.123./g' > default.xml
virsh -c qemu:///system net-define default.xml && virsh -c qemu:///system net-start default
```

**Windows 11 (WSL2)**: Virtum runs as is in an Ubuntu distribution under WSL2, with the `.deb` package and the steps below, Windows Home included. It needs Windows 11 (KVM inside WSL2 relies on nested virtualization) and a CPU with virtualization enabled in the BIOS/UEFI. Validated with Virtum 1.4.2 on Windows 11 Home 26H2, WSL 2.6.1 and Ubuntu 24.04: VMs, labs with provisioning and Ansible, ports reachable from Windows (`http://localhost:<port>`), snapshots and `rw` shared folders, including for a lab stored on `C:` (`/mnt/c/…`). Creating a VM takes as long as on native Linux (14 s). Two settings are required in `%USERPROFILE%\.wslconfig`, otherwise WSL shuts down a few seconds after the last terminal closes, and your VMs with it:

```ini
[general]
instanceIdleTimeout=-1

[wsl2]
vmIdleTimeout=-1
```

Then, in PowerShell: `wsl --shutdown`. WSL then stays up until the next `wsl --shutdown` or Windows restart. `virtum doctor` checks these settings. If a network refuses to start ("Network is already in use by interface …"), the distribution restarted without the WSL VM: restart WSL with `wsl --shutdown`. The bridge network (`network: bridge`) does not reach the local network, and `bind: lan` is not supported (the relevant firewall is Windows').

### From a release (recommended)

From the [releases page](https://github.com/Marvinviverge/virtum/releases), download `SHA256SUMS` and either the `.deb` package (Debian, Ubuntu) or the `.tar.gz` archive (other distributions).

**Debian/Ubuntu package**

```bash
sha256sum -c --ignore-missing SHA256SUMS    # the file has not been altered
sudo apt install ./virtum_*_amd64.deb       # also installs libvirt, QEMU, socat…
sudo usermod -aG libvirt,kvm $USER          # then log in again
sudo /usr/share/virtum/setup-var-lib.sh     # prepares /var/lib/virtum
virtum doctor
```

**Archive**

```bash
sha256sum -c --ignore-missing SHA256SUMS
tar xzf virtum-*-x86_64-linux.tar.gz && cd virtum-*-x86_64-linux
sudo ./scripts/setup-host.sh                # once per machine: packages, libvirt, groups
install -D -m 755 virtum ~/.local/bin/virtum
sudo ./scripts/setup-var-lib.sh             # prepares /var/lib/virtum
virtum doctor
```

`~/.local/bin` must be in your `PATH`. After joining the `libvirt` and `kvm` groups, log in again. Every `virtum doctor` check must be `[ok]`.

**Fedora and Arch Linux** (Virtum 1.4.1 or newer): `setup-host.sh` only supports Debian and Ubuntu. Instead, install the packages below, add your account to the groups (`sudo usermod -aG libvirt,kvm $USER`, then log in again), and continue with `install` and `setup-var-lib.sh` above.

```bash
# Fedora
sudo dnf install qemu-kvm libvirt-daemon-kvm libvirt-daemon-config-network libvirt-client \
  qemu-img cloud-utils openssh-clients socat acl
sudo systemctl start virtqemud.socket virtnetworkd.socket virtstoraged.socket \
  virtnodedevd.socket virtnwfilterd.socket virtlogd.socket virtlockd.socket
```

On Fedora, the `default` network starts on its own and picks a free subnet. With SELinux in enforcing mode (the default), shared folders (`mounts:`) are not available: Virtum refuses them with a clear message. Everything else works.

**VMs without Internet access, with Docker installed** (seen on Fedora 45): a VM starts, gets an address and reaches the host (`ping 192.168.122.1`), but not the Internet (`ping 1.1.1.1` gets no answer). When Docker manages iptables, it can set the policy of the `FORWARD` chain to `DROP`. With libvirt's iptables firewall, this does no harm: libvirt's rules are in the same chain and accept the VMs' traffic first. With libvirt's nftables firewall (the default on Fedora 41 and newer), libvirt's rules are in their own table, and Docker's `DROP` still drops the traffic: in nftables, an `accept` in one table does not stop a `drop` in another. To check whether you are affected:

```bash
sudo iptables -S FORWARD | head -1            # "-P FORWARD DROP": Docker's policy is in place
sudo iptables -S FORWARD | grep -c LIBVIRT    # "0": libvirt's rules are not in this chain
sudo nft list tables | grep libvirt           # "table ip libvirt_network": libvirt uses nftables
```

You are affected only if all three match and your VMs have no Internet access. The fix allows only the VM bridges in the `DOCKER-USER` chain, which Docker keeps for your own rules (`virbr…` for the `default` network used by `virtum run`, `vbr…` for labs). The `conntrack` condition only lets in replies to connections opened by the VMs. These rules are lost at reboot: put them in a systemd unit or your firewall configuration to keep them.

```bash
sudo iptables -I DOCKER-USER -i virbr+ -j ACCEPT
sudo iptables -I DOCKER-USER -o virbr+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
sudo iptables -I DOCKER-USER -i vbr+ -j ACCEPT
sudo iptables -I DOCKER-USER -o vbr+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
```

```bash
# Arch Linux (reboot first if the kernel was just updated)
sudo pacman -S qemu-base libvirt dnsmasq cloud-image-utils openssh socat virtiofsd bubblewrap
sudo systemctl enable --now libvirtd.service
sudo virsh -c qemu:///system net-autostart default && sudo virsh -c qemu:///system net-start default
```

To check that a file was built by the repository's CI (GitHub CLI 2.49 or newer): `gh attestation verify <file> -R Marvinviverge/virtum`.

### From source

With [Rust](https://rustup.rs) installed:

```bash
sudo ./scripts/setup-host.sh
make install                  # builds and installs into ~/.cargo/bin
sudo ./scripts/setup-var-lib.sh
virtum doctor
```

Packages installed by `setup-host.sh` (Debian/Ubuntu): `qemu-kvm`, `libvirt-daemon-system`, `libvirt-clients`, `qemu-utils`, `cloud-image-utils`, `openssh-client`, `socat`, `acl`, `virtiofsd`, `bubblewrap`. On another distribution, install their equivalents and add your account to the `libvirt` and `kvm` groups.

## Quick start

### A single VM

```bash
virtum run --os debian-13 --name web              # Debian 13 (also: ubuntu-26.04)
virtum run --os ubuntu-26.04 --ram 4096 --cpu 2 --disk-size 20G
virtum ps                                         # running VMs and their IP; -a for all
virtum shell web
virtum stop web && virtum start web
virtum destroy web
```

Available images: `debian-13` and `ubuntu-26.04`. `debian-12` and `ubuntu-24.04` are still accepted for existing labs.

The first use of an OS downloads its cloud image (`virtum pull <os>` does it ahead of time).

### A lab

A `Virtumfile` describes several machines on an isolated network:

```yaml
name: demo-lab

machines:
  web:
    os: debian-13
    ram: 2048
    cpu: 2
    ports:
      - "18080:80"          # http://127.0.0.1:18080 → port 80 of the VM
    provision:
      - apt-get update
      - apt-get install -y nginx

  db:
    os: ubuntu-26.04
    ram: 1024
```

```bash
virtum plan                    # what will be created or changed, without touching anything
virtum up                      # creates or restarts the lab
virtum shell web
virtum down                    # stops the lab; --destroy to delete it
```

Full example: [`examples/Virtumfile`](./examples/Virtumfile).

## Features

### Commands

| Command | Purpose |
| :--- | :--- |
| `doctor` | Checks that the host is ready (KVM, libvirt, groups, storage, tools) |
| `run`, `ps`, `shell`, `stop`, `start`, `destroy` | VM lifecycle |
| `pull` | Downloads an OS image into the cache |
| `plan`, `up`, `apply`, `down` | Lifecycle of a lab described by a Virtumfile |
| `snapshot create\|restore\|ls\|rm` | Snapshots of a VM or a whole lab |
| `inventory`, `provision` | The lab's Ansible inventory and playbook |
| `open`, `close` | Host firewall (ufw) for ports exposed to the local network |
| `chaos` | Fault injection: latency, packet loss, partition, bandwidth, link cut, freeze, crash, slow disk |
| `config` | User settings: output language |

`virtum <command> --help` details every option.

### Networking

- Each lab has its own **isolated libvirt network** (`virtum-lab-<name>`); machines in a lab can reach each other.
- `subnet: 10.42.0.0/24` sets the lab subnet; otherwise it is derived from the lab name. `plan` and `up` refuse a subnet that overlaps an existing network.
- `ip: 10.42.0.20` gives a machine a fixed address.
- `ports:` forwards a host port to the VM, on `127.0.0.1`. With `bind: lan`, it listens on the local network after confirmation; `virtum open` then opens the firewall.
- **Bridge**: `virtum run --network bridge` or `network: bridge` in a lab puts the VM directly on the local network, with its own address. Ethernet is recommended, Wi-Fi is often incompatible. A lab can mix bridged and private machines.

### Shared folders

```yaml
machines:
  web:
    os: debian-13
    mounts:
      - ./src:~/src             # read-only (default)
      - ./out:~/out:rw          # the VM can write
```

Shares use virtiofs. Read-only access is enforced on the host. A `rw` share cannot contain the Virtumfile or the Ansible files, and shares cannot be nested. In a `rw` share, the VM cannot set the setuid or setgid bits (`chmod u+s`, `g+s`), folders included. `down --destroy --purge` also deletes the folders created for shares.

### Ansible

```yaml
ansible:
  playbook: ansible/site.yml
  requirements: ansible/requirements.yml   # optional

machines:
  web:
    os: debian-13
    groups: [front]
```

`virtum up` runs the playbook on the first deployment, then takes the `provisioned` lab snapshot (`virtum snapshot restore provisioned` brings you back to it). `virtum provision` runs it again, and `virtum inventory` prints the inventory (INI or YAML) with each VM's SSH keys. The playbook runs from a private copy of its folder, without the writable shares.

### Snapshots

```bash
virtum snapshot create before-test     # the whole lab (or: before-test web db)
virtum snapshot restore before-test
virtum snapshot ls
virtum snapshot rm before-test
```

Cold disk snapshots: VMs are stopped during the operation, then restarted.

### Fault injection

`virtum chaos` breaks a running lab on purpose, to see how your services cope, then puts everything back:

```bash
virtum chaos latency web --delay 200ms --to db   # 200 ms from web to db only
virtum chaos partition db cache                  # db and cache can no longer talk
virtum chaos freeze worker --duration 30s        # frozen for 30 s, then lifted
virtum chaos status                              # active faults, checked in place
virtum chaos heal                                # lift everything
```

Also `loss`, `bandwidth`, `disconnect`, `crash` and `slow-disk`. `virtum chaos run chaos.yml` applies a whole scenario at once ([example](examples/chaos.yml)); `status --json` gives a stable format for scripts.

- Faults only touch running VMs and never their definition: stopping, snapshotting or destroying a VM lifts them.
- Latency, loss and partition are applied inside the guest with `tc`, over Virtum's SSH (the guest needs `sudo` and `iproute2`, as in catalog images). Virtum's own SSH traffic is never slowed down, so `status` and `heal` keep working.
- These faults are for testing, not isolation: root in the guest can remove them.

### Other Virtumfile options

| Field | Purpose |
| :--- | :--- |
| `ram`, `cpu`, `disk_size` | Resources; `apply` updates them on existing VMs |
| `provision:` | Shell commands run at first boot |
| `ssh_port:` | SSH port if the VM moves it (falls back to 22) |
| `restart: no \| always \| unless-stopped` | Start at host boot, as in Docker Compose |

Removing a machine from the Virtumfile does not delete it: `plan` reports it, `apply --prune` deletes it.

## Language

Virtum prints its messages and help in English or French, following the system language: French if the locale is French (`LANG=fr_FR.UTF-8`…), English otherwise. To choose:

```bash
virtum config set language en     # or fr; saved in ~/.config/virtum/config.yml
virtum config get language        # active language and where it comes from
virtum config unset language      # back to the system language
VIRTUM_LANG=en virtum up          # for a single command
```

## Storage

Virtum uses the system libvirt (`qemu:///system`) and keeps images, instances, keys and state in `/var/lib/virtum` (prepared by `setup-var-lib.sh`), otherwise in `~/.virtum`.

## Security

Threat model, guarantees and limits: [SECURITY.md](./SECURITY.md) (in French). To report a vulnerability: **security@virtum.dev**.

## Contributing

Contributions are welcome: see [CONTRIBUTING.md](./CONTRIBUTING.md). `make check` runs formatting, clippy, the tests and the dependency audit; `make smoke-lab` checks a real lab end to end.

## License

Virtum is distributed under the [Apache 2.0](./LICENSE) license: free to use, modify and redistribute, including commercially, as long as the license and copyright notices are kept. Release history: [CHANGELOG.md](./CHANGELOG.md) (in French).
