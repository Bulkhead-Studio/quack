---
name: quack-os-board
description: >-
  Workflows, safety rules, and source pointers for QuackOS Debian 13 ARM64
  board overlays, convergent migrations, offline/QEMU gates, experimental
  kernel fragments, and the quack-input-boost cpufreq driver.
---

# QuackOS Appliance, Boards & Kernel Workflow

**Thesis:** Keep QuackOS a minimal, declarative overlay on standard Debian 13 ARM64—preserving `apt`, `systemd`, `udev`, and SSH without forking the OS or production kernel. **Read the linked files in `os/` and `packaging/` for exact sysctl keys, package lists, units, and module parameters.**

## 1. Authoritative Code Locations

- **Common overlay & scripts:** `os/common/` (`packages.txt`, `dpkg/`, `bin/quack-os-migrate`, `bin/quack-perf-tune`, `bin/quack-wifi-tune`, `bin/quack-bench`, `bin/quackfetch`, `systemd/`, `udev/`).
- **Board overlays:** `os/boards/<board>/{board.env,apply.sh}` (`thinksmart-view`, `qemu-virt`).
- **Convergent migrations:** `os/migrations/NNNN-*.sh` (idempotent scripts executed sequentially by `quack-os-migrate`).
- **Turbo drop-ins & kernel/driver:** `packaging/99-quack-appliance.conf`, `packaging/home-companion-turbo.conf`, `os/common/kernel/`, `os/boards/thinksmart-view/kernel/`, `os/drivers/quack-input-boost/`.

## 2. Adding a Migration or Board

- **New migration:** Place a regular, non-symlink `0644` file (no shebang) named `NNNN-short-name.sh` in `os/migrations/`. Must be idempotent; exit `0` to mark complete, `75` (`EX_TEMPFAIL`) to defer cleanly to next boot. Never bypass `quack-os-migrate`'s `flock` lock or root `QUACK_TARGET_ROOT` guard.
- **New board:** Add `os/boards/<board>/board.env` and executable `apply.sh <target-rootfs>`, then dry-run with `os/build-quackos.sh`.
- **Non-negotiable SSH MOTD rule:** Interactive TTY login only—non-interactive `ssh host cmd`, `scp`, and `rsync` must emit strictly **0 bytes**.

## 3. Experimental Kernel & Driver Safety Rule

- Keep the frozen production board kernel intact. Test experimental turbo kernel fragments **strictly in RAM via `fastboot boot`**—never flash an untested kernel directly to the `boot` partition.
- Inspect `os/drivers/quack-input-boost/` (`quack_input_boost.c`, `dkms.conf`) for live module parameters and DKMS packaging.

## 4. Verification Gates (Run Before Commit)

```sh
bash -n os/build-quackos.sh os/common/bin/quack-os-migrate os/boards/*/apply.sh os/migrations/*.sh
./os/build-quackos.sh --board thinksmart-view --dry-run --skip-splash
./os/build-quackos.sh --board qemu-virt --dry-run --skip-splash
./os/boards/qemu-virt/run-qemu-test.sh --dry-run
python3 tools/quack-eval.py --scope os --json
```
