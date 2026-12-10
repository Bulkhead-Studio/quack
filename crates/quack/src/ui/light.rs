// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Automatic brightness and 16-bit Active Force proximity on the Vishay VCNL4200.
//!
//! The ThinkSmart View has a Vishay VCNL4200 (light and proximity) at 0x51 on the sensor I²C bus,
//! with the kernel's `vcnl4000` driver bound to it (thinksmart-view-debian, driver/vcnl4000).
//! Reading `in_illuminance_raw` through the driver powers the proximity part too (its runtime PM
//! switches both on for 2 s), and the proximity IR LED glows faintly red: polling it every 2 s
//! would keep the LED on. So the body reads directly from the chip over `/dev/i2c-N`: it keeps
//! the ALS on in `ALS_CONF`, and only fires single-shot Active Force proximity pulses (`PS_AF = 1`,
//! `PS_TRIG = 1`, `PS_HD = 1`) before returning `PS_SD = 1` so the IR LED stays dark between pulses.
//!
//! Lux become the two backlight levels (`idle`, `active`) on a curve through three points
//! (dark, a lit room, daylight), interpolated on log(lux). The reading is smoothed (a moving
//! average of log lux) and the levels change only when the light moved by more than
//! [`HYSTERESIS`] decades from the last change, so a passing shadow does nothing; the backlight
//! fades to the new levels (backlight.rs, `Fade`).

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use super::backlight::Levels;

/// VCNL4200 registers (16-bit, little endian).
pub const ALS_CONF: u8 = 0x00;
pub const PS_CONF1_2: u8 = 0x03;
pub const PS_CONF3_MS: u8 = 0x04;
pub const PS_CANC: u8 = 0x05;
pub const PS_DATA: u8 = 0x08;
pub const ALS_DATA: u8 = 0x09;
pub const VCNL4200_ID: u8 = 0x0E;

const ADDRESS: u16 = 0x51;
const I2C_SLAVE_FORCE: u64 = 0x0706;

// PS_CONF1_2 (0x03) bit masks.
const PS_SD_BIT: u16 = 1 << 0;
const PS_IT_MASK: u16 = 0b111 << 1;
const PS_HD_BIT: u16 = 1 << 11;

// PS_CONF3_MS (0x04) bit masks.
const PS_SC_EN_BIT: u16 = 1 << 0;
const PS_TRIG_BIT: u16 = 1 << 2;
const PS_AF_BIT: u16 = 1 << 3;
const PS_MPS_SHIFT: u16 = 5;
const PS_MPS_MASK: u16 = 0b11 << PS_MPS_SHIFT;
const LED_I_SHIFT: u16 = 8;
const LED_I_MASK: u16 = 0b111 << LED_I_SHIFT;

/// Default delay after `PS_TRIG = 1` before reading `PS_DATA` (`9T` integration completes < 5 ms).
const ACTIVE_FORCE_SETTLE: Duration = Duration::from_millis(10);

/// The light changes the levels only past this many decades (about ×1.6) from the last change.
pub const HYSTERESIS: f32 = 0.2;
/// Weight of a new reading in the moving average of log lux (one reading every 2 s: about 10 s).
pub const SMOOTHING: f32 = 0.2;

/// The newest lux, as f32 bits (`u32::MAX`: none yet); written by the sensor thread.
static LUX: AtomicU32 = AtomicU32::new(u32::MAX);
/// Readings so far (the UI feeds each one once).
static SEQ: AtomicU32 = AtomicU32::new(0);

pub fn set_lux(lux: f32) {
    LUX.store(lux.to_bits(), Ordering::Relaxed);
    SEQ.fetch_add(1, Ordering::Release);
}

/// The newest reading and its number.
pub fn lux() -> Option<(u32, f32)> {
    let seq = SEQ.load(Ordering::Acquire);
    match LUX.load(Ordering::Relaxed) {
        u32::MAX => None,
        b => Some((seq, f32::from_bits(b))),
    }
}

/// The newest 16-bit Active Force proximity counts (`u32::MAX`: none yet); written by the sensor thread.
static PROX_RAW: AtomicU32 = AtomicU32::new(u32::MAX);
/// Last proximity baseline that woke the UI (`u32::MAX`: none yet). Tracking cumulative drift from
/// the anchor (instead of adjacent 250 ms sample delta) ensures gradual approaches (e.g.
/// `100 -> 116 -> 132 -> 148`) still wake the idle UI loop cleanly while steady ±2-count noise
/// produces zero idle wakeups.
static PROX_WAKE_ANCHOR: AtomicU32 = AtomicU32::new(u32::MAX);
/// Proximity readings so far (the UI feeds each one once).
static PROX_SEQ: AtomicU32 = AtomicU32::new(0);
/// Bounded ring of recent `(seq, counts, acquired_at)` proximity readings so an idle 1 Hz UI loop
/// replays every 250 ms sensor sample in chronological order with its real acquisition timestamp
/// (preventing batched replay from compressing a slow approach into the 700 ms wave-snooze window).
static PROX_HISTORY: Mutex<VecDeque<(u32, u16, Instant)>> = Mutex::new(VecDeque::new());

