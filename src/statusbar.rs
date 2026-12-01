use crate::apps::{AppDeltaUsage, AppEnergyTracker};
use crate::autopilot::{is_app_whitelisted, load_autopilot_config};
use crate::battery::{read_battery_snapshot, BatterySnapshot, BatteryStatus};
use crate::db::{default_db_path, AppSummaryRow, Database};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedStatus {
    timestamp: i64,
    battery: BatterySnapshot,
    live_deltas: Vec<AppDeltaUsage>,
}

fn runtime_status_path() -> Option<PathBuf> {
    let dir = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let base = PathBuf::from(dir).join("rustybattery");
    let _ = fs::create_dir_all(&base);
    Some(base.join("status.json"))
}

/// Atomically writes the latest daemon snapshot to `$XDG_RUNTIME_DIR/rustybattery/status.json`.
pub fn write_cached_status(bat: &BatterySnapshot, deltas: &[AppDeltaUsage]) -> Result<()> {
    let Some(path) = runtime_status_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        crate::paths::set_private_dir_mode(parent);
    }
    let tmp = path.with_extension("json.tmp");
    let payload = CachedStatus {
        timestamp: chrono::Utc::now().timestamp(),
        battery: bat.clone(),
        live_deltas: deltas.to_vec(),
    };
    fs::write(&tmp, serde_json::to_vec(&payload)?)?;
    crate::paths::set_private_file_mode(&tmp);
    fs::rename(tmp, path)?;
    Ok(())
}

pub fn read_cached_status(max_age_secs: i64) -> Option<(BatterySnapshot, Vec<AppDeltaUsage>)> {
    let path = runtime_status_path()?;
    let bytes = fs::read(path).ok()?;
    let cached: CachedStatus = serde_json::from_slice(&bytes).ok()?;
    let now = chrono::Utc::now().timestamp();
    if (now - cached.timestamp).abs() <= max_age_secs {
        Some((cached.battery, cached.live_deltas))
    } else {
        None
    }
}

pub fn print_statusbar_config(bar_type: &str) {
    match bar_type.to_lowercase().as_str() {
        "polybar" => {
            println!(
                r#"# Add to ~/.config/polybar/config.ini:
[module/rustybattery]
type = custom/script
exec = battery statusbar --format polybar
interval = 5
click-left = xdg-terminal-exec battery || ghostty -e battery || kitty -e battery &
click-middle = battery optimize --yes &"#
            );
        }
        "tmux" => {
            println!(
                r##"# Add to ~/.tmux.conf:
set -g status-interval 5
set -g status-right "#(battery statusbar --format tmux) | %H:%M""##
            );
        }
        _ => {
            println!(
                r#"// Add to ~/.config/waybar/config.jsonc:
"custom/rustybattery": {{
    "exec": "battery statusbar --format waybar",
    "return-type": "json",
    "interval": 5,
    "format": "{{}}",
    "on-click": "xdg-terminal-exec battery || ghostty -e battery || kitty -e battery || gnome-terminal -- battery",
    "on-click-middle": "battery optimize --yes",
    "tooltip": true
}}"#
            );
        }
    }
}

