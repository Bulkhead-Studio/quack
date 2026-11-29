# QuackOS Experimental Turbo Kernel Fragments

> **Safety Policy (ADR 0033):** The frozen `7.1.3-msm8953` kernel remains the production baseline on Unit 01. Test these Kconfig fragments **strictly in RAM via `fastboot boot`** before ever writing to `boot` flash.

## Fragments

- **`os/common/kernel/quack-common-turbo.config`**: Board-agnostic appliance tuning (`CONFIG_PREEMPT=y`, `CONFIG_HZ_1000=y`, MGLRU `CONFIG_LRU_GEN_ENABLED=y`, `CONFIG_SCHED_CLASS_EXT=y`, `lzo-rle` `CONFIG_ZRAM=y` without `zswap`, `MADVISE` THP, `BBR` + `FQ`, `Kyber`, `CONFIG_KERNEL_LZ4=y`, `-O2`, with `AUDIT`/`FTRACE`/`HIBERNATION`/`KEXEC`/`SLUB_DEBUG` disabled).
- **`os/boards/thinksmart-view/kernel/quack-msm8953-turbo.config`**: ThinkSmart View (`msm8953` / Cortex-A53) delta building `EXT4_FS`, `BLK_DEV_DM`, `MMC_SDHCI_MSM`, `DRM_MSM`, `ARM64_ERRATUM_843419`, and ARMv8 CE crypto built-in.
  - Note: with `CONFIG_DRM_MSM=y`, ensure `qcom/a530_*.fw` is included in the initramfs (or override back to `CONFIG_DRM_MSM=m` if GPU firmware resides only on rootfs).

## Merging Fragments with `merge_config.sh`

From a Linux 6.12+ (or 7.x) kernel source tree with your base `defconfig` or ThinkSmart View config:

```bash
export ARCH=arm64
export CROSS_COMPILE=aarch64-linux-gnu-

# 1. Start from the board base config (e.g. defconfig + msm8953 base)
make O=build defconfig

# 2. Merge common turbo + board turbo fragments
./scripts/kconfig/merge_config.sh -m -O build \
  build/.config \
  /path/to/quack/os/common/kernel/quack-common-turbo.config \
  /path/to/quack/os/boards/thinksmart-view/kernel/quack-msm8953-turbo.config

# 3. Resolve new symbols non-interactively and build Image.gz / Image.lz4 + dtbs
make O=build olddefconfig
make O=build -j"$(nproc)" Image dtbs modules
```

## Safe RAM-Only `fastboot boot` Validation

Never flash `boot` directly on an untested kernel. Boot into RAM once and verify display, touch, audio, Wi-Fi, camera, and `quack_input_boost.ko`:

```bash
# Pack temporary boot image (Image + apq8053-lenovo-cd-18781y-camera.dtb + initramfs)
mkbootimg \
  --kernel build/arch/arm64/boot/Image.gz \
  --dtb build/arch/arm64/boot/dts/qcom/apq8053-lenovo-cd-18781y-camera.dtb \
  --ramdisk /path/to/initramfs.img \
  --pagesize 2048 \
  --cmdline "console=ttyMSM0,115200n8 earlycon root=PARTLABEL=userdata rw rootwait cma=128M" \
  -o /tmp/quack-turbo-boot-test.img

# Boot once from RAM (reboot returns cleanly to the known-good flash kernel)
fastboot boot /tmp/quack-turbo-boot-test.img
```

After rebooting into the test kernel, verify:
- `uname -a` and `zcat /proc/config.gz | grep -E 'PREEMPT=|HZ_1000|LRU_GEN|SCHED_CLASS_EXT|BBR'`
- `cat /sys/kernel/mm/lru_gen/enabled`
- `sysctl net.ipv4.tcp_congestion_control` (`bbr`)
- `journalctl -k -b` clean with zero panics or firmware load errors.
