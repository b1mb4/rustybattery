use crate::apps::AppEnergyTracker;
use crate::autopilot::{thaw_persisted_frozen_apps, SmartAutopilot};
use crate::battery::read_battery_snapshot;
use crate::db::{default_db_path, Database};
use crate::optimize::thaw_owned_user_cgroups;
use crate::statusbar::{write_cached_status, NotificationMonitor};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

pub fn is_stop_requested() -> bool {
    STOP_REQUESTED.load(Ordering::SeqCst)
}

pub fn install_signal_handlers() {
    let handler = handle_shutdown_signal as *const () as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, handler);
    }
}

/// Unbiased rolling-window power estimator (`F-4`) that avoids upward bias on coarse
/// (e.g. 10 mWh step) battery fuel gauges by computing `(e_oldest - e_newest) * 3600 / dt`
/// over a ~60–90 s window and applying the blend uniformly across ticks.
#[derive(Debug, Clone, Default)]
pub struct RollingEnergyEstimator {
    window: VecDeque<(i64, f64)>,
    min_step_wh: Option<f64>,
    smoothed_w: Option<f64>,
}

impl RollingEnergyEstimator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.window.clear();
        self.min_step_wh = None;
        self.smoothed_w = None;
    }

    pub fn observe(&mut self, ts: i64, energy_now_wh: f64, power_now_w: f64, discharging: bool) -> f64 {
        if !discharging {
            self.window.clear();
            self.smoothed_w = None;
            return power_now_w;
        }

        if let Some(&(_, prev_wh)) = self.window.back() {
            if energy_now_wh > prev_wh + 0.05 {
                // Battery was charged
                self.window.clear();
            } else {
                let step = (prev_wh - energy_now_wh).abs();
                if step > 1e-5 {
                    self.min_step_wh = Some(match self.min_step_wh {
                        Some(cur) => cur.min(step),
                        None => step,
                    });
                }
            }
        }

        self.window.push_back((ts, energy_now_wh));
        while self.window.len() > 2 {
            if let Some(&(oldest_ts, _)) = self.window.front() {
                if ts - oldest_ts > 90 {
                    self.window.pop_front();
                } else {
                    break;
                }
            }
        }

        let mut target_w = power_now_w;
        if let (Some(&(t_old, e_old)), Some(&(t_new, e_new))) =
            (self.window.front(), self.window.back())
        {
            let dt = t_new - t_old;
            let de = (e_old - e_new).max(0.0);
            let gauge_step = self.min_step_wh.unwrap_or(0.01);
            if dt >= 60 && de >= 3.0 * gauge_step {
                let p_window = (de * 3600.0) / (dt as f64);
                if p_window > 0.3 && p_window < 120.0 {
                    target_w = if power_now_w > 0.1 {
                        0.5 * power_now_w + 0.5 * p_window
                    } else {
                        p_window
                    };
                }
            }
        }

        let out = match self.smoothed_w {
            Some(prev) => 0.7 * target_w + 0.3 * prev,
            None => target_w,
        };
        self.smoothed_w = Some(out);
        out
    }
}

pub fn systemd_unit_path() -> PathBuf {
    let config_dir = dirs::config_dir()
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".config")
        })
        .join("systemd")
        .join("user");
    let _ = fs::create_dir_all(&config_dir);
    config_dir.join("rustybattery.service")
}

pub fn is_daemon_active(db: &Database) -> bool {
    let now = chrono::Utc::now().timestamp();
    let interval = db
        .get_meta("daemon_interval_secs")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(5);
    let max_age = (interval * 4 + 30).max(75);
    if crate::statusbar::read_cached_status(max_age).is_some() {
        return true;
    }
    if let Some(hb_str) = db.get_meta("daemon_heartbeat_ts") {
        if let Ok(hb) = hb_str.parse::<i64>() {
            if (now - hb).abs() <= max_age {
                return true;
            }
        }
    }
    false
}

/// Computes the adaptive daemon sampling interval: slows down to 3x (15–60s) when plugged in
/// at >=99% (not discharging) or when the screen is off, cutting idle wakeups and CPU use.
pub fn compute_adaptive_interval_secs(
    base_secs: u64,
    snap: &crate::battery::BatterySnapshot,
) -> u64 {
    let base = base_secs.clamp(2, 60);
    let ac_full_idle = snap.ac_online && !snap.status.is_discharging() && snap.capacity_pct >= 99.0;
    if !snap.screen_on || ac_full_idle {
        base.saturating_mul(3).clamp(15, 60)
    } else {
        base
    }
}

pub fn is_service_file_installed() -> bool {
    systemd_unit_path().exists()
}

