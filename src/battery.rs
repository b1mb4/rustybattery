use crate::paths::Paths;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum BatteryStatus {
    Discharging,
    Charging,
    Full,
    NotCharging,
    Unknown,
}

impl BatteryStatus {
    pub fn from_str_raw(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "discharging" => Self::Discharging,
            "charging" => Self::Charging,
            "full" => Self::Full,
            "not charging" | "not_charging" | "idle" => Self::NotCharging,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Discharging => "Discharging",
            Self::Charging => "Charging",
            Self::Full => "Full",
            Self::NotCharging => "Plugged In (Not Charging)",
            Self::Unknown => "Unknown",
        }
    }

    pub fn is_discharging(&self) -> bool {
        matches!(self, Self::Discharging)
    }
}

/// Unprivileged hardware telemetry from `/sys/class/hwmon` and `/sys/class/drm` (`v0.15.0`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HardwareTelemetry {
    /// Hardware-measured APU/SoC/GPU package power in Watts (e.g. `amdgpu` PPT or dGPU `power1_average`/`power1_input`)
    pub hwmon_power_w: Option<f64>,
    /// Source driver/label for `hwmon_power_w` (e.g. `"amdgpu:PPT"`, `"i915"`)
    pub hwmon_power_source: Option<String>,
    /// GPU utilization percentage (0..100%) from `/sys/class/drm/card*/device/gpu_busy_percent`
    pub gpu_busy_pct: Option<u8>,
    /// CPU package temperature in Celsius (`k10temp`, `coretemp`, `zenpower`, `acpitz`)
    pub cpu_temp_c: Option<f64>,
    /// GPU temperature in Celsius (`amdgpu`, `nouveau`, `i915`, `xe`)
    pub gpu_temp_c: Option<f64>,
    /// NVMe composite temperature in Celsius (`nvme`)
    pub nvme_temp_c: Option<f64>,
    /// Chassis/CPU cooling fan speed in RPM (`asus`, `thinkpad`, `dell_smm`, etc.)
    pub fan_rpm: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatterySnapshot {
    pub timestamp: i64,
    pub device_name: String,
    pub manufacturer: String,
    pub model_name: String,
    pub technology: String,
    /// Exact capacity percentage (calculated from energy_now/energy_full when available, or capacity file)
    pub capacity_pct: f64,
    /// Integer percentage reported by kernel
    pub capacity_int: u8,
    pub status: BatteryStatus,
    /// Current power draw or charge rate in Watts
    pub power_w: f64,
    /// Current energy stored in Watt-hours (Wh)
    pub energy_now_wh: f64,
    /// Full charge capacity in Watt-hours (Wh)
    pub energy_full_wh: f64,
    /// Factory design capacity in Watt-hours (Wh)
    pub energy_design_wh: f64,
    /// Battery health percentage (energy_full / energy_design * 100)
    pub health_pct: f64,
    /// Voltage in Volts
    pub voltage_v: f64,
    /// Charge cycles count
    pub cycle_count: u32,
    /// AC adapter online status
    pub ac_online: bool,
    /// Estimated minutes remaining (until empty when discharging, or until full when charging)
    pub time_remaining_mins: Option<u32>,
    /// Whether the display is currently on (from sysfs backlight/DPMS)
    pub screen_on: bool,
    /// Kernel boot ID (`/proc/sys/kernel/random/boot_id`), used to tell reboots/shutdowns apart from sleep
    pub boot_id: String,
    /// Cumulative seconds spent suspended since boot (`CLOCK_BOOTTIME - CLOCK_MONOTONIC`)
    pub suspended_total_secs: f64,
    /// Optional battery charge limit threshold (`charge_control_end_threshold`, e.g. 80%)
    pub charge_limit_pct: Option<u8>,
    /// Unprivileged hwmon/DRM hardware power, GPU load, temperatures, and fan speed
    #[serde(default)]
    pub hardware: HardwareTelemetry,
}

fn clock_secs(clock: libc::clockid_t) -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec and `clock` is a kernel clock id.
    let rc = unsafe { libc::clock_gettime(clock, &mut ts) };
    if rc != 0 {
        return 0.0;
    }
    ts.tv_sec as f64 + (ts.tv_nsec as f64 / 1_000_000_000.0)
}

/// Seconds since boot, excluding time spent suspended (does not jump on NTP/wall-clock changes).
pub fn monotonic_secs() -> f64 {
    clock_secs(libc::CLOCK_MONOTONIC)
}

/// Seconds since boot, including time spent suspended.
pub fn boottime_secs() -> f64 {
    clock_secs(libc::CLOCK_BOOTTIME)
}

/// Total seconds this boot has spent in suspend (s2idle / S3).
pub fn suspended_total_secs() -> f64 {
    (boottime_secs() - monotonic_secs()).max(0.0)
}

