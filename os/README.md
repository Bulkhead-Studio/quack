# QuackOS Appliance Profile

**QuackOS** is Project Quack's reproducible, minimal Debian 13 (Trixie) ARM64 appliance profile (`ID=quackos`, `ID_LIKE=debian`). It strips console clutter, trims unused base packages, hardens 2 GB RAM / sudden-unplug durability, and delivers seamless boot continuity (`0.5 s` hardware splash → `/dev/fb0` → DRM Flip Clock) **without forking the Linux kernel or sacrificing `apt`, `systemd`, `udev`, and SSH**.

## Principles

- **Standard Debian 13 underneath:** Keep the verified kernel and out-of-tree drivers untouched; express QuackOS purely as declarative drop-ins, units, and board overlays.
- **Minimal appliance footprint:** `os/common/packages.txt` defines the base package set (explicitly excluding `python3`, `venv`, `pip`, `vim-tiny`, `less`, and extra `locales`), paired with `dpkg/90-quack-nodoc` to strip `/usr/share/{doc,man,locale}/*` (retaining copyrights and `en*` locales).
- **2 GB RAM & sudden power-loss hardening:** Bounded `journald` (`100M` disk / `32M` RAM), `5 s` stop timeout, `kyber` eMMC I/O scheduler, `512 MiB` `lzo-rle` zram + `vm.swappiness=1` (`99-quack-appliance.conf`), and `LLMNR=no`/`MulticastDNS=no` in `systemd-resolved` so `avahi-daemon` owns mDNS.
- **Convergent migrations (Omarchy pattern):** Existing Debian 13 units converge to QuackOS via the same idempotent `os/migrations/NNNN-*.sh` scripts whose markers are pre-seeded on fresh image builds.

## Directory Layout

```text
os/
├── build-quackos.sh                 # Assemble + verify a board overlay into a Debian 13 rootfs
├── README.md
├── common/
│   ├── packages.txt                 # Minimal Debian 13 appliance package manifest
│   ├── bin/
│   │   ├── quack-os-migrate         # Idempotent flock-locked sequential migration runner
│   │   ├── quack-perf-tune          # Multi-board schedutil/devfreq/noatime/IRQ turbo tuner
│   │   ├── quack-wifi-tune          # AC low-latency Wi-Fi power_save + zone.tab regdom helper
│   │   ├── quack-bench              # Zero-dep performance & latency telemetry scorecard
│   │   └── quackfetch               # Warm Ivory Pure Monolith Duck SSH fetch banner
│   ├── dpkg/90-quack-nodoc          # Exclude docs, manpages, and non-English locales
│   ├── modprobe.d/
│   │   └── 90-quack-usb-nosuspend.conf
│   ├── udev/
│   │   ├── 60-quack-io-scheduler.rules
│   │   ├── 60-quack-hw-perms.rules
│   │   └── 99-quack-wifi-lowlatency.rules
│   └── systemd/
│       ├── system.conf.d/10-quack-shutdown.conf
│       ├── system.conf.d/99-quack-nofile.conf
│       ├── user@.service.d/10-quack-shutdown.conf
│       ├── journald.conf.d/10-quack-journald.conf
│       └── resolved.conf.d/10-quack-nomcast.conf
├── migrations/                      # Sequential NNNN-*.sh migrations (mode 0644, no shebang)
│   ├── 0001-mask-getty-tty1.sh
│   ├── 0002-enable-zram-sysctl-kyber.sh
│   ├── 0003-switch-to-quack-fw-loader.sh
│   ├── 0004-enable-quack-boot-splash.sh
│   ├── 0005-install-quack-motd-fetch.sh
│   ├── 0006-accelerate-boot-and-network.sh
│   └── 0007-enable-perf-tune-and-turbo-stack.sh
└── boards/
    ├── thinksmart-view/             # Reference Board #1 (Lenovo ThinkSmart View CD-18781Y)
    │   ├── board.env
    │   ├── 60-quack-qcom-watchdog.conf
    │   └── apply.sh
    └── qemu-virt/                   # Offline CI / QEMU arm64 validation target
        ├── board.env
        ├── apply.sh
        └── run-qemu-test.sh         # Disposable QCOW2 overlay + SMBIOS SSH VM boot gate
```