fn interruptible_sleep(total: Duration) {
    let step = Duration::from_millis(250);
    let mut elapsed = Duration::ZERO;
    while elapsed < total && !STOP_REQUESTED.load(Ordering::SeqCst) {
        let rem = total.saturating_sub(elapsed).min(step);
        thread::sleep(rem);
        elapsed += rem;
    }
}

/// Runs the continuous background collector daemon.
pub fn run_daemon(interval_secs: u64) -> Result<()> {
    install_signal_handlers();
    let db_path = default_db_path();
    let db = Database::open(&db_path)?;
    let _ = thaw_persisted_frozen_apps(&db);
    let _ = thaw_owned_user_cgroups();

    let effective_interval = interval_secs.clamp(2, 60);
    let _ = db.set_meta("daemon_interval_secs", &effective_interval.to_string());

    let high_drain_threshold_w = if let Ok(initial_bat) = read_battery_snapshot() {
        let _ = db.ensure_initial_seed(&initial_bat);
        let _ = db.record_battery_snapshot(&initial_bat);
        (initial_bat.energy_full_wh * 0.36).clamp(18.0, 35.0)
    } else {
        22.0
    };

    spawn_logind_sleep_monitor(db_path.clone());

    let mut tracker = AppEnergyTracker::with_interval(effective_interval);
    let mut notif_monitor = NotificationMonitor::new(high_drain_threshold_w);
    let mut autopilot = SmartAutopilot::new();
    let mut energy_estimator = RollingEnergyEstimator::new();
    let mut prev_snap = read_battery_snapshot().ok();
    let mut pending_snaps: Vec<crate::battery::BatterySnapshot> = Vec::new();
    let mut pending_deltas: Vec<(i64, Vec<crate::apps::AppDeltaUsage>)> = Vec::new();
    let mut last_flush_ts: i64 = 0;
    let mut last_checkpoint_ts: i64 = chrono::Utc::now().timestamp();

    println!(
        "rustybattery daemon started (sampling every {}s, adaptive idle & 30s batched writes -> {})",
        effective_interval,
        db_path.display()
    );

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        let next_interval = prev_snap
            .as_ref()
            .map(|s| compute_adaptive_interval_secs(effective_interval, s))
            .unwrap_or(effective_interval);
        interruptible_sleep(Duration::from_secs(next_interval));
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }

        let now = chrono::Utc::now().timestamp();

        if let Ok(snap) = read_battery_snapshot() {
            let mut slept_gap = false;
            if let Some(prev) = &prev_snap {
                let slept = snap.suspended_total_secs - prev.suspended_total_secs;
                if snap.boot_id == prev.boot_id && slept >= 30.0 {
                    slept_gap = true;
                    let _ = db.record_sleep_session(&crate::db::SleepSession {
                        start_ts: prev.timestamp,
                        end_ts: snap.timestamp,
                        start_pct: prev.capacity_pct,
                        end_pct: snap.capacity_pct,
                        start_wh: prev.energy_now_wh,
                        end_wh: snap.energy_now_wh,
                        on_battery: prev.status.is_discharging() || snap.status.is_discharging(),
                    });
                }
            }
            let status_changed = prev_snap.as_ref().is_some_and(|p| {
                p.status != snap.status
                    || p.ac_online != snap.ac_online
                    || p.screen_on != snap.screen_on
            });

            let power_for_tick = energy_estimator.observe(
                snap.timestamp,
                snap.energy_now_wh,
                snap.power_w,
                snap.status.is_discharging(),
            );

            let (deltas, _) = tracker.sample_delta(
                power_for_tick,
                snap.energy_full_wh,
                snap.status.is_discharging(),
            );
            // Update tmpfs status cache every tick for instant TUI / Waybar / CLI reads
            let _ = write_cached_status(&snap, &deltas);

            let bucket_ts = (snap.timestamp / 300) * 300;
            pending_snaps.push(snap.clone());
            pending_deltas.push((bucket_ts, deltas.clone()));

            let flush_due = last_flush_ts == 0 || now - last_flush_ts >= 30;
            if flush_due || status_changed || slept_gap {
                if db
                    .record_batched_ticks(&pending_snaps, &pending_deltas, Some(now))
                    .is_ok()
                {
                    pending_snaps.clear();
                    pending_deltas.clear();
                    last_flush_ts = now;
                }
                let _ = db.prune_if_due(now);
                if now - last_checkpoint_ts >= 3600 {
                    db.checkpoint_wal_passive();
                    last_checkpoint_ts = now;
                }
            }

            notif_monitor.evaluate(&snap, &deltas);
            notif_monitor.evaluate_budgets(&db, &snap);
            notif_monitor.evaluate_anomalies(&db, &snap, &deltas);
            autopilot.evaluate(&db, &snap, &deltas);
            prev_snap = Some(snap);
        }
    }

    if !pending_snaps.is_empty() || !pending_deltas.is_empty() {
        let now = chrono::Utc::now().timestamp();
        let _ = db.record_batched_ticks(&pending_snaps, &pending_deltas, Some(now));
    }
    db.checkpoint_wal_passive();
    autopilot.thaw_all(&db);
    let _ = thaw_owned_user_cgroups();
    Ok(())
}