pub fn current_boot_id_in(paths: &Paths) -> String {
    fs::read_to_string(paths.boot_id())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

pub fn current_boot_id() -> String {
    current_boot_id_in(&Paths::real())
}

/// Estimates internal panel + backlight power draw (W) from sysfs backlight brightness.
/// Uses configured `display_min_w` and `display_max_w` from `config.toml` (defaults: 0.8 W to 4.5 W).
pub fn estimate_display_power_w() -> f64 {
    let paths = Paths::real();
    estimate_display_power_w_in(&paths, is_screen_on_in(&paths))
}

pub fn estimate_display_power_w_with(screen_on: bool) -> f64 {
    estimate_display_power_w_in(&Paths::real(), screen_on)
}

pub fn estimate_display_power_w_in(paths: &Paths, screen_on: bool) -> f64 {
    if !screen_on {
        return 0.0;
    }
    let cfg = crate::autopilot::load_autopilot_config();
    let min_w = cfg.display_min_w;
    let max_w = cfg.display_max_w.max(min_w);
    let mid_w = 0.5 * (min_w + max_w);
    let Ok(entries) = fs::read_dir(paths.backlight()) else {
        return mid_w;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let cur = read_trimmed(&p.join("actual_brightness"))
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| read_trimmed(&p.join("brightness")).and_then(|s| s.parse::<f64>().ok()));
        let max = read_trimmed(&p.join("max_brightness")).and_then(|s| s.parse::<f64>().ok());
        if let (Some(cur), Some(max)) = (cur, max) {
            if max > 0.0 {
                let ratio = (cur / max).clamp(0.0, 1.0);
                let is_non_linear = read_trimmed(&p.join("scale"))
                    .is_some_and(|s| s.eq_ignore_ascii_case("non-linear"));
                let linear_ratio = if is_non_linear {
                    ratio.powf(2.2)
                } else {
                    ratio
                };
                return min_w + (max_w - min_w) * linear_ratio;
            }
        }
    }
    mid_w
}

/// A single hardware RAPL package energy reading with its wrap-around range (`max_energy_range_uj`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaplPackageSample {
    pub id: String,
    pub energy_uj: u64,
    pub max_range_uj: u64,
}

