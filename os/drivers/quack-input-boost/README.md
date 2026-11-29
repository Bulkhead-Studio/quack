# `quack-input-boost` — Out-of-Tree Touchscreen & Wake-Key cpufreq Boost Driver

Minimal Linux 6.x / 7.x kernel module that listens directly to touchscreen (`EV_ABS` `ABS_MT_POSITION_X` / `ABS_X`) and hardware wake-key (`KEY_POWER`, `KEY_VOLUMEUP`, `KEY_VOLUMEDOWN`) events inside the kernel `input_handler` path and raises each online `cpufreq` policy's `FREQ_QOS_MIN` floor for `boost_ms` milliseconds without userspace round-trips.

## Parameters

| Parameter | Default | Range / Behavior |
|---|---|---|
| `boost_ms` | `250` | Clamped to `20..=5000` ms |
| `enabled` | `1` (`true`) | Runtime enable/disable via `/sys/module/quack_input_boost/parameters/enabled` |
| `max_freq_khz` | `0` | `0` uses `policy->cpuinfo.max_freq`; nonzero caps the requested floor in kHz |

## Building

### Native ARM64 (with `linux-headers-$(uname -r)` installed)

```bash
make -C os/drivers/quack-input-boost modules
```

### Cross-compiling for `arm64`

```bash
make -C os/drivers/quack-input-boost \
  ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- \
  KDIR=/path/to/linux-build modules
```

### DKMS

```bash
sudo dkms add ./os/drivers/quack-input-boost
sudo dkms build quack-input-boost/1.0.0
sudo dkms install quack-input-boost/1.0.0
```

## Safe Live Test (`insmod` / `rmmod`)

```bash
sudo insmod os/drivers/quack-input-boost/quack_input_boost.ko boost_ms=250
dmesg | tail -n 10
# Touch the panel or press volume/power, then inspect cpufreq scaling_min_freq:
cat /sys/devices/system/cpu/cpufreq/policy0/scaling_min_freq
# Cleanly drop all FREQ_QOS_MIN requests and detach input handles:
sudo rmmod quack_input_boost
```