fn spawn_sleep_delay_inhibitor() -> Option<std::process::Child> {
    use std::process::Stdio;
    Command::new("systemd-inhibit")
        .args([
            "--what=sleep",
            "--mode=delay",
            "--who=RustyBattery",
            "--why=Running pre-sleep power optimizations",
            "sleep",
            "infinity",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

fn release_child(child: &mut Option<std::process::Child>) {
    if let Some(mut c) = child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// Listens to `systemd-logind` `PrepareForSleep(bool)` via `gdbus monitor` while holding a
/// lightweight `systemd-inhibit --mode=delay` lock so pre-sleep actions (blocking Bluetooth,
/// enforcing `power-saver`, dimming keyboard) always finish before the kernel enters `s2idle`.
fn spawn_logind_sleep_monitor(db_path: PathBuf) {
    thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;

        let mut delay_lock = spawn_sleep_delay_inhibitor();

        while !STOP_REQUESTED.load(Ordering::SeqCst) {
            if delay_lock.is_none() {
                delay_lock = spawn_sleep_delay_inhibitor();
            }
            let Ok(mut child) = Command::new("gdbus")
                .args([
                    "monitor",
                    "--system",
                    "--dest",
                    "org.freedesktop.login1",
                    "--object-path",
                    "/org/freedesktop/login1",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                release_child(&mut delay_lock);
                return;
            };

            let Some(stdout) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                release_child(&mut delay_lock);
                return;
            };
            let mut pre_sleep_snap: Option<crate::battery::BatterySnapshot> = None;

            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if STOP_REQUESTED.load(Ordering::SeqCst) {
                    let _ = child.kill();
                    break;
                }
                if line.contains("PrepareForSleep (true,)")
                    || line.contains("PrepareForSleep (true)")
                {
                    if let (Ok(snap), Ok(db)) = (read_battery_snapshot(), Database::open(&db_path)) {
                        let on_bat = !snap.ac_online && snap.status.is_discharging();
                        crate::autopilot::handle_sleep_transition(&db, true, on_bat);
                        let _ = db.record_battery_snapshot(&snap);
                        pre_sleep_snap = Some(snap);
                    }
                    // Release delay lock immediately so logind proceeds directly into suspend
                    release_child(&mut delay_lock);
                } else if line.contains("PrepareForSleep (false,)")
                    || line.contains("PrepareForSleep (false)")
                {
                    if let (Ok(snap), Ok(db)) = (read_battery_snapshot(), Database::open(&db_path)) {
                        let on_bat = !snap.ac_online && snap.status.is_discharging();
                        crate::autopilot::handle_sleep_transition(&db, false, on_bat);
                        let _ = db.record_battery_snapshot(&snap);
                        if let Some(start) = pre_sleep_snap.take() {
                            if snap.timestamp - start.timestamp >= 30 {
                                let _ = db.record_sleep_session(&crate::db::SleepSession {
                                    start_ts: start.timestamp,
                                    end_ts: snap.timestamp,
                                    start_pct: start.capacity_pct,
                                    end_pct: snap.capacity_pct,
                                    start_wh: start.energy_now_wh,
                                    end_wh: snap.energy_now_wh,
                                    on_battery: start.status.is_discharging() || on_bat,
                                });
                            }
                        }
                    }
                    // Re-arm delay lock for the next suspend cycle
                    if delay_lock.is_none() {
                        delay_lock = spawn_sleep_delay_inhibitor();
                    }
                }
            }
            let _ = child.wait();
            interruptible_sleep(Duration::from_secs(5));
        }

        release_child(&mut delay_lock);
    });
}

pub fn install_systemd_service(interval_secs: u64) -> Result<String> {
    let current_exe = env::current_exe().context("Failed to locate current rustybattery binary")?;

    let local_bin_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("bin");
    let _ = fs::create_dir_all(&local_bin_dir);
    let target_bin = local_bin_dir.join("rustybattery");
    let battery_alias_bin = local_bin_dir.join("battery");

    let exe_to_use = if current_exe != target_bin {
        let _ = fs::remove_file(&target_bin);
        if fs::copy(&current_exe, &target_bin).is_ok() {
            let _ = fs::remove_file(&battery_alias_bin);
            let _ = std::os::unix::fs::symlink(&target_bin, battery_alias_bin);
            target_bin
        } else {
            current_exe
        }
    } else {
        let _ = fs::remove_file(&battery_alias_bin);
        let _ = std::os::unix::fs::symlink(target_bin, battery_alias_bin);
        current_exe
    };

    let unit_path = systemd_unit_path();
    let unit_content = format!(
        "[Unit]
Description=RustyBattery - Phone-Style Laptop Battery & Per-App Energy Tracker
Documentation=https://github.com/b1mb4/rustybattery
After=default.target

[Service]
Type=simple
ExecStart={exe} daemon --interval {interval}
ExecStopPost={exe} resume --all
Restart=always
RestartSec=5
TimeoutStopSec=15
Nice=10
NoNewPrivileges=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryMax=200M

[Install]
WantedBy=default.target
",
        exe = exe_to_use.display(),
        interval = interval_secs.clamp(2, 60)
    );

    fs::write(&unit_path, unit_content)
        .with_context(|| format!("Failed to write {}", unit_path.display()))?;

    let reload = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output();

    let enable = Command::new("systemctl")
        .args(["--user", "enable", "--now", "rustybattery.service"])
        .output();

    match (reload, enable) {
        (Ok(r), Ok(e)) if r.status.success() && e.status.success() => Ok(format!(
            "Installed & started systemd user service: {}\nBinary installed at: {}",
            unit_path.display(),
            exe_to_use.display()
        )),
        _ => Ok(format!(
            "Wrote service file to: {}\nBinary installed at: {}\nTo enable & start in your terminal, run:\n  systemctl --user daemon-reload && systemctl --user enable --now rustybattery.service",
            unit_path.display(),
            exe_to_use.display()
        )),
    }
}

pub fn uninstall_systemd_service() -> Result<String> {
    let _ = thaw_owned_user_cgroups();
    let _ = Command::new("systemctl")
        .args(["--user", "disable", "--now", "rustybattery.service"])
        .output();

    let unit_path = systemd_unit_path();
    if unit_path.exists() {
        fs::remove_file(&unit_path)?;
    }

    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output();

    Ok(format!(
        "Stopped and removed systemd user service ({})",
        unit_path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_energy_estimator_is_unbiased_on_10mwh_quantized_gauge() {
        // Probe F-4: 3.0 W true power with a 10 mWh (0.010 Wh) quantized fuel gauge sampled every 5s
        let mut est = RollingEnergyEstimator::new();
        let true_power_w = 3.0;
        let mut sum_w = 0.0;
        let ticks = 120;
        for i in 0..ticks {
            let ts = i * 5;
            let exact_wh = 50.0 - (true_power_w * (ts as f64) / 3600.0);
            // Quantize to 10 mWh (0.01 Wh) steps
            let quantized_wh = (exact_wh * 100.0).floor() / 100.0;
            let w = est.observe(ts, quantized_wh, true_power_w, true);
            sum_w += w;
        }
        let mean_w = sum_w / (ticks as f64);
        assert!(
            (mean_w - true_power_w).abs() <= true_power_w * 0.03,
            "mean_w={mean_w} deviated by >3% from {true_power_w}"
        );
    }

    #[test]
    fn adaptive_polling_slows_when_ac_full_or_screen_off() {
        let mut snap = crate::battery::BatterySnapshot {
            timestamp: 1_700_000_000,
            device_name: "BAT0".to_string(),
            manufacturer: "Test".to_string(),
            model_name: "Test".to_string(),
            technology: "Li-ion".to_string(),
            capacity_pct: 60.0,
            capacity_int: 60,
            status: crate::battery::BatteryStatus::Discharging,
            power_w: 9.0,
            energy_now_wh: 36.0,
            energy_full_wh: 60.0,
            energy_design_wh: 60.0,
            health_pct: 100.0,
            voltage_v: 12.0,
            cycle_count: 10,
            ac_online: false,
            time_remaining_mins: Some(240),
            screen_on: true,
            boot_id: "b1".to_string(),
            suspended_total_secs: 0.0,
            charge_limit_pct: None,
            hardware: Default::default(),
        };
        // Normal discharging with screen on -> base interval (5s)
        assert_eq!(compute_adaptive_interval_secs(5, &snap), 5);
        // Screen off -> slows to 15s
        snap.screen_on = false;
        assert_eq!(compute_adaptive_interval_secs(5, &snap), 15);
        // Screen on + AC charging at 80% -> stays 5s
        snap.screen_on = true;
        snap.ac_online = true;
        snap.status = crate::battery::BatteryStatus::Charging;
        snap.capacity_pct = 80.0;
        assert_eq!(compute_adaptive_interval_secs(5, &snap), 5);
        // Screen on + AC at 100% Full -> slows to 15s
        snap.status = crate::battery::BatteryStatus::Full;
        snap.capacity_pct = 100.0;
        assert_eq!(compute_adaptive_interval_secs(5, &snap), 15);
    }
}