fn scan_powercap_dir_package_samples(dir: &Path) -> Vec<RaplPackageSample> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        // Exclude MMIO mirror (`intel-rapl-mmio:*`) to prevent double-counting `package-0`
        if fname.starts_with("intel-rapl-mmio") {
            continue;
        }
        let p = entry.path();
        let Some(name) = read_trimmed(&p.join("name")) else {
            continue;
        };
        if name.starts_with("package-") {
            if let Some(v) = read_u64(&p.join("energy_uj")) {
                if v > 0 {
                    let max_range_uj = read_u64(&p.join("max_energy_range_uj")).unwrap_or(0);
                    out.push(RaplPackageSample {
                        id: fname,
                        energy_uj: v,
                        max_range_uj,
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Reads per-package RAPL `energy_uj` and `max_energy_range_uj` samples (excluding `intel-rapl-mmio:*`).
pub fn read_rapl_packages_in(paths: &Paths) -> Vec<RaplPackageSample> {
    let powercap = paths.powercap();
    let direct = scan_powercap_dir_package_samples(&powercap);
    if !direct.is_empty() {
        return direct;
    }
    let nested = powercap.join("intel-rapl");
    if nested.is_dir() {
        return scan_powercap_dir_package_samples(&nested);
    }
    Vec::new()
}

pub fn read_rapl_packages() -> Vec<RaplPackageSample> {
    read_rapl_packages_in(&Paths::real())
}

/// Computes total RAPL energy delta in microjoules across matching packages, accurately handling
/// 32-bit hardware counter wrap-around via each package's `max_energy_range_uj`.
pub fn compute_rapl_delta_uj(
    prev: &[RaplPackageSample],
    curr: &[RaplPackageSample],
) -> Option<u64> {
    if prev.is_empty() || curr.is_empty() {
        return None;
    }
    let mut total_delta = 0u64;
    let mut matched = false;
    for c in curr {
        let Some(p) = prev.iter().find(|p| p.id == c.id) else {
            continue;
        };
        let delta = if c.energy_uj >= p.energy_uj {
            c.energy_uj - p.energy_uj
        } else {
            let max_range = if p.max_range_uj > 0 {
                p.max_range_uj
            } else {
                c.max_range_uj
            };
            if max_range > p.energy_uj {
                (max_range - p.energy_uj).saturating_add(c.energy_uj)
            } else {
                continue;
            }
        };
        total_delta = total_delta.saturating_add(delta);
        matched = true;
    }
    matched.then_some(total_delta)
}

/// Reads cumulative hardware CPU package energy (`package-*` domains) in microjoules (`energy_uj`)
/// from `/sys/class/powercap` if readable, summing across multi-package systems while excluding
/// `intel-rapl-mmio:*` mirrors.
pub fn read_rapl_package_energy_uj_in(paths: &Paths) -> Option<u64> {
    let pkgs = read_rapl_packages_in(paths);
    if pkgs.is_empty() {
        return None;
    }
    let total = pkgs
        .iter()
        .fold(0u64, |acc, p| acc.saturating_add(p.energy_uj));
    (total > 0).then_some(total)
}

/// Reads cumulative hardware CPU package energy in microjoules (`energy_uj`) from Intel/AMD RAPL if readable.
pub fn read_rapl_package_energy_uj() -> Option<u64> {
    read_rapl_package_energy_uj_in(&Paths::real())
}

fn is_compute_power_hwmon_driver(name_lower: &str) -> bool {
    matches!(
        name_lower,
        "amdgpu"
            | "amd_energy"
            | "zenergy"
            | "zenpower"
            | "nouveau"
            | "i915"
            | "xe"
            | "coretemp"
            | "k10temp"
    )
}

fn read_hwmon_temp_c(dir: &Path) -> Option<f64> {
    let raw = read_i64(&dir.join("temp1_input"))?;
    let c = raw as f64 / 1000.0;
    (-20.0..=125.0).contains(&c).then_some(c)
}

/// Reads unprivileged hardware telemetry from `/sys/class/hwmon` (APU/GPU PPT power, CPU/GPU/NVMe
/// temperatures, fan RPM) and `/sys/class/drm` (`gpu_busy_percent`).
pub fn read_hardware_telemetry_in(paths: &Paths) -> HardwareTelemetry {
    let mut out = HardwareTelemetry::default();
    let mut power_sum_w = 0.0_f64;
    let mut power_sources: Vec<String> = Vec::new();
    let mut fallback_acpi_temp: Option<f64> = None;

    if let Ok(entries) = fs::read_dir(paths.hwmon()) {
        let mut hwmon_dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        hwmon_dirs.sort();

        for dir in hwmon_dirs {
            let Some(name) = read_trimmed(&dir.join("name")) else {
                continue;
            };
            let lower = name.to_lowercase();

            // 1. Compute / APU / GPU power (`power1_average` preferred over `power1_input`),
            // explicitly excluding battery/AC/USB-C power supplies (`BAT0`, `AC0`, `ucsi*`).
            if is_compute_power_hwmon_driver(&lower) {
                if let Some(uw) = read_u64(&dir.join("power1_average"))
                    .or_else(|| read_u64(&dir.join("power1_input")))
                {
                    let w = uw as f64 / 1_000_000.0;
                    if (0.05..250.0).contains(&w) {
                        power_sum_w += w;
                        let label = read_trimmed(&dir.join("power1_label"));
                        let src = match label {
                            Some(lbl) if !lbl.is_empty() => format!("{name}:{lbl}"),
                            _ => name.clone(),
                        };
                        power_sources.push(src);
                    }
                }
            }

            // 2. Temperatures (CPU, GPU, NVMe)
            if matches!(
                lower.as_str(),
                "k10temp" | "coretemp" | "zenpower" | "zenergy" | "cpu_thermal"
            ) {
                if out.cpu_temp_c.is_none() {
                    out.cpu_temp_c = read_hwmon_temp_c(&dir);
                }
            } else if lower == "acpitz" {
                if fallback_acpi_temp.is_none() {
                    fallback_acpi_temp = read_hwmon_temp_c(&dir);
                }
            } else if matches!(lower.as_str(), "amdgpu" | "nouveau" | "i915" | "xe") {
                if out.gpu_temp_c.is_none() {
                    out.gpu_temp_c = read_hwmon_temp_c(&dir);
                }
            } else if lower == "nvme" && out.nvme_temp_c.is_none() {
                out.nvme_temp_c = read_hwmon_temp_c(&dir);
            }

            // 3. Fan RPM
            if out.fan_rpm.is_none()
                && !lower.starts_with("bat")
                && !lower.starts_with("ac")
            {
                if let Some(rpm) = read_u64(&dir.join("fan1_input")) {
                    if rpm <= 20_000 {
                        out.fan_rpm = Some(rpm as u32);
                    }
                }
            }
        }
    }

    if out.cpu_temp_c.is_none() {
        out.cpu_temp_c = fallback_acpi_temp;
    }
    if power_sum_w > 0.05 && !power_sources.is_empty() {
        out.hwmon_power_w = Some(power_sum_w);
        out.hwmon_power_source = Some(power_sources.join("+"));
    }

    // 4. GPU utilization from `/sys/class/drm/card*/device/gpu_busy_percent`
    if let Ok(entries) = fs::read_dir(paths.drm()) {
        let mut max_busy: Option<u8> = None;
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().to_string();
            if !fname.starts_with("card") || fname.contains('-') {
                continue;
            }
            if let Some(pct) = read_u64(&entry.path().join("device/gpu_busy_percent")) {
                let clamped = pct.min(100) as u8;
                max_busy = Some(max_busy.map_or(clamped, |cur| cur.max(clamped)));
            }
        }
        out.gpu_busy_pct = max_busy;
    }

    out
}

/// Reads live unprivileged hardware telemetry from `/sys/class/hwmon` and `/sys/class/drm`.
pub fn read_hardware_telemetry() -> HardwareTelemetry {
    read_hardware_telemetry_in(&Paths::real())
}

fn is_internal_drm_connector(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("-edp-") || lower.contains("-lvds-") || lower.contains("-dsi-")
}

fn backlight_reports_zero_actual(paths: &Paths) -> bool {
    let Ok(entries) = fs::read_dir(paths.backlight()) else {
        return false;
    };
    let mut saw_actual = false;
    for entry in entries.flatten() {
        let p = entry.path();
        let max = read_u64(&p.join("max_brightness")).unwrap_or(0);
        if max == 0 {
            continue;
        }
        if let Some(actual) = read_u64(&p.join("actual_brightness")) {
            saw_actual = true;
            if actual > 0 {
                return false;
            }
        }
    }
    saw_actual
}

pub fn is_screen_on_in(paths: &Paths) -> bool {
    // 1. Inspect connected DRM/KMS connectors first: Wayland compositors blank via KMS DPMS
    // while leaving `backlight/*/bl_power` at `"0"`.
    if let Ok(entries) = fs::read_dir(paths.drm()) {
        let mut saw_connected_with_state = false;
        let mut any_connected_on = false;
        let mut any_external_on = false;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("card") || !name.contains('-') || name.contains("Writeback") {
                continue;
            }
            let p = entry.path();
            let Some(status) = read_trimmed(&p.join("status")) else {
                continue;
            };
            if !status.eq_ignore_ascii_case("connected") {
                continue;
            }
            let dpms = read_trimmed(&p.join("dpms"));
            let enabled = read_trimmed(&p.join("enabled"));
            if dpms.is_none() && enabled.is_none() {
                continue;
            }
            saw_connected_with_state = true;
            let dpms_off = dpms
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case("off"));
            let is_disabled = enabled
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case("disabled"));
            if !dpms_off && !is_disabled {
                any_connected_on = true;
                if !is_internal_drm_connector(&name) {
                    any_external_on = true;
                }
            }
        }
        if saw_connected_with_state {
            if !any_connected_on {
                return false;
            }
            if any_external_on {
                return true;
            }
            return !backlight_reports_zero_actual(paths);
        }
    }

    // 2. Fallback to sysfs backlight `actual_brightness` / `bl_power` when no connected DRM
    // connector exposes `dpms`/`enabled`.
    if let Ok(entries) = fs::read_dir(paths.backlight()) {
        let mut saw_bl = false;
        for entry in entries.flatten() {
            let p = entry.path();
            let max_bl = read_u64(&p.join("max_brightness")).unwrap_or(0);
            let actual_bl = read_u64(&p.join("actual_brightness"));
            if max_bl > 0 && actual_bl == Some(0) {
                saw_bl = true;
                continue;
            }
            if let Some(val) = read_trimmed(&p.join("bl_power")) {
                saw_bl = true;
                if val == "0" {
                    return true;
                }
            } else if max_bl > 0 && actual_bl.is_some_and(|v| v > 0) {
                return true;
            }
        }
        if saw_bl {
            return false;
        }
    }

    true
}

pub fn is_screen_on() -> bool {
    is_screen_on_in(&Paths::real())
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn read_i64(path: &Path) -> Option<i64> {
    read_trimmed(path)?.parse::<i64>().ok()
}

fn read_u64(path: &Path) -> Option<u64> {
    read_i64(path).map(|v| v.unsigned_abs())
}

pub fn find_battery_dirs_in(paths: &Paths) -> Vec<PathBuf> {
    let base = paths.power_supply();
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(dev_type) = read_trimmed(&path.join("type")) {
            if dev_type.eq_ignore_ascii_case("Battery") {
                // Skip peripheral device batteries (Bluetooth mice, gamepads, headphones)
                if let Some(scope) = read_trimmed(&path.join("scope")) {
                    if scope.eq_ignore_ascii_case("Device") {
                        continue;
                    }
                }
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                if name.starts_with("hid-") || name.contains("mouse") || name.contains("keyboard") {
                    continue;
                }
                candidates.push(path);
            }
        }
    }
    candidates.sort();
    candidates
}

/// Finds all system laptop battery directories in `/sys/class/power_supply/`
/// across all Linux hardware platforms (x86_64 ACPI `BAT0`/`BAT1`/`CMB0`, ThinkPad dual batteries,
/// Apple Silicon `macsmc-battery`, ARM/Chromebook `sbs-*`, etc.), while filtering out peripheral
/// HID/Bluetooth batteries (mice, keyboards, headphones, controllers where `scope == "Device"`).
pub fn find_battery_dirs() -> Vec<PathBuf> {
    find_battery_dirs_in(&Paths::real())
}

pub fn is_ac_online_in(paths: &Paths) -> bool {
    let base = paths.power_supply();
    if let Ok(entries) = fs::read_dir(base) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(dev_type) = read_trimmed(&path.join("type")) {
                if (dev_type.eq_ignore_ascii_case("Mains")
                    || dev_type.eq_ignore_ascii_case("USB")
                    || dev_type.eq_ignore_ascii_case("USB_PD"))
                    && read_u64(&path.join("online")) == Some(1)
                {
                    return true;
                }
            }
        }
    }
    false
}