/// Builds a stable, documented JSON payload for GNOME Shell extensions, Starship, Hyprpanel,
/// AGS, eww, and custom widgets (`battery statusbar --format json`).
pub fn build_statusbar_json_payload(
    bat: &BatterySnapshot,
    apps: &[crate::db::AppSummaryRow],
    top_n: usize,
) -> serde_json::Value {
    let top_apps: Vec<serde_json::Value> = apps
        .iter()
        .take(top_n.max(1))
        .map(|a| {
            serde_json::json!({
                "app_name": a.app_name,
                "category": a.category,
                "battery_pct": (a.battery_pct * 100.0).round() / 100.0,
                "energy_wh": (a.energy_wh * 1000.0).round() / 1000.0,
                "live_power_w": (a.live_power_w * 100.0).round() / 100.0,
                "live_cpu_pct": (a.live_cpu_pct * 10.0).round() / 10.0,
                "live_gpu_pct": (a.live_gpu_pct * 10.0).round() / 10.0,
                "is_frozen": a.is_frozen,
                "is_focused": a.is_focused,
            })
        })
        .collect();
    serde_json::json!({
        "schema_version": 1,
        "timestamp": bat.timestamp,
        "device_name": bat.device_name,
        "capacity_pct": (bat.capacity_pct * 100.0).round() / 100.0,
        "capacity_int": bat.capacity_int,
        "status": bat.status.as_str(),
        "ac_online": bat.ac_online,
        "power_w": (bat.power_w * 100.0).round() / 100.0,
        "energy_now_wh": (bat.energy_now_wh * 100.0).round() / 100.0,
        "energy_full_wh": (bat.energy_full_wh * 100.0).round() / 100.0,
        "health_pct": (bat.health_pct * 10.0).round() / 10.0,
        "cycle_count": bat.cycle_count,
        "charge_limit_pct": bat.charge_limit_pct,
        "time_remaining_mins": bat.time_remaining_mins,
        "hardware": {
            "hwmon_power_w": bat.hardware.hwmon_power_w,
            "hwmon_power_source": bat.hardware.hwmon_power_source,
            "gpu_busy_pct": bat.hardware.gpu_busy_pct,
            "cpu_temp_c": bat.hardware.cpu_temp_c,
            "gpu_temp_c": bat.hardware.gpu_temp_c,
            "nvme_temp_c": bat.hardware.nvme_temp_c,
            "fan_rpm": bat.hardware.fan_rpm,
        },
        "top_apps": top_apps,
    })
}