## How Migrations Work (`quack-os-migrate`)

`quack-os-migrate` runs pending `NNNN-*.sh` scripts sequentially under `bash -euo pipefail`:

- **Concurrency safety:** Acquires a non-blocking `flock -n` on an inherited file descriptor (`/run/quack-os-migrate.lock`), never a PID file.
- **Strict filename validation:** Only regular non-symlink files matching `^[0-9]{4}-[a-z0-9._-]+\.sh$` (no `/` or `..`) are accepted.
- **Root safety:** When `EUID == 0`, `QUACK_TARGET_ROOT` is unset so live devices cannot be redirected via environment injection.
- **Return codes:**
  - `0`: atomically writes completion marker `/var/lib/quack/os-migrations/<name>`.
  - `75` (`EX_TEMPFAIL`): defers without marking complete and stops the queue so the next boot retries cleanly.
  - Any other non-zero code: aborts immediately with that exit code.
- **Fresh images (`--first-install`):** `build-quackos.sh` applies the overlay directly and runs `quack-os-migrate --first-install` to seed markers without re-executing migrations on first boot.

## Adding a New Board

1. Create `os/boards/<board>/board.env` defining `BOARD_NAME`, `BOARD_ARCH`, `PANEL_W`, `PANEL_H`, `LANDSCAPE_ROT`, `SPLASH_FMT`, `HAS_QCOM_WDT`, and `FW_LOADER`.
2. Create an executable `os/boards/<board>/apply.sh` accepting `<target-rootfs>` as `$1` to install board-specific drop-ins, units, and `/etc/quack-board`.
3. Validate offline with `./os/build-quackos.sh --board <board> --dry-run`.

## Offline Testing

```bash
# Syntax check all QuackOS shell scripts
bash -n os/build-quackos.sh os/common/bin/quack-os-migrate os/boards/*/apply.sh os/migrations/*.sh

# Dry-run overlay assembly & verification for both supported boards
./os/build-quackos.sh --board thinksmart-view --dry-run --skip-splash
./os/build-quackos.sh --board qemu-virt --dry-run --skip-splash

# Full offline splash + unit simulation suite (human or agent JSON scorecard)
python3 tools/test-quackos-offline.py
python3 tools/test-quackos-offline.py --json
python3 tools/test-quackos-offline.py --case quackfetch --json

# Unified agent-facing evaluation entrypoint (hygiene + offline OS + qemu-virt dry-run)
python3 tools/quack-eval.py --scope os --json
```

## SSH Duck MOTD & `quackfetch` / `neofetch`

- `os/common/brand/duck.ascii` (14×32 Warm Ivory `#efe9df` Pure Monolith Duck derived from `brand/startup/rig/duck.webp`).
- `os/common/bin/quackfetch` (zero-dependency bash fetch tool with `--json` machine output, symlinked as `/usr/local/bin/neofetch` when real `neofetch` is absent, plus `/etc/xdg/neofetch/config.conf` if real `neofetch` is installed).
- `os/common/profile.d/90-quack-ssh-motd.sh` prints the duck on interactive SSH TTY logins only (strictly 0 bytes on non-interactive `ssh host cmd`, `scp`, and `rsync`).

## Turbo Stack & `quack-bench`

