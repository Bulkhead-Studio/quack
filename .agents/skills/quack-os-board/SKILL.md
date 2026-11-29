---
name: quack-os-board
description: >-
  Work on QuackOS Debian 13 ARM64 appliance profiles, convergent migrations,
  new board overlays, offline/QEMU validation gates, experimental turbo kernel
  fragments, and the quack-input-boost cpufreq driver.
---

# QuackOS Appliance, Boards & Kernel Skill

QuackOS (`ID=quackos`, `ID_LIKE=debian`) is Project Quack's reproducible minimal Debian 13 (Trixie) ARM64 appliance profile. Keep the baseline OS strictly declarative via drop-ins, units, and board overlays—preserving `apt`, `systemd`, `udev`, and SSH without forking the Linux kernel.

## 1. Appliance Baseline & Turbo Stack

- **Package & doc trimming:** `os/common/packages.txt` defines the minimal manifest (excluding `python3`, `venv`, `pip`, `vim-tiny`, `less`, and extra locales); `os/common/dpkg/90-quack-nodoc` strips `/usr/share/{doc,man,locale}/*` while keeping copyrights and `en*` locales.
- **Durability & mDNS:** Bounded `journald` (`100M` disk / `32M` RAM), `5 s` stop timeout, `kyber` eMMC I/O scheduler, `512 MiB` `lzo-rle` zram + `vm.swappiness=1` (`99-quack-appliance.conf`), and `LLMNR=no`/`MulticastDNS=no` in `systemd-resolved` so `avahi-daemon` owns mDNS.
- **Kernel/TCP tuning (`99-quack-appliance.conf`):** `kernel.sched_autogroup_enabled = 0`, `bbr`, `fq`, `tcp_fastopen = 3`, `tcp_slow_start_after_idle = 0`, `tcp_notsent_lowat = 16384`, 4 MiB socket buffers.
- **UI & Mesa priority (`home-companion-turbo.conf`):** `Nice=-10`, `CPUWeight=1000`, `IOWeight=1000`, `IOSchedulingClass=best-effort` (`0`), `MemoryLow=160M`, `OOMScoreAdjust=-900`, `LimitRTPRIO=20`, persistent Mesa shader cache `/var/cache/home-companion/mesa_shader_cache` (`32M`, `MESA_NO_ERROR=1`).
- **Boot & latency helpers:** `quack-perf-tune` (`schedutil` `500 us` up / `20000 us` down, `10 ms` GPU devfreq polling, `ext4` `noatime,commit=60`, USB `autosuspend=-1`, `NOFILE=65536:524288`, touch/display/audio SMP IRQ steering), `quack-wifi-tune` (`power_save off` on AC + `zone.tab` regdom), `NetworkManager-wait-online.service` and `systemd-networkd-wait-online.service` masked.
- **SSH Duck MOTD & `quackfetch`:** `os/common/brand/duck.ascii` (14×32 `#efe9df`), `quackfetch [--json|--no-color]`, and `90-quack-ssh-motd.sh` (interactive SSH TTY only; strictly 0 bytes on non-interactive `ssh host cmd`, `scp`, `rsync`).
- **Scorecard:** `quack-bench` / `quack-bench --json` (supports `QUACK_BENCH_ROOT` for offline rootfs inspection across 18 telemetry metrics).

## 2. Convergent Migrations (`quack-os-migrate`)

`os/common/bin/quack-os-migrate` executes pending `os/migrations/NNNN-*.sh` scripts sequentially under `bash -euo pipefail`:

- **File contract:** Regular non-symlink files, mode `0644`, **no shebang**, matching `^[0-9]{4}-[a-z0-9._-]+\.sh$` (no `/` or `..`).
- **Concurrency:** Non-blocking `flock -n` on an inherited file descriptor (`/run/quack-os-migrate.lock`), never a PID file.
- **Root safety:** When `EUID == 0`, `QUACK_TARGET_ROOT` is unset so live devices cannot be redirected via environment injection.
- **Exit codes:**
  - `0`: atomically writes marker `/var/lib/quack/os-migrations/<name>`.
  - `75` (`EX_TEMPFAIL`): defers without marking complete and stops the queue so the next boot retries cleanly.
  - Any other non-zero code: aborts immediately with that exit code.
- **Fresh builds (`--first-install`):** `os/build-quackos.sh` applies the overlay and runs `quack-os-migrate --first-install` to pre-seed markers without re-running on first boot.

## 3. Adding a New Board (`os/boards/<board>/`)

1. Create `os/boards/<board>/board.env` defining `BOARD_NAME`, `BOARD_ARCH`, `PANEL_W`, `PANEL_H`, `LANDSCAPE_ROT`, `SPLASH_FMT`, `HAS_QCOM_WDT`, and `FW_LOADER`.
2. Create an executable `os/boards/<board>/apply.sh` accepting `<target-rootfs>` as `$1` to install board drop-ins, units, and `/etc/quack-board`.
3. Validate offline with `./os/build-quackos.sh --board <board> --dry-run`.

## 4. Offline & QEMU Validation Gates

```sh
# Syntax check all QuackOS shell scripts
bash -n os/build-quackos.sh os/common/bin/quack-os-migrate os/boards/*/apply.sh os/migrations/*.sh

# Dry-run board overlay assembly
./os/build-quackos.sh --board thinksmart-view --dry-run --skip-splash
./os/build-quackos.sh --board qemu-virt --dry-run --skip-splash

# Full 11-check offline simulation suite
python3 tools/test-quackos-offline.py
python3 tools/test-quackos-offline.py --json
python3 tools/test-quackos-offline.py --case turbo-os-stack --json

# Unified agent evaluation gate (hygiene + offline OS + qemu-virt dry-run)
python3 tools/quack-eval.py --scope os --json
```