pub fn is_ac_online() -> bool {
    is_ac_online_in(&Paths::real())
}

pub fn read_battery_snapshot() -> Result<BatterySnapshot> {
    read_battery_snapshot_with_paths(&Paths::real())
}

pub fn read_battery_snapshot_with_paths(paths: &Paths) -> Result<BatterySnapshot> {
    let bat_dirs = find_battery_dirs_in(paths);
    let first_dir = bat_dirs
        .first()
        .context("No system battery found in /sys/class/power_supply/")?;

    let device_name = bat_dirs
        .iter()
        .filter_map(|d| d.file_name().map(|s| s.to_string_lossy().to_string()))
        .collect::<Vec<_>>()
        .join("+");

    let manufacturer =
        read_trimmed(&first_dir.join("manufacturer")).unwrap_or_else(|| "Linux".to_string());
    let model_name =
        read_trimmed(&first_dir.join("model_name")).unwrap_or_else(|| "System Battery".to_string());
    let technology =
        read_trimmed(&first_dir.join("technology")).unwrap_or_else(|| "Li-ion".to_string());

    let mut total_energy_now_wh = 0.0;
    let mut total_energy_full_wh = 0.0;
    let mut total_energy_design_wh = 0.0;
    let mut total_power_w = 0.0;
    let mut max_cycles = 0u32;
    let mut voltage_sum_v = 0.0;
    let mut cap_sum = 0u64;
    let mut overall_status = BatteryStatus::Unknown;
    let mut charge_limit_pct: Option<u8> = None;

    for bat_dir in &bat_dirs {
        let status_raw =
            read_trimmed(&bat_dir.join("status")).unwrap_or_else(|| "Unknown".to_string());
        let st = BatteryStatus::from_str_raw(&status_raw);
        if st == BatteryStatus::Discharging || overall_status == BatteryStatus::Unknown {
            overall_status = st;
        } else if st == BatteryStatus::Charging && overall_status != BatteryStatus::Discharging {
            overall_status = BatteryStatus::Charging;
        }

        let cap = read_u64(&bat_dir.join("capacity")).unwrap_or(0).min(100);
        cap_sum += cap;

        if let Some(lim) = read_u64(&bat_dir.join("charge_control_end_threshold")) {
            let lim_u8 = lim.min(100) as u8;
            if lim_u8 > 0 {
                charge_limit_pct = Some(lim_u8);
            }
        }

        let voltage_uv = read_u64(&bat_dir.join("voltage_now"))
            .or_else(|| read_u64(&bat_dir.join("voltage_min_design")))
            .unwrap_or(12_000_000);
        let voltage_v = (voltage_uv as f64 / 1_000_000.0).clamp(3.0, 30.0);
        voltage_sum_v += voltage_v;

        let e_now = if let Some(e_uwh) = read_u64(&bat_dir.join("energy_now")) {
            e_uwh as f64 / 1_000_000.0
        } else if let Some(c_uah) = read_u64(&bat_dir.join("charge_now")) {
            (c_uah as f64 / 1_000_000.0) * voltage_v
        } else {
            0.0
        };

        let e_full = if let Some(e_uwh) = read_u64(&bat_dir.join("energy_full")) {
            e_uwh as f64 / 1_000_000.0
        } else if let Some(c_uah) = read_u64(&bat_dir.join("charge_full")) {
            (c_uah as f64 / 1_000_000.0) * voltage_v
        } else {
            60.0
        };

        let e_design = if let Some(e_uwh) = read_u64(&bat_dir.join("energy_full_design")) {
            e_uwh as f64 / 1_000_000.0
        } else if let Some(c_uah) = read_u64(&bat_dir.join("charge_full_design")) {
            (c_uah as f64 / 1_000_000.0) * voltage_v
        } else {
            e_full
        };

        let p_w = if let Some(p_uw) = read_u64(&bat_dir.join("power_now"))
            .or_else(|| read_u64(&bat_dir.join("power_avg")))
        {
            p_uw as f64 / 1_000_000.0
        } else if let Some(i_ua) = read_u64(&bat_dir.join("current_now"))
            .or_else(|| read_u64(&bat_dir.join("current_avg")))
        {
            (i_ua as f64 / 1_000_000.0) * voltage_v
        } else {
            0.0
        };

        total_energy_now_wh += e_now;
        total_energy_full_wh += e_full;
        total_energy_design_wh += e_design;
        total_power_w += p_w;

        let cyc = read_u64(&bat_dir.join("cycle_count")).unwrap_or(0) as u32;
        if cyc > max_cycles {
            max_cycles = cyc;
        }
    }

    let bat_count = bat_dirs.len().max(1);
    let avg_cap_int = (cap_sum / (bat_count as u64)).min(100) as u8;
    let avg_voltage_v = voltage_sum_v / (bat_count as f64);

    let capacity_pct = if total_energy_full_wh > 1.0 && total_energy_now_wh > 0.0 {
        ((total_energy_now_wh / total_energy_full_wh) * 100.0).clamp(0.0, 100.0)
    } else {
        avg_cap_int as f64
    };
    let capacity_int = if bat_count > 1 && total_energy_full_wh > 1.0 {
        capacity_pct.round().clamp(0.0, 100.0) as u8
    } else {
        avg_cap_int
    };

    let health_pct = if total_energy_design_wh > 1.0 {
        ((total_energy_full_wh / total_energy_design_wh) * 100.0).clamp(0.0, 120.0)
    } else {
        100.0
    };

    let ac_online = is_ac_online_in(paths);

    let time_remaining_mins = if total_power_w > 0.25 {
        match overall_status {
            BatteryStatus::Discharging => {
                let hours = total_energy_now_wh / total_power_w;
                Some((hours * 60.0).round() as u32)
            }
            BatteryStatus::Charging => {
                let needed_wh = (total_energy_full_wh - total_energy_now_wh).max(0.0);
                let hours = needed_wh / total_power_w;
                Some((hours * 60.0).round() as u32)
            }
            _ => None,
        }
    } else {
        None
    };

    let timestamp = chrono::Utc::now().timestamp();

    Ok(BatterySnapshot {
        timestamp,
        device_name,
        manufacturer,
        model_name,
        technology,
        capacity_pct,
        capacity_int,
        status: overall_status,
        power_w: total_power_w,
        energy_now_wh: total_energy_now_wh,
        energy_full_wh: total_energy_full_wh,
        energy_design_wh: total_energy_design_wh,
        health_pct,
        voltage_v: avg_voltage_v,
        cycle_count: max_cycles,
        ac_online,
        time_remaining_mins,
        screen_on: is_screen_on_in(paths),
        boot_id: current_boot_id_in(paths),
        suspended_total_secs: suspended_total_secs(),
        charge_limit_pct,
        hardware: read_hardware_telemetry_in(paths),
    })
}