const PROX_WAKE_DRIFT_COUNTS: u16 = 20;
const PROX_HISTORY_CAP: usize = 16;

fn should_wake_for_proximity(anchor: &AtomicU32, counts: u16) -> bool {
    let cur_u32 = u32::from(counts);
    loop {
        let prev = anchor.load(Ordering::Acquire);
        if prev == u32::MAX {
            if anchor
                .compare_exchange(u32::MAX, cur_u32, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return false;
            }
            continue;
        }
        if counts.abs_diff(prev as u16) < PROX_WAKE_DRIFT_COUNTS {
            return false;
        }
        if anchor
            .compare_exchange(prev, cur_u32, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
    }
}

pub fn set_proximity_raw(counts: u16) {
    set_proximity_raw_at(counts, Instant::now());
}

fn set_proximity_raw_at(counts: u16, acquired_at: Instant) {
    PROX_RAW.store(u32::from(counts), Ordering::Relaxed);
    {
        let mut hist = PROX_HISTORY.lock().unwrap_or_else(|e| e.into_inner());
        let seq = PROX_SEQ.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if hist.len() >= PROX_HISTORY_CAP {
            hist.pop_front();
        }
        hist.push_back((seq, counts, acquired_at));
    }
    if should_wake_for_proximity(&PROX_WAKE_ANCHOR, counts) {
        super::renderer::wake_ui_loop();
    }
}

/// The newest 16-bit proximity counts and sequence number.
pub fn proximity_raw() -> Option<(u32, u16)> {
    let seq = PROX_SEQ.load(Ordering::Acquire);
    match PROX_RAW.load(Ordering::Relaxed) {
        u32::MAX => None,
        v => Some((seq, v as u16)),
    }
}

/// Returns all buffered proximity samples published after `after_seq` with their real acquisition
/// timestamps in chronological order.
pub fn proximity_samples_since(after_seq: u32) -> Vec<(u32, u16, Instant)> {
    let hist = PROX_HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    hist.iter()
        .copied()
        .filter(|(seq, _, _)| seq.wrapping_sub(after_seq) != 0 && seq.wrapping_sub(after_seq) < 0x8000_0000)
        .collect()
}

/// Sequence number incremented whenever accelerometer handling or rotation is observed.
static MOTION_SEQ: AtomicU32 = AtomicU32::new(0);

pub fn mark_motion_activity() {
    MOTION_SEQ.fetch_add(1, Ordering::Release);
}

pub fn motion_activity_seq() -> u32 {
    MOTION_SEQ.load(Ordering::Acquire)
}

/// The curve: three points (lux, levels), from config `[screen]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Curve {
    pub dark: (f32, Levels),
    pub room: (f32, Levels),
    pub bright: (f32, Levels),
}

impl Default for Curve {
    fn default() -> Self {
        Curve {
            dark: (
                2.0,
                Levels {
                    idle: 40,
                    active: 400,
                },
            ),
            room: (
                200.0,
                Levels {
                    idle: 600,
                    active: 2200,
                },
            ),
            bright: (
                1000.0,
                Levels {
                    idle: 1200,
                    active: 4095,
                },
            ),
        }
    }
}

impl Curve {
    /// The levels at `lux`: log-linear between the points, flat outside them.
    pub fn levels(&self, lux: f32) -> Levels {
        let l = lux.max(0.01).log10();
        let (a, b) = if lux <= self.room.0 {
            (self.dark, self.room)
        } else {
            (self.room, self.bright)
        };
        let (la, lb) = (a.0.max(0.01).log10(), b.0.max(0.01).log10());
        let t = if lb > la {
            ((l - la) / (lb - la)).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let mix = |x: u32, y: u32| (x as f32 + (y as f32 - x as f32) * t).round() as u32;
        Levels {
            idle: mix(a.1.idle, b.1.idle),
            active: mix(a.1.active, b.1.active),
        }
    }

    /// The darkest levels (night mode never goes above them).
    pub fn dark_levels(&self) -> Levels {
        self.dark.1
    }
}

/// Smoothing and hysteresis on top of the curve.
#[derive(Debug, Clone)]
pub struct Auto {
    pub curve: Curve,
    /// The last three readings (log10 lux): their median goes into the average, so one odd
    /// reading (a hand over the sensor) does nothing.
    last: Vec<f32>,
    /// Moving average of log10(lux).
    avg: Option<f32>,
    /// log10(lux) of the levels in use.
    used: Option<f32>,
}

impl Auto {
    pub fn new(curve: Curve) -> Auto {
        Auto {
            curve,
            last: Vec::new(),
            avg: None,
            used: None,
        }
    }