### Disposable `qemu-virt` ARM64 VM Boot Gate (`run-qemu-test.sh`)

`os/boards/qemu-virt/run-qemu-test.sh` creates a throwaway `qemu-img` QCOW2 overlay (never modifying the base image), injects an ephemeral Ed25519 SSH key via **SMBIOS Type 11** (`io.systemd.credential.binary:tmpfiles.extra=<b64>`), and verifies `ID=quackos`, `/etc/quack-board == qemu-virt`, zero `systemctl --failed` units, masked `getty@tty1.service`, active `/dev/zram0` swap, `quackfetch --no-color`, and a clean `journalctl -k -b` (saving `boot.txt`, `kernel.txt`, `guest-check.txt`, and `coredumps.txt` on failure).

```sh
# Dry-run: verify ephemeral keygen, SMBIOS Type 11 base64 encoding & QEMU command assembly
./os/boards/qemu-virt/run-qemu-test.sh --dry-run

# Live boot check against an overlaid Debian 13 ARM64 .qcow2 base image
./os/boards/qemu-virt/run-qemu-test.sh \
  --base-image /path/to/quackos-debian13-arm64.qcow2 \
  --out /tmp/quack-qemu-artifacts \
  --timeout 120
```

## 5. Experimental Turbo Kernel Fragments (`ADR 0033`)

> **Safety policy:** The frozen `7.1.3-msm8953` kernel remains the production baseline. Test experimental kernel fragments **strictly in RAM via `fastboot boot`**—never flash `boot` directly with an untested kernel.

- `os/common/kernel/quack-common-turbo.config`: `CONFIG_PREEMPT=y`, `CONFIG_HZ_1000=y`, `CONFIG_LRU_GEN_ENABLED=y` (MGLRU), `CONFIG_SCHED_CLASS_EXT=y`, `lzo-rle` `CONFIG_ZRAM=y` (no `zswap`), `MADVISE` THP, `BBR` + `FQ`, `Kyber`, `CONFIG_KERNEL_LZ4=y`, `-O2`, disabling `AUDIT`/`FTRACE`/`HIBERNATION`/`KEXEC`/`SLUB_DEBUG`.
- `os/boards/thinksmart-view/kernel/quack-msm8953-turbo.config`: builds `EXT4_FS`, `BLK_DEV_DM`, `MMC_SDHCI_MSM`, `DRM_MSM`, `ARM64_ERRATUM_843419`, and ARMv8 CE crypto built-in (note: `CONFIG_DRM_MSM=y` requires `qcom/a530_*.fw` in initramfs, or override back to `CONFIG_DRM_MSM=m`).

```sh
# Merge fragments inside Linux 6.12+ / 7.x tree
export ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu-
make O=build defconfig
./scripts/kconfig/merge_config.sh -m -O build \
  build/.config \
  /path/to/quack/os/common/kernel/quack-common-turbo.config \
  /path/to/quack/os/boards/thinksmart-view/kernel/quack-msm8953-turbo.config
make O=build olddefconfig
make O=build -j"$(nproc)" Image dtbs modules

# Pack temporary boot image and boot strictly from RAM
mkbootimg \
  --kernel build/arch/arm64/boot/Image.gz \
  --dtb build/arch/arm64/boot/dts/qcom/apq8053-lenovo-cd-18781y-camera.dtb \
  --ramdisk /path/to/initramfs.img \
  --pagesize 2048 \
  --cmdline "console=ttyMSM0,115200n8 earlycon root=PARTLABEL=userdata rw rootwait cma=128M" \
  -o /tmp/quack-turbo-boot-test.img
fastboot boot /tmp/quack-turbo-boot-test.img
```

Post-boot verification: check `uname -a`, `zcat /proc/config.gz | grep -E 'PREEMPT=|HZ_1000|LRU_GEN|SCHED_CLASS_EXT|BBR'`, `cat /sys/kernel/mm/lru_gen/enabled`, `sysctl net.ipv4.tcp_congestion_control` (`bbr`), and `journalctl -k -b`.

## 6. `quack-input-boost` DKMS Kernel Driver

Out-of-tree Linux 6.x/7.x module (`os/drivers/quack-input-boost`) that listens directly in the kernel `input_handler` path to touchscreen (`EV_ABS` `ABS_MT_POSITION_X` / `ABS_X`) and hardware wake-key (`KEY_POWER`, `KEY_VOLUMEUP`, `KEY_VOLUMEDOWN`) events and raises each online `cpufreq` policy's `FREQ_QOS_MIN` floor without userspace round-trips.

| Parameter | Default | Range / Behavior |
|---|---|---|
| `boost_ms` | `250` | Clamped to `20..=5000` ms |
| `enabled` | `1` (`true`) | Runtime toggle at `/sys/module/quack_input_boost/parameters/enabled` |
| `max_freq_khz` | `0` | `0` uses `policy->cpuinfo.max_freq`; nonzero caps requested floor in kHz |

```sh
# Native / cross build
make -C os/drivers/quack-input-boost modules
make -C os/drivers/quack-input-boost ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- KDIR=/path/to/linux-build modules

# DKMS install
sudo dkms add ./os/drivers/quack-input-boost
sudo dkms build quack-input-boost/1.0.0
sudo dkms install quack-input-boost/1.0.0

# Safe live insmod/rmmod test
sudo insmod os/drivers/quack-input-boost/quack_input_boost.ko boost_ms=250
cat /sys/devices/system/cpu/cpufreq/policy0/scaling_min_freq
sudo rmmod quack_input_boost
```