pub fn run_statusbar(format: &str, top_n: usize, config_snippet: Option<&str>) -> Result<()> {
    if let Some(cfg) = config_snippet {
        print_statusbar_config(cfg);
        return Ok(());
    }

    let db = Database::open(&default_db_path())?;
    let (bat, live_deltas) = if let Some(cached) = read_cached_status(25) {
        cached
    } else {
        let bat = read_battery_snapshot()?;
        let _ = db.ensure_initial_seed(&bat);
        let mut tracker = AppEnergyTracker::new();
        thread::sleep(Duration::from_millis(200));
        let (deltas, _) =
            tracker.sample_delta(bat.power_w, bat.energy_full_wh, bat.status.is_discharging());
        (bat, deltas)
    };

    let since_ts = db.get_last_full_charge_ts();
    let mut apps = db.get_app_breakdown(since_ts, &live_deltas).unwrap_or_default();
    apps.sort_by(|a, b| {
        b.battery_pct
            .partial_cmp(&a.battery_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let icon = match bat.status {
        BatteryStatus::Charging => "⚡",
        BatteryStatus::Full | BatteryStatus::NotCharging => "🔌",
        BatteryStatus::Discharging => {
            if bat.capacity_pct <= 15.0 {
                "🪫"
            } else {
                "🔋"
            }
        }
        BatteryStatus::Unknown => "🔋",
    };

    let time_rem = match bat.time_remaining_mins {
        Some(m) => format!("~{}h {:02}m", m / 60, m % 60),
        None => "calculating".to_string(),
    };

    match format.to_lowercase().as_str() {
        "json" => {
            let payload = build_statusbar_json_payload(&bat, &apps, top_n);
            println!("{}", serde_json::to_string(&payload)?);
        }
        "polybar" => {
            let top_app = apps
                .first()
                .map(|a| format!(" • {}", a.app_name))
                .unwrap_or_default();
            println!(
                "{} {:.0}% ({:.1}W{})",
                icon, bat.capacity_pct, bat.power_w, top_app
            );
        }
        "tmux" | "plain" => {
            println!(
                "{} {:.0}% {:.1}W ({})",
                icon, bat.capacity_pct, bat.power_w, time_rem
            );
        }
        _ => {
            // Waybar JSON format
            let class = match bat.status {
                BatteryStatus::Charging => "charging",
                BatteryStatus::Full | BatteryStatus::NotCharging => "full",
                BatteryStatus::Discharging => {
                    if bat.capacity_pct <= 15.0 {
                        "critical"
                    } else if bat.capacity_pct <= 30.0 {
                        "warning"
                    } else if bat.power_w >= 22.0 {
                        "high-drain"
                    } else {
                        "discharging"
                    }
                }
                BatteryStatus::Unknown => "unknown",
            };

            let mut tooltip_lines = vec![
                format!(
                    "🦀 RustyBattery — {:.1}% ({})",
                    bat.capacity_pct,
                    bat.status.as_str()
                ),
                format!(
                    "⚡ Power: {:.2} W  •  ⏳ {}",
                    bat.power_w, time_rem
                ),
                format!(
                    "🔋 Energy: {:.1} / {:.1} Wh  (Health: {:.1}%)",
                    bat.energy_now_wh, bat.energy_full_wh, bat.health_pct
                ),
                String::new(),
                "🔥 Top Battery Consumers:".to_string(),
            ];

            for (i, app) in apps.iter().take(top_n.max(1)).enumerate() {
                tooltip_lines.push(format!(
                    " {}. {} — {:.1}% ({:.2} Wh · {:.1} W live)",
                    i + 1,
                    app.app_name,
                    app.battery_pct,
                    app.energy_wh,
                    app.live_power_w
                ));
            }

            tooltip_lines.push(String::new());
            tooltip_lines.push("💡 Left-click: Open RustyBattery TUI".to_string());
            tooltip_lines.push("⚡ Middle-click: Run Battery Optimizer".to_string());

            let payload = serde_json::json!({
                "text": format!("{} {:.0}% ({:.1}W)", icon, bat.capacity_pct, bat.power_w),
                "alt": class,
                "tooltip": tooltip_lines.join("\n"),
                "class": class,
                "percentage": bat.capacity_int
            });
            println!("{}", serde_json::to_string(&payload)?);
        }
    }

    Ok(())
}

/// Sends a native desktop notification via `notify-send` (with `gdbus` fallback).
pub fn send_desktop_notification(
    summary: &str,
    body: &str,
    urgency: &str,
    icon: &str,
) -> Result<()> {
    let status = Command::new("notify-send")
        .args([
            "-a",
            "RustyBattery",
            "-u",
            urgency,
            "-i",
            icon,
            summary,
            body,
        ])
        .status();

    if let Ok(st) = status {
        if st.success() {
            return Ok(());
        }
    }

    // Fallback to gdbus org.freedesktop.Notifications
    let _ = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.Notifications",
            "--object-path",
            "/org/freedesktop/Notifications",
            "--method",
            "org.freedesktop.Notifications.Notify",
            "RustyBattery",
            "0",
            icon,
            summary,
            body,
            "[]",
            "{}",
            "5000",
        ])
        .output();

    Ok(())
}

/// Sends an immediate status / alert notification summarizing battery health and top consumer.
pub fn send_status_notification(bat: &BatterySnapshot, top_apps: &[AppSummaryRow]) -> Result<()> {
    let time_rem = match bat.time_remaining_mins {
        Some(m) => format!("~{}h {:02}m left", m / 60, m % 60),
        None => bat.status.as_str().to_string(),
    };

    let summary = format!(
        "🦀 Battery {:.0}% ({:.1} W) — {}",
        bat.capacity_pct, bat.power_w, time_rem
    );

    let mut lines = Vec::new();
    if !top_apps.is_empty() {
        lines.push("Top draining apps:".to_string());
        for (i, a) in top_apps.iter().take(3).enumerate() {
            lines.push(format!(
                "{}. {} ({:.1}% · {:.1}W live)",
                i + 1,
                a.app_name,
                a.battery_pct,
                a.live_power_w
            ));
        }
    }
    lines.push("Run `battery optimize` to stop unused hogs.".to_string());

    let urgency = if bat.status.is_discharging() && bat.capacity_pct <= 15.0 {
        "critical"
    } else {
        "normal"
    };

    send_desktop_notification(&summary, &lines.join("\n"), urgency, "battery-caution")
}

/// Stateful notification monitor used by `rustybattery daemon` to alert the user on
/// sustained high power drain or low battery thresholds without spamming.
pub struct NotificationMonitor {
    pub high_drain_watts: f64,
    consecutive_high_drain_ticks: u32,
    last_high_drain_alert: Option<Instant>,
    alerted_20_pct: bool,
    alerted_10_pct: bool,
    last_budget_alerts: std::collections::HashMap<String, i64>,
    last_budget_check: Option<Instant>,
    budgets_hydrated: bool,
    bg_spike_since: std::collections::HashMap<String, Instant>,
    last_anomaly_alerts: std::collections::HashMap<String, Instant>,
}

/// Returns `true` when an unfocused background app's live draw exceeds normal baseline bounds.
pub fn is_runaway_background_spike(
    live_power_w: f64,
    live_cpu_pct: f64,
    live_gpu_pct: f64,
    hist_avg_w: Option<f64>,
) -> bool {
    let high_load = live_cpu_pct >= 25.0 || live_gpu_pct >= 40.0;
    if !high_load || live_power_w < 3.0 {
        return false;
    }
    match hist_avg_w {
        Some(avg) if avg > 0.1 => live_power_w >= (avg * 2.5).max(3.0),
        _ => live_power_w >= 4.0,
    }
}

impl NotificationMonitor {
    pub fn new(high_drain_watts: f64) -> Self {
        Self {
            high_drain_watts,
            consecutive_high_drain_ticks: 0,
            last_high_drain_alert: None,
            alerted_20_pct: false,
            alerted_10_pct: false,
            last_budget_alerts: std::collections::HashMap::new(),
            last_budget_check: None,
            budgets_hydrated: false,
            bg_spike_since: std::collections::HashMap::new(),
            last_anomaly_alerts: std::collections::HashMap::new(),
        }
    }

    /// Detects unfocused background apps sustaining abnormally high drain for >= 2 minutes on battery
    /// compared against their 7-day active baseline and sends a cooldown-limited alert.
    pub fn evaluate_anomalies(
        &mut self,
        db: &Database,
        bat: &BatterySnapshot,
        deltas: &[AppDeltaUsage],
    ) {
        if !bat.status.is_discharging() {
            self.bg_spike_since.clear();
            return;
        }
        let cfg = load_autopilot_config();
        if !cfg.notifications_enabled {
            self.bg_spike_since.clear();
            return;
        }

        let now = Instant::now();
        let since_7d = chrono::Utc::now().timestamp() - 7 * 86_400;
        let mut active_spikers = std::collections::HashSet::new();

        for d in deltas {
            if d.is_focused
                || d.is_frozen
                || d.category == "System"
                || is_app_whitelisted(&cfg, &d.app_name)
            {
                continue;
            }
            if d.live_power_w >= 3.0 && (d.live_cpu_pct >= 25.0 || d.live_gpu_pct >= 40.0) {
                active_spikers.insert(d.app_name.clone());
                let started = *self
                    .bg_spike_since
                    .entry(d.app_name.clone())
                    .or_insert(now);
                if started.elapsed() >= Duration::from_secs(120) {
                    let cooled = self
                        .last_anomaly_alerts
                        .get(&d.app_name)
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(3600));
                    if cooled {
                        let hist_avg = db.get_app_avg_active_power_w(&d.app_name, since_7d);
                        if is_runaway_background_spike(
                            d.live_power_w,
                            d.live_cpu_pct,
                            d.live_gpu_pct,
                            hist_avg,
                        ) {
                            self.last_anomaly_alerts.insert(d.app_name.clone(), now);
                            let baseline_note = hist_avg
                                .map(|a| format!(" (normal ~{a:.1}W)"))
                                .unwrap_or_default();
                            let _ = send_desktop_notification(
                                &format!("🔥 Background Drain Spike: {}", d.app_name),
                                &format!(
                                    "{} has drawn {:.1}W unfocused for 2m+{baseline_note} (CPU {:.0}%, GPU {:.0}%).\nRun `battery` to inspect or freeze it.",
                                    d.app_name, d.live_power_w, d.live_cpu_pct, d.live_gpu_pct
                                ),
                                "normal",
                                "battery-caution",
                            );
                        }
                    }
                }
            }
        }

        self.bg_spike_since
            .retain(|name, _| active_spikers.contains(name));
    }

    pub fn evaluate_budgets(&mut self, db: &Database, bat: &BatterySnapshot) {
        if !bat.status.is_discharging() {
            return;
        }
        if self
            .last_budget_check
            .is_some_and(|prev| prev.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        self.last_budget_check = Some(Instant::now());

        let cfg = load_autopilot_config();
        if !cfg.notifications_enabled
            || (cfg.app_hourly_budget_pct <= 0.1 && cfg.app_budgets.is_empty())
        {
            return;
        }

        let now = chrono::Utc::now().timestamp();
        if !self.budgets_hydrated {
            self.budgets_hydrated = true;
            if let Some(map) = db.get_meta("budget_alert_cooldowns").and_then(|raw| {
                serde_json::from_str::<std::collections::HashMap<String, i64>>(&raw).ok()
            }) {
                self.last_budget_alerts = map;
            }
        }

        let before_len = self.last_budget_alerts.len();
        self.last_budget_alerts
            .retain(|_, ts| now.saturating_sub(*ts) < 7200);
        let mut changed = self.last_budget_alerts.len() != before_len;

        let since_1h = now - 3600;
        let Ok(rows) = db.get_app_breakdown(since_1h, &[]) else {
            return;
        };
        for row in rows {
            if row.category == "System" || is_app_whitelisted(&cfg, &row.app_name) {
                continue;
            }
            let budget = cfg
                .app_budgets
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&row.app_name))
                .map(|(_, v)| *v)
                .unwrap_or(cfg.app_hourly_budget_pct);
            if budget <= 0.1 || row.battery_pct < budget {
                continue;
            }
            let cooled = self
                .last_budget_alerts
                .get(&row.app_name)
                .map(|&ts| now.saturating_sub(ts) >= 1800)
                .unwrap_or(true);
            if cooled {
                self.last_budget_alerts.insert(row.app_name.clone(), now);
                changed = true;
                let _ = send_desktop_notification(
                    &format!("⚠️ Battery Budget Exceeded: {}", row.app_name),
                    &format!(
                        "{} used {:.1}% battery in the last hour (budget: {:.1}%/hr).\nRun `battery` to inspect or freeze it.",
                        row.app_name, row.battery_pct, budget
                    ),
                    "normal",
                    "battery-caution",
                );
            }
        }

        let serialized = changed
            .then(|| serde_json::to_string(&self.last_budget_alerts).ok())
            .flatten();
        if let Some(json) = serialized {
            let _ = db.set_meta("budget_alert_cooldowns", &json);
        }
    }

    pub fn evaluate(&mut self, bat: &BatterySnapshot, deltas: &[AppDeltaUsage]) {
        let cfg = load_autopilot_config();
        let reset_pct = (cfg.low_battery_pct + 5.0).min(95.0);
        if !bat.status.is_discharging() {
            self.consecutive_high_drain_ticks = 0;
            if bat.capacity_pct > reset_pct {
                self.alerted_20_pct = false;
                self.alerted_10_pct = false;
            }
            return;
        }

        if !cfg.notifications_enabled {
            return;
        }
        let low_pct = cfg.low_battery_pct;
        let crit_pct = cfg.critical_battery_pct;

        let top_live = deltas.first();
        let top_desc = top_live
            .map(|a| format!("Top consumer: {} ({:.1} W)", a.app_name, a.live_power_w))
            .unwrap_or_else(|| "Run `battery optimize` to reduce power draw.".to_string());

        // 1. Check Configurable Low Battery Thresholds
        if bat.capacity_pct <= crit_pct && !self.alerted_10_pct {
            self.alerted_10_pct = true;
            self.alerted_20_pct = true;
            let _ = send_desktop_notification(
                &format!("🪫 Critical Battery: {:.0}% ({:.1} W)", bat.capacity_pct, bat.power_w),
                &format!("{top_desc}\nRun `battery optimize` now to extend battery life."),
                "critical",
                "battery-empty",
            );
            return;
        } else if bat.capacity_pct <= low_pct && !self.alerted_20_pct {
            self.alerted_20_pct = true;
            let _ = send_desktop_notification(
                &format!("⚠️ Low Battery: {:.0}% ({:.1} W)", bat.capacity_pct, bat.power_w),
                &format!("{top_desc}\nTip: Press 'o' in `battery` or run `battery optimize`."),
                "normal",
                "battery-low",
            );
            return;
        }

        // 2. Check Sustained High Power Drain (3 consecutive ticks >= high_drain_watts)
        if bat.power_w >= self.high_drain_watts {
            self.consecutive_high_drain_ticks += 1;
            let cooldown_ok = self
                .last_high_drain_alert
                .map(|t| t.elapsed() >= Duration::from_secs(900))
                .unwrap_or(true);

            if self.consecutive_high_drain_ticks >= 3 && cooldown_ok {
                self.last_high_drain_alert = Some(Instant::now());
                self.consecutive_high_drain_ticks = 0;
                let _ = send_desktop_notification(
                    &format!("🔥 High Battery Drain Detected ({:.1} W)", bat.power_w),
                    &format!("{top_desc}\nRun `battery optimize` to stop background hogs."),
                    "normal",
                    "battery-caution",
                );
            }
        } else {
            self.consecutive_high_drain_ticks = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runaway_background_spike_respects_load_and_historical_baseline() {
        // Low load or low power never triggers
        assert!(!is_runaway_background_spike(2.5, 40.0, 0.0, Some(0.5)));
        assert!(!is_runaway_background_spike(5.0, 10.0, 5.0, Some(0.5)));
        // 3.5W vs normal 0.8W (4.4x baseline) with 35% CPU triggers
        assert!(is_runaway_background_spike(3.5, 35.0, 0.0, Some(0.8)));
        // 3.5W vs normal 2.5W (1.4x baseline) does NOT trigger
        assert!(!is_runaway_background_spike(3.5, 35.0, 0.0, Some(2.5)));
        // High GPU spike with no history requires >= 4.0W
        assert!(!is_runaway_background_spike(3.5, 5.0, 50.0, None));
        assert!(is_runaway_background_spike(4.5, 5.0, 50.0, None));
    }

    #[test]
    fn statusbar_json_payload_exposes_stable_schema_and_hardware_fields() {
        let bat = BatterySnapshot {
            timestamp: 1_760_000_000,
            device_name: "BAT0".to_string(),
            manufacturer: "ASUS".to_string(),
            model_name: "Test".to_string(),
            technology: "Li-ion".to_string(),
            capacity_pct: 82.5,
            capacity_int: 83,
            status: BatteryStatus::Discharging,
            power_w: 9.25,
            energy_now_wh: 50.0,
            energy_full_wh: 60.6,
            energy_design_wh: 67.3,
            health_pct: 90.0,
            voltage_v: 12.1,
            cycle_count: 150,
            ac_online: false,
            time_remaining_mins: Some(324),
            screen_on: true,
            boot_id: "b1".to_string(),
            suspended_total_secs: 0.0,
            charge_limit_pct: Some(80),
            hardware: crate::battery::HardwareTelemetry {
                hwmon_power_w: Some(5.4),
                hwmon_power_source: Some("amdgpu:PPT".to_string()),
                gpu_busy_pct: Some(12),
                cpu_temp_c: Some(54.0),
                gpu_temp_c: Some(49.0),
                nvme_temp_c: Some(36.0),
                fan_rpm: Some(2400),
            },
        };
        let payload = build_statusbar_json_payload(&bat, &[], 3);
        assert_eq!(payload["schema_version"], 1);
        assert_eq!(payload["capacity_int"], 83);
        assert_eq!(payload["status"], "Discharging");
        assert_eq!(payload["charge_limit_pct"], 80);
        assert_eq!(payload["hardware"]["hwmon_power_source"], "amdgpu:PPT");
        assert_eq!(payload["hardware"]["fan_rpm"], 2400);
    }
}