    /// A new reading; returns the new levels when they change.
    pub fn feed(&mut self, lux: f32) -> Option<Levels> {
        self.last.push(lux.max(0.01).log10());
        if self.last.len() > 3 {
            self.last.remove(0);
        }
        let mut m = self.last.clone();
        m.sort_by(f32::total_cmp);
        let l = m[m.len() / 2];
        let avg = match self.avg {
            None => l,
            Some(a) => a + (l - a) * SMOOTHING,
        };
        self.avg = Some(avg);
        match self.used {
            Some(u) if (avg - u).abs() < HYSTERESIS => None,
            _ => {
                self.used = Some(avg);
                Some(self.curve.levels(10f32.powf(avg)))
            }
        }
    }

    /// The levels in use (None before the first reading).
    pub fn levels(&self) -> Option<Levels> {
        self.used.map(|u| self.curve.levels(10f32.powf(u)))
    }
}

/// Abstract 16-bit SMBus word bus for VCNL4200 (hardware I²C or deterministic mock).
pub trait Vcnl4200Bus: Send {
    fn read_word(&self, reg: u8) -> std::io::Result<u16>;
    fn write_word(&self, reg: u8, val: u16) -> std::io::Result<()>;
}

/// Linux `/dev/i2c-N` SMBus word transport targeting VCNL4200 (`0x51`).
pub struct LinuxI2cBus {
    file: File,
}

impl LinuxI2cBus {
    /// Open `/dev/i2c-N` and bind `I2C_SLAVE_FORCE` to address `0x51`.
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let fd = file.as_raw_fd();
        // SAFETY: plain ioctl on our fd; the kernel vcnl4000 driver is bound, hence FORCE.
        if unsafe { libc::ioctl(fd, I2C_SLAVE_FORCE as _, ADDRESS as libc::c_ulong) } < 0 {
            return Err(format!(
                "{}: address 0x51: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { file })
    }
}

impl Vcnl4200Bus for LinuxI2cBus {
    fn read_word(&self, reg: u8) -> std::io::Result<u16> {
        let mut d = [0u8; 4];
        smbus(self.file.as_raw_fd(), true, reg, &mut d)?;
        Ok(u16::from_le_bytes([d[0], d[1]]))
    }

    fn write_word(&self, reg: u8, val: u16) -> std::io::Result<()> {
        let bytes = val.to_le_bytes();
        let mut w = [bytes[0], bytes[1], 0, 0];
        smbus(self.file.as_raw_fd(), false, reg, &mut w)
    }
}

#[derive(Debug)]
struct MockVcnl4200State {
    regs: BTreeMap<u8, u16>,
    ps_data: VecDeque<u16>,
    trig_count: usize,
    #[cfg(test)]
    reject_trigger: bool,
}

/// Deterministic in-memory VCNL4200 mock for unit tests and offline CLI probes.
pub struct MockVcnl4200 {
    state: Mutex<MockVcnl4200State>,
}

impl Default for MockVcnl4200 {
    fn default() -> Self {
        let mut regs = BTreeMap::new();
        regs.insert(ALS_CONF, 0x0001); // ALS_SD = 1 initially
        regs.insert(PS_CONF1_2, PS_SD_BIT); // PS_SD = 1 initially
        regs.insert(PS_CONF3_MS, 0x0000);
        regs.insert(PS_CANC, 0x0000);
        regs.insert(PS_DATA, 0x0000);
        regs.insert(ALS_DATA, 2500); // ~60 lux at IT=0
        regs.insert(VCNL4200_ID, 0x0105);
        Self {
            state: Mutex::new(MockVcnl4200State {
                regs,
                ps_data: VecDeque::new(),
                trig_count: 0,
                #[cfg(test)]
                reject_trigger: false,
            }),
        }
    }
}

impl MockVcnl4200 {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push scripted 16-bit `PS_DATA` samples returned sequentially on each `PS_TRIG`.
    pub fn push_ps_data(&self, samples: &[u16]) {
        let mut guard = self.state.lock().unwrap();
        guard.ps_data.extend(samples.iter().copied());
    }

    /// Override a raw register value (e.g., `ALS_DATA`, `VCNL4200_ID`, `ALS_CONF`).
    pub fn set_reg(&self, reg: u8, val: u16) {
        self.state.lock().unwrap().regs.insert(reg, val);
    }

    /// Read back a register without altering state.
    pub fn reg(&self, reg: u8) -> Option<u16> {
        self.state.lock().unwrap().regs.get(&reg).copied()
    }

    /// Number of Active Force triggers (`PS_TRIG = 1`) observed.
    pub fn trig_count(&self) -> usize {
        self.state.lock().unwrap().trig_count
    }
}

impl Vcnl4200Bus for MockVcnl4200 {
    fn read_word(&self, reg: u8) -> std::io::Result<u16> {
        let guard = self.state.lock().unwrap();
        Ok(guard.regs.get(&reg).copied().unwrap_or(0))
    }

    fn write_word(&self, reg: u8, val: u16) -> std::io::Result<()> {
        let mut guard = self.state.lock().unwrap();
        if reg == PS_CONF3_MS && (val & PS_TRIG_BIT) != 0 {
            #[cfg(test)]
            if guard.reject_trigger {
                return Err(std::io::Error::other("fixture trigger write failure"));
            }
            guard.trig_count += 1;
            if let Some(sample) = guard.ps_data.pop_front() {
                guard.regs.insert(PS_DATA, sample);
            }
            // Hardware self-clears PS_TRIG after starting the single-shot pulse.
            guard.regs.insert(reg, val & !PS_TRIG_BIT);
        } else {
            guard.regs.insert(reg, val);
        }
        Ok(())
    }
}

/// Summary returned by [`Als::probe_vcnl4200`] / [`Vcnl4200Device::probe_vcnl4200`].
#[derive(Debug, Clone, PartialEq)]
pub struct Vcnl4200ProbeResult {
    pub chip_id: Option<u16>,
    pub lux: Option<f32>,
    pub samples_16bit: Vec<u16>,
    pub min_counts: u16,
    pub median_counts: u16,
    pub max_counts: u16,
    pub ir_led_off_after_probe: bool,
}

fn map_led_ma(led_ma: u16) -> u16 {
    match led_ma {
        0..=62 => 0,     // 50 mA
        63..=87 => 1,    // 75 mA
        88..=109 => 2,   // 100 mA
        110..=129 => 3,  // 120 mA
        130..=149 => 4,  // 140 mA
        150..=169 => 5,  // 160 mA
        170..=189 => 6,  // 180 mA
        190.. => 7,      // 200 mA (0b111)
    }
}

fn map_pulses(pulses: u8) -> u16 {
    match pulses {
        0..=1 => 0, // 1 pulse
        2 => 1,     // 2 pulses
        3..=4 => 2, // 4 pulses
        _ => 3,     // 8 pulses
    }
}

fn map_integration_t(integration_t: u8) -> u16 {
    // VCNL4200 datasheet table 6. Codes 6 and 7 are reserved.
    match integration_t {
        0 | 1 => 0b000,
        2 => 0b010,
        3 | 4 => 0b011,
        5..=8 => 0b100,
        _ => 0b101,
    }
}

/// High-level 16-bit VCNL4200 ALS + Active Force proximity driver over any [`Vcnl4200Bus`].
pub struct Vcnl4200Device<B: Vcnl4200Bus> {
    bus: Mutex<B>,
    ps_lock: Mutex<()>,
    scale: f32,
    ps_configured: Mutex<bool>,
}

impl<B: Vcnl4200Bus> Vcnl4200Device<B> {
    /// Initialize ALS on `bus` (leaving proximity shut down with `PS_SD = 1`).
    pub fn open_with_bus(bus: B) -> Result<Self, String> {
        let conf = bus
            .read_word(ALS_CONF)
            .map_err(|e| format!("ALS_CONF: {e}"))?;
        let it = (conf >> 6) & 3;
        if conf & 1 != 0 {
            bus.write_word(ALS_CONF, conf & !1)
                .map_err(|e| format!("ALS_CONF: {e}"))?;
        }
        Ok(Self {
            bus: Mutex::new(bus),
            ps_lock: Mutex::new(()),
            scale: 0.024 / (1 << it) as f32,
            ps_configured: Mutex::new(false),
        })
    }

    pub fn bus(&self) -> &Mutex<B> {
        &self.bus
    }

    /// Read the VCNL4200 chip ID register (`0x0E`).
    pub fn read_chip_id(&self) -> Option<u16> {
        self.bus.lock().unwrap().read_word(VCNL4200_ID).ok()
    }

    /// The proximity part is shut down (`PS_SD`): its IR LED is off.
    pub fn proximity_off(&self) -> Option<bool> {
        let conf = self.bus.lock().unwrap().read_word(PS_CONF1_2).ok()?;
        Some(conf & PS_SD_BIT != 0)
    }

    /// Read ambient illuminance in lux, re-enabling ALS if the kernel driver shut it down.
    pub fn read_lux(&self) -> Option<f32> {
        let bus = self.bus.lock().unwrap();
        let conf = bus.read_word(ALS_CONF).ok()?;
        if conf & 1 != 0 {
            bus.write_word(ALS_CONF, conf & !1).ok()?;
            return None;
        }
        let raw = bus.read_word(ALS_DATA).ok()?;
        Some(raw as f32 * self.scale)
    }

    /// Configure 16-bit Active Force single-shot proximity while keeping `PS_SD = 1` (IR LED off).
    pub fn configure_proximity_active_force(
        &self,
        led_ma: u16,
        pulses: u8,
        integration_t: u8,
    ) -> std::io::Result<()> {
        let _ps = self.ps_lock.lock().unwrap();
        let bus = self.bus.lock().unwrap();

        let it_bits = (map_integration_t(integration_t) << 1) & PS_IT_MASK;
        // PS_DUTY = 0 (1/160), PS_HD = 1 (16-bit output), PS_SD = 1 (IR LED off at rest).
        let conf1_2 = PS_HD_BIT | it_bits | PS_SD_BIT;
        bus.write_word(PS_CONF1_2, conf1_2)?;

        let mps_bits = (map_pulses(pulses) << PS_MPS_SHIFT) & PS_MPS_MASK;
        let led_bits = (map_led_ma(led_ma) << LED_I_SHIFT) & LED_I_MASK;
        // Active Force with typical sunlight cancellation.
        let conf3_ms = led_bits | mps_bits | PS_AF_BIT | PS_SC_EN_BIT;
        bus.write_word(PS_CONF3_MS, conf3_ms)?;

        *self.ps_configured.lock().unwrap() = true;
        Ok(())
    }

    /// Lower pulse energy without changing the sampling cadence or ALS registers.
    pub fn configure_presence(&self, low_power: bool) -> std::io::Result<()> {
        if low_power {
            self.configure_proximity_active_force(50, 2, 9)
        } else {
            self.configure_proximity_active_force(200, 8, 9)
        }
    }

    /// Write the cover-glass crosstalk cancellation baseline into `PS_CANC` (`0x05`).
    pub fn set_crosstalk_cancellation(&self, baseline_counts: u16) -> std::io::Result<()> {
        self.bus.lock().unwrap().write_word(PS_CANC, baseline_counts)
    }

    /// Force proximity into shutdown (`PS_SD = 1` in `0x03`) so the IR LED stays dark.
    pub fn set_proximity_shutdown(&self) -> std::io::Result<()> {
        let _ps = self.ps_lock.lock().unwrap();
        let bus = self.bus.lock().unwrap();
        let conf1_2 = bus.read_word(PS_CONF1_2)?;
        bus.write_word(PS_CONF1_2, conf1_2 | PS_SD_BIT)
    }

    /// Trigger one Active Force 16-bit proximity pulse, wait 10 ms, read `PS_DATA`, and shut down.
    pub fn trigger_and_read_proximity(&self) -> Option<u16> {
        self.trigger_and_read_proximity_with_delay(ACTIVE_FORCE_SETTLE)
    }

    /// Trigger one Active Force 16-bit proximity pulse with a custom settle delay (e.g. `ZERO` in tests).
    pub fn trigger_and_read_proximity_with_delay(&self, delay: Duration) -> Option<u16> {
        let _ps = self.ps_lock.lock().unwrap();
        let (conf1_2_base, conf3_ms_base) = {
            let bus = self.bus.lock().unwrap();
            let conf1_2 = (bus.read_word(PS_CONF1_2).ok()? | PS_HD_BIT) & !PS_SD_BIT;
            let conf3_ms = bus.read_word(PS_CONF3_MS).ok()? | PS_AF_BIT | PS_TRIG_BIT;

            if bus.write_word(PS_CONF1_2, conf1_2).is_err()
                || bus.write_word(PS_CONF3_MS, conf3_ms).is_err()
            {
                let _ = bus.write_word(PS_CONF1_2, conf1_2 | PS_SD_BIT);
                return None;
            }
            (conf1_2, conf3_ms)
        };

        if !delay.is_zero() {
            std::thread::sleep(delay);
        }

        let bus = self.bus.lock().unwrap();
        let sample = bus.read_word(PS_DATA).ok();
        let _ = bus.write_word(PS_CONF3_MS, conf3_ms_base & !PS_TRIG_BIT);
        // Always restore PS_SD = 1 even if PS_DATA read failed so the IR LED never stays on.
        let shutdown_ok = bus.write_word(PS_CONF1_2, conf1_2_base | PS_SD_BIT).is_ok();
        if !shutdown_ok {
            return None;
        }
        sample
    }

    /// Probe chip ID, ambient lux, and `samples` Active Force 16-bit readings, guaranteeing `PS_SD = 1`.
    pub fn probe_vcnl4200(&self, samples: usize) -> Vcnl4200ProbeResult {
        self.probe_vcnl4200_with_delay(samples, ACTIVE_FORCE_SETTLE)
    }

    /// Variant of [`Self::probe_vcnl4200`] with configurable settle delay for deterministic tests.
    pub fn probe_vcnl4200_with_delay(&self, samples: usize, delay: Duration) -> Vcnl4200ProbeResult {
        let chip_id = self.read_chip_id();
        let lux = self.read_lux();
        if !*self.ps_configured.lock().unwrap() {
            let _ = self.configure_presence(false);
        }

        let mut samples_16bit = Vec::with_capacity(samples);
        for _ in 0..samples {
            if let Some(val) = self.trigger_and_read_proximity_with_delay(delay) {
                samples_16bit.push(val);
            }
        }
        let _ = self.set_proximity_shutdown();

        let (min_counts, median_counts, max_counts) = if samples_16bit.is_empty() {
            (0, 0, 0)
        } else {
            let mut sorted = samples_16bit.clone();
            sorted.sort_unstable();
            let min = sorted[0];
            let max = sorted[sorted.len() - 1];
            let median = sorted[sorted.len() / 2];
            (min, median, max)
        };
        let ir_led_off_after_probe = self.proximity_off().unwrap_or(false);

        Vcnl4200ProbeResult {
            chip_id,
            lux,
            samples_16bit,
            min_counts,
            median_counts,
            max_counts,
            ir_led_off_after_probe,
        }
    }
}

/// The VCNL4200 ALS + Active Force proximity sensor over `/dev/i2c-N`.
pub struct Als {
    device: Vcnl4200Device<LinuxI2cBus>,
    path: PathBuf,
}

/// `/dev/i2c-N` of the light sensor: the bus of the IIO device named `vcnl4000`.
pub fn find_bus() -> Option<PathBuf> {
    for e in std::fs::read_dir("/sys/bus/iio/devices").ok()?.flatten() {
        let name = std::fs::read_to_string(e.path().join("name")).unwrap_or_default();
        if name.trim() != "vcnl4000" {
            continue;
        }
        // …/i2c-0/0-0051/iio:device0
        let real = std::fs::canonicalize(e.path()).ok()?;
        let bus = real.parent()?.parent()?.file_name()?.to_str()?.to_string();
        if bus.starts_with("i2c-") {
            return Some(Path::new("/dev").join(bus));
        }
    }
    None
}

fn smbus(fd: i32, read: bool, reg: u8, data: &mut [u8; 4]) -> std::io::Result<()> {
    // struct i2c_smbus_ioctl_data { u8 read_write; u8 command; u32 size; union i2c_smbus_data *data; }
    #[repr(C)]
    struct Args {
        read_write: u8,
        command: u8,
        size: u32,
        data: *mut u8,
    }
    const I2C_SMBUS: u64 = 0x0720;
    const WORD_DATA: u32 = 3;
    let mut a = Args {
        read_write: read as u8,
        command: reg,
        size: WORD_DATA,
        data: data.as_mut_ptr(),
    };
    // SAFETY: the ioctl reads/writes a word through `data` (34 bytes at most for block
    // transfers; a word transfer uses 2, and the buffer has 4).
    let r = unsafe { libc::ioctl(fd, I2C_SMBUS as _, &mut a as *mut Args) };
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl Als {
    /// Opens the bus, switches the light part on (the proximity part is left as it is: off).
    pub fn open(path: &Path) -> Result<Als, String> {
        let bus = LinuxI2cBus::open(path)?;
        let device = Vcnl4200Device::open_with_bus(bus)?;
        Ok(Als {
            device,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The proximity part is shut down (`PS_SD`): its IR LED is off.
    pub fn proximity_off(&self) -> Option<bool> {
        self.device.proximity_off()
    }

    pub fn read_lux(&self) -> Option<f32> {
        self.device.read_lux()
    }

    pub fn configure_presence(&self, low_power: bool) -> std::io::Result<()> {
        self.device.configure_presence(low_power)
    }

    pub fn set_crosstalk_cancellation(&self, baseline_counts: u16) -> std::io::Result<()> {
        self.device.set_crosstalk_cancellation(baseline_counts)
    }

    pub fn trigger_and_read_proximity(&self) -> Option<u16> {
        self.device.trigger_and_read_proximity()
    }

    pub fn trigger_and_read_proximity_with_delay(&self, delay: Duration) -> Option<u16> {
        self.device.trigger_and_read_proximity_with_delay(delay)
    }

    pub fn set_proximity_shutdown(&self) -> std::io::Result<()> {
        self.device.set_proximity_shutdown()
    }

    pub fn probe_vcnl4200(&self, samples: usize) -> Vcnl4200ProbeResult {
        self.device.probe_vcnl4200(samples)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn the_curve_goes_through_its_points_and_stays_flat_outside() {
        let c = Curve::default();
        assert_eq!(c.levels(0.0), c.dark.1);
        assert_eq!(c.levels(2.0), c.dark.1);
        assert_eq!(c.levels(200.0), c.room.1);
        assert_eq!(c.levels(1000.0), c.bright.1);
        assert_eq!(c.levels(50_000.0), c.bright.1);
        // 20 lux: half way between 2 and 200 on a log scale.
        let m = c.levels(20.0);
        assert_eq!(m.active, 1300);
        assert_eq!(m.idle, 320);
        // Monotonic.
        let mut last = 0;
        for lux in [0.5, 1.0, 3.0, 10.0, 30.0, 100.0, 300.0, 600.0, 2000.0] {
            let a = c.levels(lux).active;
            assert!(a >= last, "{lux} lux: {a} < {last}");
            last = a;
        }
    }

    #[test]
    fn small_changes_and_flickers_do_not_move_the_levels() {
        let mut a = Auto::new(Curve::default());
        let first = a.feed(150.0).unwrap();
        // ±20 % around: nothing.
        for lux in [180.0, 120.0, 160.0, 140.0, 175.0] {
            assert_eq!(a.feed(lux), None);
        }
        // One dark reading (a hand over the sensor) is smoothed away.
        assert_eq!(a.feed(1.0), None);
        // The light goes off for good: after a few readings the levels go down.
        let mut changed = None;
        for _ in 0..20 {
            if let Some(l) = a.feed(0.5) {
                changed = Some(l);
            }
        }
        let dark = changed.expect("levels change in the dark");
        assert!(dark.active < first.active);
        assert_eq!(a.levels(), Some(dark));
    }

    #[test]
    fn vcnl4200_failed_trigger_restores_shutdown() {
        let dev = Vcnl4200Device::open_with_bus(MockVcnl4200::new()).unwrap();
        dev.configure_presence(false).unwrap();
        dev.bus().lock().unwrap().state.lock().unwrap().reject_trigger = true;
        assert_eq!(dev.trigger_and_read_proximity_with_delay(Duration::ZERO), None);
        assert_eq!(dev.proximity_off(), Some(true));
    }

    #[test]
    fn vcnl4200_lower_energy_preserves_als_and_shuts_down_between_samples() {
        let dev = Vcnl4200Device::open_with_bus(MockVcnl4200::new()).unwrap();
        let original_lux = dev.read_lux();
        dev.configure_presence(true).unwrap();
        {
            let bus = dev.bus().lock().unwrap();
            let conf = bus.read_word(PS_CONF3_MS).unwrap();
            assert_eq!(conf & LED_I_MASK, 0); // 50 mA
            assert_eq!(conf & PS_MPS_MASK, 1 << PS_MPS_SHIFT); // two pulses
        }
        dev.trigger_and_read_proximity_with_delay(Duration::ZERO).unwrap();
        assert_eq!(dev.proximity_off(), Some(true));
        assert_eq!(dev.read_lux(), original_lux);
    }

    #[test]
    fn vcnl4200_active_force_configures_exact_16bit_registers_and_keeps_led_off() {
        let mock = MockVcnl4200::new();
        let dev = Vcnl4200Device::open_with_bus(mock).unwrap();

        // Opening enables ALS (ALS_SD = 0) and leaves proximity off (PS_SD = 1).
        assert_eq!(dev.proximity_off(), Some(true));
        {
            let bus = dev.bus().lock().unwrap();
            assert_eq!(bus.reg(ALS_CONF).unwrap() & 1, 0);
        }

        dev.configure_proximity_active_force(200, 8, 9).unwrap();
        let (conf1_2, conf3_ms) = {
            let bus = dev.bus().lock().unwrap();
            (
                bus.reg(PS_CONF1_2).unwrap(),
                bus.reg(PS_CONF3_MS).unwrap(),
            )
        };

        // PS_HD = 1 (bit 11), PS_IT = 9T (0b101 << 1), PS_DUTY = 0, PS_SD = 1 (bit 0).
        assert_ne!(conf1_2 & PS_HD_BIT, 0, "PS_HD must be 1 for 16-bit output");
        assert_eq!(conf1_2 & PS_IT_MASK, 0b101 << 1, "PS_IT must be 9T");
        assert_ne!(conf1_2 & PS_SD_BIT, 0, "PS_SD must remain 1 at rest");
        assert_eq!(conf1_2, 0x080B);

        // PS_AF = 1 (bit 3), PS_MPS = 8 pulses (0b11 << 5), PS_SC_EN = 1 (bit 0),
        // LED_I = 200 mA (0b111 << 8), PS_SPO = 0 (bit 11).
        assert_ne!(conf3_ms & PS_AF_BIT, 0, "PS_AF must be enabled");
        assert_eq!(conf3_ms & PS_MPS_MASK, 0b11 << 5);
        assert_ne!(conf3_ms & PS_SC_EN_BIT, 0);
        assert_eq!(conf3_ms & LED_I_MASK, 0b111 << 8);
        assert_eq!(conf3_ms, 0x0769);
    }

    #[test]
    fn vcnl4200_active_force_single_shot_reads_16bit_sample_and_shuts_down() {
        let mock = MockVcnl4200::new();
        mock.push_ps_data(&[1842, 4096]);
        let dev = Vcnl4200Device::open_with_bus(mock).unwrap();
        dev.configure_proximity_active_force(200, 8, 9).unwrap();

        let first = dev.trigger_and_read_proximity_with_delay(Duration::ZERO);
        assert_eq!(first, Some(1842));
        assert_eq!(dev.proximity_off(), Some(true));
        assert_eq!(dev.bus().lock().unwrap().trig_count(), 1);

        let second = dev.trigger_and_read_proximity_with_delay(Duration::ZERO);
        assert_eq!(second, Some(4096));
        assert_eq!(dev.proximity_off(), Some(true));
        assert_eq!(dev.bus().lock().unwrap().trig_count(), 2);

        // Explicit shutdown leaves PS_SD = 1 while keeping PS_HD = 1.
        dev.set_proximity_shutdown().unwrap();
        assert_eq!(dev.proximity_off(), Some(true));
        assert_ne!(
            dev.bus().lock().unwrap().reg(PS_CONF1_2).unwrap() & PS_HD_BIT,
            0
        );
    }

    #[test]
    fn proximity_wake_anchor_catches_gradual_approach_and_ignores_ambient_jitter() {
        let anchor = AtomicU32::new(u32::MAX);
        // Steady ambient jitter around 100 counts must produce zero wakeups.
        for counts in [100u16, 102, 99, 101, 103, 98, 100] {
            assert!(
                !should_wake_for_proximity(&anchor, counts),
                "ambient jitter {counts} must not wake idle UI"
            );
        }
        // Gradual 16-count approach steps (each < 20 adjacent delta) must still wake once
        // cumulative drift from anchor crosses >= 20 counts (`100 -> 116 -> 132`).
        let mut woke_at = Vec::new();
        for counts in [116u16, 132, 148, 148, 132, 116, 100] {
            if should_wake_for_proximity(&anchor, counts) {
                woke_at.push(counts);
            }
        }
        assert!(
            woke_at.contains(&132),
            "gradual approach must wake UI at 132 (+32 over baseline 100), got {woke_at:?}"
        );
        assert!(
            woke_at.contains(&100),
            "gradual departure must also wake UI cleanly, got {woke_at:?}"
        );

        // Buffered sample replay must preserve every confirming sample AND its real acquisition
        // timestamp so a 750 ms excursion does not compress into the 700 ms wave-snooze window.
        let before_seq = PROX_SEQ.load(Ordering::Acquire);
        let t0 = Instant::now();
        for (idx, counts) in [100u16, 116, 132, 148, 148, 132, 116, 100].into_iter().enumerate() {
            set_proximity_raw_at(counts, t0 + Duration::from_millis(idx as u64 * 250));
        }
        let samples = proximity_samples_since(before_seq);
        let replayed: Vec<u16> = samples.iter().map(|(_, c, _)| *c).collect();
        assert_eq!(
            replayed,
            vec![100, 116, 132, 148, 148, 132, 116, 100],
            "all 250ms proximity samples must replay losslessly across idle drains"
        );
        assert_eq!(
            samples.last().unwrap().2.duration_since(samples.first().unwrap().2),
            Duration::from_millis(7 * 250),
            "replayed samples must retain their original sensor acquisition timestamps"
        );
    }

    #[test]
    fn vcnl4200_crosstalk_cancellation_and_probe_summary() {
        let mock = MockVcnl4200::new();
        mock.set_reg(ALS_DATA, 1000);
        mock.push_ps_data(&[320, 310, 335, 315, 325]);
        let dev = Vcnl4200Device::open_with_bus(mock).unwrap();
        dev.set_crosstalk_cancellation(142).unwrap();
        assert_eq!(dev.bus().lock().unwrap().reg(PS_CANC), Some(142));

        let probe = dev.probe_vcnl4200_with_delay(5, Duration::ZERO);
        assert_eq!(probe.chip_id, Some(0x0105));
        assert!((probe.lux.unwrap() - 24.0).abs() < 0.01);
        assert_eq!(probe.samples_16bit, vec![320, 310, 335, 315, 325]);
        assert_eq!(probe.min_counts, 310);
        assert_eq!(probe.median_counts, 320);
        assert_eq!(probe.max_counts, 335);
        assert!(probe.ir_led_off_after_probe);
        assert_eq!(dev.proximity_off(), Some(true));
    }

    #[test]
    fn vcnl4200_concurrent_read_lux_and_proximity_do_not_interfere() {
        let mock = MockVcnl4200::new();
        mock.set_reg(ALS_DATA, 500);
        mock.push_ps_data(&[100; 32]);
        let dev = Arc::new(Vcnl4200Device::open_with_bus(mock).unwrap());
        dev.configure_proximity_active_force(200, 8, 9).unwrap();

        let lux_dev = Arc::clone(&dev);
        let lux_handle = std::thread::spawn(move || {
            for _ in 0..32 {
                let lux = lux_dev.read_lux().unwrap();
                assert!((lux - 12.0).abs() < 0.01);
            }
        });

        for _ in 0..32 {
            assert_eq!(
                dev.trigger_and_read_proximity_with_delay(Duration::ZERO),
                Some(100)
            );
        }
        lux_handle.join().unwrap();
        assert_eq!(dev.proximity_off(), Some(true));
        assert_eq!(dev.bus().lock().unwrap().trig_count(), 32);
    }
}