- **Kernel & TCP tuning (`99-quack-appliance.conf`):** Disables TTY autogroup interference (`kernel.sched_autogroup_enabled = 0`) and enables `bbr`, `fq`, `tcp_fastopen = 3`, `tcp_slow_start_after_idle = 0`, `tcp_notsent_lowat = 16384`, and 4 MiB socket buffers.
- **UI & Mesa priority (`home-companion.service` / `home-companion-turbo.conf`):** Pins `home-companion` at `Nice=-10`, `CPUWeight=1000`, `IOWeight=1000`, `IOSchedulingClass=best-effort` (`0`), `MemoryLow=160M`, `OOMScoreAdjust=-900`, `LimitRTPRIO=20`, and persistent Mesa shader cache under `/var/cache/home-companion/mesa_shader_cache` (`32M`, `MESA_NO_ERROR=1`).
- **Boot & hardware latency (`quack-perf-tune`, `quack-wifi-tune`, migrations `0006`–`0007`):** Masks `NetworkManager-wait-online.service` and `systemd-networkd-wait-online.service`, sets `schedutil` rate limits (`500 us` up / `20000 us` down), `10 ms` GPU devfreq polling, `ext4` `noatime,commit=60`, USB `autosuspend=-1`, `NOFILE=65536:524288`, AC Wi-Fi `power_save off` + `zone.tab` regdom, and best-effort touch/display/audio SMP IRQ steering.
- **Telemetry scorecard (`quack-bench`):** Run `quack-bench` (or `quack-bench --json`) on-device or against `QUACK_BENCH_ROOT` to inspect all 18 latency/memory/scheduler metrics.

## Offline Validation & Evaluation (Omarchy-Inspired)

`tools/test-quackos-offline.py` implements **11 offline checks** adapted from `basecamp/omarchy`:

- **Checks 1–7:** Multi-board RLE24/BGRX splash generation, live BMA253 IIO + `/dev/fb0` simulation, 1 MiB `splash` partition preserve/sync/restore + allowlist, `quack-fw-loader` 160-blob benchmark, `systemd-analyze verify` + turbo unit/sysctl checks, `quack-os-migrate` + both board `--dry-run` builds, and `quackfetch` + non-interactive SSH MOTD silence.
- **Checks 8–11:** Real migration replay (`0001..0007`) against a staged rootfs with `flock` / stdin isolation and `EUID == 0` root-safety proof (`QUACK_*_ROOT` ignored), static shell & privilege guards (`shellcheck`, unquoted privileged-heredoc scan, zero-fork verification), `quack-boot-splash` sysfs failure matrix, and the `turbo-os-stack` verification (`quack-perf-tune`, `quack-wifi-tune`, `quack-bench --json`, and `EUID == 0` root safety).

### Disposable `qemu-virt` ARM64 VM Boot Gate (`run-qemu-test.sh`)

`os/boards/qemu-virt/run-qemu-test.sh` boots a throwaway `qemu-img` QCOW2 overlay (never modifying the base image), injects an ephemeral Ed25519 SSH key via SMBIOS Type 11 (`io.systemd.credential.binary:tmpfiles.extra=<b64>`), and asserts `ID=quackos`, `/etc/quack-board == qemu-virt`, zero `systemctl --failed` units, masked `getty@tty1.service`, active `/dev/zram0` swap, `quackfetch --no-color`, and a clean `journalctl -k -b` while saving `boot.txt`, `kernel.txt`, `guest-check.txt` (and `coredumps.txt` on failure).

```bash
# Dry-run: validate ephemeral keygen, SMBIOS Type 11 base64 encoding & QEMU command assembly (no VM booted)
./os/boards/qemu-virt/run-qemu-test.sh --dry-run

# Live boot check against a QuackOS-overlaid Debian 13 ARM64 .qcow2 base image
./os/boards/qemu-virt/run-qemu-test.sh \
  --base-image /path/to/quackos-debian13-arm64.qcow2 \
  --out /tmp/quack-qemu-artifacts \
  --timeout 120
```

## Reference Benchmark

QuackOS tracks [`basecamp/omarchy`](https://github.com/basecamp/omarchy) as an explicit Linux OS craft and validation benchmark—aspiring to match its minimalism, silent boot polish, 2 GB RAM/`zram` discipline, idempotent sequential migrations (`EX_TEMPFAIL` exit `75`, `flock`, stdin isolation), root-safety proofs, and disposable QEMU VM CI validation.