/// Historical sample imported from UPower `/var/lib/upower/history-*.dat`
#[derive(Debug, Clone)]
pub struct UpowerHistoryPoint {
    pub timestamp: i64,
    pub capacity_pct: f64,
    pub power_w: f64,
    pub status: String,
}

/// Reads UPower's local battery history files across Linux distributions (`/var/lib/upower` or `/var/lib/UPower`)
/// so the user immediately gets historical battery curves on first launch.
pub fn load_upower_history(energy_full_wh: f64) -> Vec<UpowerHistoryPoint> {
    let upower_dir = if Path::new("/var/lib/upower").exists() {
        Path::new("/var/lib/upower")
    } else if Path::new("/var/lib/UPower").exists() {
        Path::new("/var/lib/UPower")
    } else {
        return Vec::new();
    };

    let Ok(entries) = fs::read_dir(upower_dir) else {
        return Vec::new();
    };

    let mut sorted_files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    sorted_files.sort();

    let mut charge_file: Option<PathBuf> = None;
    let mut rate_file: Option<PathBuf> = None;

    for path in sorted_files {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        // Exclude peripheral batteries like phones/controllers/mice
        if name.contains("iPhone")
            || name.contains("Controller")
            || name.contains("Pebble")
            || name.contains("MAJOR")
            || name.contains("generic")
            || name.contains("XO-")
            || name.contains("mouse")
            || name.contains("keyboard")
        {
            continue;
        }
        if name.starts_with("history-charge-") && name.ends_with(".dat") {
            charge_file = Some(path);
        } else if name.starts_with("history-rate-") && name.ends_with(".dat") {
            rate_file = Some(path);
        }
    }

    let Some(c_path) = charge_file else {
        return Vec::new();
    };

    let mut rates: Vec<(i64, f64)> = Vec::new();
    if let Some(r_path) = rate_file {
        if let Ok(content) = fs::read_to_string(r_path) {
            for line in content.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    if let (Ok(ts), Ok(w)) = (parts[0].parse::<i64>(), parts[1].parse::<f64>()) {
                        if ts > 1_000_000_000 && (0.0..250.0).contains(&w) {
                            rates.push((ts, w));
                        }
                    }
                }
            }
        }
    }
    rates.sort_by_key(|r| r.0);

    let mut points = Vec::new();
    if let Ok(content) = fs::read_to_string(c_path) {
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                if let (Ok(ts), Ok(pct)) = (parts[0].parse::<i64>(), parts[1].parse::<f64>()) {
                    if ts <= 1_000_000_000 || pct <= 0.0 || pct > 100.0 {
                        continue;
                    }
                    let status = match parts[2] {
                        "charging" => "Charging",
                        "discharging" => "Discharging",
                        "fully-charged" => "Full",
                        _ => "Unknown",
                    }
                    .to_string();

                    let power_w = match rates.binary_search_by_key(&ts, |&(t, _)| t) {
                        Ok(idx) => Some(rates[idx].1),
                        Err(idx) => {
                            let c1 = idx.checked_sub(1).and_then(|i| rates.get(i));
                            let c2 = rates.get(idx);
                            match (c1, c2) {
                                (Some(&(t1, w1)), Some(&(t2, w2))) => {
                                    if (ts - t1).abs() <= (t2 - ts).abs() && (ts - t1).abs() < 180 {
                                        Some(w1)
                                    } else if (t2 - ts).abs() < 180 {
                                        Some(w2)
                                    } else {
                                        None
                                    }
                                }
                                (Some(&(t1, w1)), None) if (ts - t1).abs() < 180 => Some(w1),
                                (None, Some(&(t2, w2))) if (t2 - ts).abs() < 180 => Some(w2),
                                _ => None,
                            }
                        }
                    };

                    let Some(power_w) = power_w else {
                        continue;
                    };
                    let _ = energy_full_wh;
                    points.push(UpowerHistoryPoint {
                        timestamp: ts,
                        capacity_pct: pct,
                        power_w,
                        status,
                    });
                }
            }
        }
    }

    points
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_telemetry_reads_amdgpu_ppt_thermals_fan_and_excludes_battery_hwmon() {
        let uniq = format!(
            "rb_hwmon_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let root = std::env::temp_dir().join(uniq);
        let h_bat = root.join("sys/class/hwmon/hwmon0");
        let h_gpu = root.join("sys/class/hwmon/hwmon1");
        let h_cpu = root.join("sys/class/hwmon/hwmon2");
        let h_nvme = root.join("sys/class/hwmon/hwmon3");
        let h_fan = root.join("sys/class/hwmon/hwmon4");
        let drm_card = root.join("sys/class/drm/card1/device");
        for d in [&h_bat, &h_gpu, &h_cpu, &h_nvme, &h_fan, &drm_card] {
            fs::create_dir_all(d).unwrap();
        }

        // Battery hwmon MUST be ignored for hwmon_power_w
        fs::write(h_bat.join("name"), "BAT0\n").unwrap();
        fs::write(h_bat.join("power1_input"), "19000000\n").unwrap();

        fs::write(h_gpu.join("name"), "amdgpu\n").unwrap();
        fs::write(h_gpu.join("power1_label"), "PPT\n").unwrap();
        fs::write(h_gpu.join("power1_input"), "6500000\n").unwrap();
        fs::write(h_gpu.join("temp1_input"), "46000\n").unwrap();

        fs::write(h_cpu.join("name"), "k10temp\n").unwrap();
        fs::write(h_cpu.join("temp1_input"), "49500\n").unwrap();

        fs::write(h_nvme.join("name"), "nvme\n").unwrap();
        fs::write(h_nvme.join("temp1_input"), "36000\n").unwrap();

        fs::write(h_fan.join("name"), "asus\n").unwrap();
        fs::write(h_fan.join("fan1_input"), "2400\n").unwrap();

        fs::write(drm_card.join("gpu_busy_percent"), "37\n").unwrap();

        let hw = read_hardware_telemetry_in(&Paths::from_root(&root));
        let _ = fs::remove_dir_all(&root);

        assert!((hw.hwmon_power_w.unwrap() - 6.5).abs() < 1e-6);
        assert_eq!(hw.hwmon_power_source.as_deref(), Some("amdgpu:PPT"));
        assert!((hw.cpu_temp_c.unwrap() - 49.5).abs() < 1e-6);
        assert!((hw.gpu_temp_c.unwrap() - 46.0).abs() < 1e-6);
        assert!((hw.nvme_temp_c.unwrap() - 36.0).abs() < 1e-6);
        assert_eq!(hw.fan_rpm, Some(2400));
        assert_eq!(hw.gpu_busy_pct, Some(37));
    }

    #[test]
    fn rapl_excludes_mmio_mirror_and_handles_counter_wraparound() {
        let uniq = format!(
            "rb_rapl_mmio_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let root = std::env::temp_dir().join(uniq);
        let pkg0 = root.join("sys/class/powercap/intel-rapl:0");
        let mmio0 = root.join("sys/class/powercap/intel-rapl-mmio:0");
        fs::create_dir_all(&pkg0).unwrap();
        fs::create_dir_all(&mmio0).unwrap();

        fs::write(pkg0.join("name"), "package-0\n").unwrap();
        fs::write(pkg0.join("energy_uj"), "1000000\n").unwrap();
        fs::write(pkg0.join("max_energy_range_uj"), "262143328850\n").unwrap();

        // Duplicate MMIO mirror MUST be excluded so package-0 is not double-counted
        fs::write(mmio0.join("name"), "package-0\n").unwrap();
        fs::write(mmio0.join("energy_uj"), "1000000\n").unwrap();

        let paths = Paths::from_root(&root);
        let pkgs = read_rapl_packages_in(&paths);
        let total = read_rapl_package_energy_uj_in(&paths);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].id, "intel-rapl:0");
        assert_eq!(total, Some(1_000_000));

        // Wrap-around test: prev near max_range_uj, curr wrapped past 0
        let prev = [RaplPackageSample {
            id: "intel-rapl:0".to_string(),
            energy_uj: 990_000,
            max_range_uj: 1_000_000,
        }];
        let curr = [RaplPackageSample {
            id: "intel-rapl:0".to_string(),
            energy_uj: 25_000,
            max_range_uj: 1_000_000,
        }];
        assert_eq!(compute_rapl_delta_uj(&prev, &curr), Some(35_000));
    }

    #[test]
    fn dual_battery_capacity_int_is_energy_weighted_and_honors_paths() {
        let uniq = format!(
            "rb_dualbat_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let root = std::env::temp_dir().join(uniq);
        let b0 = root.join("sys/class/power_supply/BAT0");
        let b1 = root.join("sys/class/power_supply/BAT1");
        let bl = root.join("sys/class/backlight/amdgpu_bl0");
        let boot_dir = root.join("proc/sys/kernel/random");
        for d in [&b0, &b1, &bl, &boot_dir] {
            fs::create_dir_all(d).unwrap();
        }

        // BAT0: 24 Wh full, 100% charged (24 Wh now)
        fs::write(b0.join("type"), "Battery\n").unwrap();
        fs::write(b0.join("status"), "Discharging\n").unwrap();
        fs::write(b0.join("capacity"), "100\n").unwrap();
        fs::write(b0.join("energy_full"), "24000000\n").unwrap();
        fs::write(b0.join("energy_now"), "24000000\n").unwrap();
        fs::write(b0.join("energy_full_design"), "24000000\n").unwrap();
        fs::write(b0.join("power_now"), "5000000\n").unwrap();

        // BAT1: 72 Wh full, 20% charged (14.4 Wh now) -> combined 38.4 / 96.0 = 40%
        fs::write(b1.join("type"), "Battery\n").unwrap();
        fs::write(b1.join("status"), "Discharging\n").unwrap();
        fs::write(b1.join("capacity"), "20\n").unwrap();
        fs::write(b1.join("energy_full"), "72000000\n").unwrap();
        fs::write(b1.join("energy_now"), "14400000\n").unwrap();
        fs::write(b1.join("energy_full_design"), "72000000\n").unwrap();
        fs::write(b1.join("power_now"), "5000000\n").unwrap();

        fs::write(bl.join("bl_power"), "1\n").unwrap();
        fs::write(boot_dir.join("boot_id"), "fake-boot-123\n").unwrap();

        let snap = read_battery_snapshot_with_paths(&Paths::from_root(&root)).unwrap();
        let _ = fs::remove_dir_all(&root);

        assert_eq!(snap.capacity_int, 40);
        assert!((snap.capacity_pct - 40.0).abs() < 0.1);
        assert!(!snap.screen_on);
        assert_eq!(snap.boot_id, "fake-boot-123");
    }

    #[test]
    fn screen_state_kms_dpms_off_overrides_bl_power_zero() {
        let uniq = format!(
            "rb_kms_dpms_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let root = std::env::temp_dir().join(uniq);
        let edp = root.join("sys/class/drm/card1-eDP-1");
        let wb = root.join("sys/class/drm/card1-Writeback-1");
        let bl = root.join("sys/class/backlight/amdgpu_bl1");
        for d in [&edp, &wb, &bl] {
            fs::create_dir_all(d).unwrap();
        }

        // Writeback connector reports dpms=On and must be ignored
        fs::write(wb.join("status"), "connected\n").unwrap();
        fs::write(wb.join("dpms"), "On\n").unwrap();

        // Internal panel blanked via Wayland/KMS DPMS while bl_power stays 0
        fs::write(edp.join("status"), "connected\n").unwrap();
        fs::write(edp.join("dpms"), "Off\n").unwrap();
        fs::write(edp.join("enabled"), "enabled\n").unwrap();

        fs::write(bl.join("bl_power"), "0\n").unwrap();
        fs::write(bl.join("actual_brightness"), "28587\n").unwrap();
        fs::write(bl.join("max_brightness"), "65535\n").unwrap();

        let paths = Paths::from_root(&root);
        assert!(!is_screen_on_in(&paths));

        // enabled=disabled also reports screen off even if dpms=On
        fs::write(edp.join("dpms"), "On\n").unwrap();
        fs::write(edp.join("enabled"), "disabled\n").unwrap();
        assert!(!is_screen_on_in(&paths));

        // actual_brightness == 0 with max_brightness > 0 also reports screen off
        fs::write(edp.join("enabled"), "enabled\n").unwrap();
        fs::write(bl.join("actual_brightness"), "0\n").unwrap();
        assert!(!is_screen_on_in(&paths));

        // Active panel with non-zero actual_brightness reports screen on
        fs::write(bl.join("actual_brightness"), "15000\n").unwrap();
        assert!(is_screen_on_in(&paths));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn screen_state_clamshell_dual_connector_stays_on_when_external_on() {
        let uniq = format!(
            "rb_clamshell_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let root = std::env::temp_dir().join(uniq);
        let edp = root.join("sys/class/drm/card1-eDP-1");
        let dp = root.join("sys/class/drm/card1-DP-1");
        let bl = root.join("sys/class/backlight/amdgpu_bl1");
        for d in [&edp, &dp, &bl] {
            fs::create_dir_all(d).unwrap();
        }

        // Lid closed: internal eDP-1 off and backlight at 0, external DP-1 active
        fs::write(edp.join("status"), "connected\n").unwrap();
        fs::write(edp.join("dpms"), "Off\n").unwrap();
        fs::write(edp.join("enabled"), "disabled\n").unwrap();

        fs::write(dp.join("status"), "connected\n").unwrap();
        fs::write(dp.join("dpms"), "On\n").unwrap();
        fs::write(dp.join("enabled"), "enabled\n").unwrap();

        fs::write(bl.join("bl_power"), "4\n").unwrap();
        fs::write(bl.join("actual_brightness"), "0\n").unwrap();
        fs::write(bl.join("max_brightness"), "65535\n").unwrap();

        let paths = Paths::from_root(&root);
        assert!(is_screen_on_in(&paths));

        // When external DP-1 also blanks, screen becomes off
        fs::write(dp.join("dpms"), "Off\n").unwrap();
        assert!(!is_screen_on_in(&paths));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn display_power_prefers_actual_brightness_and_applies_nonlinear_gamma() {
        let uniq = format!(
            "rb_bl_gamma_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let root_lin = std::env::temp_dir().join(format!("{uniq}_lin"));
        let root_nl = std::env::temp_dir().join(format!("{uniq}_nl"));
        let bl_lin = root_lin.join("sys/class/backlight/amdgpu_bl1");
        let bl_nl = root_nl.join("sys/class/backlight/amdgpu_bl1");
        fs::create_dir_all(&bl_lin).unwrap();
        fs::create_dir_all(&bl_nl).unwrap();

        // brightness=1000 (100%) vs actual_brightness=500 (50%) -> must prefer actual_brightness
        for (dir, scale) in [(&bl_lin, "linear\n"), (&bl_nl, "non-linear\n")] {
            fs::write(dir.join("brightness"), "1000\n").unwrap();
            fs::write(dir.join("actual_brightness"), "500\n").unwrap();
            fs::write(dir.join("max_brightness"), "1000\n").unwrap();
            fs::write(dir.join("scale"), scale).unwrap();
        }

        let cfg = crate::autopilot::load_autopilot_config();
        let min_w = cfg.display_min_w;
        let max_w = cfg.display_max_w.max(min_w);

        let w_lin = estimate_display_power_w_in(&Paths::from_root(&root_lin), true);
        let w_nl = estimate_display_power_w_in(&Paths::from_root(&root_nl), true);
        let _ = fs::remove_dir_all(&root_lin);
        let _ = fs::remove_dir_all(&root_nl);

        let expected_lin = min_w + (max_w - min_w) * 0.5;
        let expected_nl = min_w + (max_w - min_w) * 0.5_f64.powf(2.2);
        assert!(
            (w_lin - expected_lin).abs() < 1e-6,
            "expected linear {expected_lin}, got {w_lin}"
        );
        assert!(
            (w_nl - expected_nl).abs() < 1e-6,
            "expected non-linear {expected_nl}, got {w_nl}"
        );
        assert!(w_nl < w_lin);
    }
}
