use crate::battery::{read_battery_snapshot, BatterySnapshot};
use crate::db::{AppSummaryRow, BatteryHealthPoint, Database, PeriodDrainStats};
use anyhow::Result;
use chrono::{Local, TimeZone};
use serde::Serialize;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ReportFormat {
    Markdown,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ExportFormat {
    Csv,
    Prometheus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
}

/// Escapes label values according to the Prometheus text exposition format.
pub fn escape_prometheus_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// Escapes cell text for Markdown tables.
pub fn escape_markdown_cell(s: &str) -> String {
    s.replace('|', "\\|").replace(['\r', '\n'], " ")
}

/// Escapes a CSV field according to RFC 4180.
pub fn escape_csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Writes `content` to `path` atomically via a temporary sibling file with `0600` permissions.
/// Never alters permissions on pre-existing parent directories (such as `/tmp` or `~/Downloads`).
pub fn write_atomic_text(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
            crate::paths::set_private_dir_mode(parent);
        }
    }
    let tmp_path = crate::paths::unique_temp_sibling(path);
    fs::write(&tmp_path, content)?;
    crate::paths::set_private_file_mode(&tmp_path);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(tmp_path);
        return Err(e.into());
    }
    Ok(())
}

fn emit_output(output: Option<&Path>, text: &str) -> Result<()> {
    if let Some(path) = output {
        write_atomic_text(path, text)?;
        println!("✅ Wrote {}", path.display());
    } else {
        print!("{text}");
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct WakeupSourceEntry {
    pub name: String,
    pub active_count: u64,
    pub event_count: u64,
    pub wakeup_count: u64,
    pub total_time_ms: u64,
}

/// Parses `/sys/kernel/debug/wakeup_sources` (where Linux prints `%-12s\t%lu\t\t%lu...` with
/// double tabs between numeric columns) and returns active sources sorted by `total_time_ms` desc (`N-3`).
pub fn parse_wakeup_sources_str(content: &str) -> Vec<WakeupSourceEntry> {
    let mut entries = Vec::new();
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line
            .split('\t')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if cols.len() >= 7 {
            let Ok(active_count) = cols[1].parse::<u64>() else {
                continue;
            };
            let name = cols[0].to_string();
            let event_count = cols[2].parse::<u64>().unwrap_or(0);
            let wakeup_count = cols[3].parse::<u64>().unwrap_or(0);
            let total_time_ms = cols[6].parse::<u64>().unwrap_or(0);
            if !name.is_empty() && (active_count > 0 || total_time_ms > 0) {
                entries.push(WakeupSourceEntry {
                    name,
                    active_count,
                    event_count,
                    wakeup_count,
                    total_time_ms,
                });
            }
        }
    }
    entries.sort_by(|a, b| {
        b.total_time_ms
            .cmp(&a.total_time_ms)
            .then_with(|| b.active_count.cmp(&a.active_count))
    });
    entries
}

fn read_wakeup_u64(dir: &Path, file: &str) -> u64 {
    fs::read_to_string(dir.join(file))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Reads the world-readable `/sys/class/wakeup/wakeup*` sysfs hierarchy (`N-3`).
pub fn read_wakeup_sources_from_sysfs(base: &Path) -> Result<Vec<WakeupSourceEntry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(base)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(name_raw) = fs::read_to_string(path.join("name")) else {
            continue;
        };
        let name = name_raw.trim().to_string();
        if name.is_empty() {
            continue;
        }
        let active_count = read_wakeup_u64(&path, "active_count");
        let event_count = read_wakeup_u64(&path, "event_count");
        let wakeup_count = read_wakeup_u64(&path, "wakeup_count");
        let total_time_ms = read_wakeup_u64(&path, "total_time_ms");
        if active_count > 0 || total_time_ms > 0 {
            entries.push(WakeupSourceEntry {
                name,
                active_count,
                event_count,
                wakeup_count,
                total_time_ms,
            });
        }
    }
    entries.sort_by(|a, b| {
        b.total_time_ms
            .cmp(&a.total_time_ms)
            .then_with(|| b.active_count.cmp(&a.active_count))
    });
    Ok(entries)
}

pub fn read_wakeup_sources() -> Result<(String, Vec<WakeupSourceEntry>)> {
    let sysfs_base = Path::new("/sys/class/wakeup");
    if let Ok(entries) = read_wakeup_sources_from_sysfs(sysfs_base) {
        return Ok(("/sys/class/wakeup".to_string(), entries));
    }
    if let Ok(content) = fs::read_to_string("/sys/kernel/debug/wakeup_sources") {
        return Ok((
            "/sys/kernel/debug/wakeup_sources".to_string(),
            parse_wakeup_sources_str(&content),
        ));
    }
    anyhow::bail!(
        "Cannot read /sys/class/wakeup or /sys/kernel/debug/wakeup_sources (may require root on this kernel)"
    )
}

pub fn print_wakeup_report(top: usize) -> Result<()> {
    println!("⏰ RustyBattery — Kernel Wakeup Sources & Charge-Limit Helper");
    println!("──────────────────────────────────────────────────────────────────────");
    match read_wakeup_sources() {
        Ok((src, entries)) => {
            println!("Source: {src} ({} active wakeup source(s))", entries.len());
            println!();
            println!(
                "  {:<3} {:<30} {:>10} {:>10} {:>12}",
                "#", "Wakeup Source", "Activations", "Events", "Total Time"
            );
            println!("  ────────────────────────────────────────────────────────────────────");
            for (i, e) in entries.iter().take(top.max(1)).enumerate() {
                let secs = e.total_time_ms as f64 / 1000.0;
                println!(
                    "  {:>2}. {:<30} {:>10} {:>10} {:>10.1} s",
                    i + 1,
                    e.name.chars().take(30).collect::<String>(),
                    e.active_count,
                    e.event_count,
                    secs
                );
            }
        }
        Err(e) => {
            println!("⚠ {e}");
            println!("  Tip: Run `sudo cat /sys/kernel/debug/wakeup_sources | head -n 25` to inspect manually.");
        }
    }

    println!();
    print_charge_limit_helper();
    Ok(())
}

pub fn print_charge_limit_helper() {
    print_charge_limit_helper_for(80);
}

pub fn print_charge_limit_helper_for(target_pct: u8) {
    let pct = target_pct.clamp(20, 100);
    println!("🔋 Battery Charge-Limit Status ({pct}% Longevity Helper)");
    println!("──────────────────────────────────────────────────────────────────────");
    let dirs = crate::battery::find_battery_dirs();
    let mut found_sysfs = false;
    for dir in dirs {
        let name = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "BAT0".to_string());
        let thresh = dir.join("charge_control_end_threshold");
        if thresh.exists() {
            found_sysfs = true;
            let cur = fs::read_to_string(&thresh)
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "unknown".to_string());
            println!(
                "  • {name}: charge_control_end_threshold = {cur}% ({})",
                thresh.display()
            );
            println!("  • Set {pct}% now:  sudo sh -c 'echo {pct} > {}'", thresh.display());
            println!(
                "  • Persist via udev (/etc/udev/rules.d/99-battery-charge-limit.rules):\n    ACTION==\"add\", SUBSYSTEM==\"power_supply\", KERNEL==\"{name}\", ATTR{{charge_control_end_threshold}}==\"*\", ATTR{{charge_control_end_threshold}}=\"{pct}\""
            );
        }
    }
    if found_sysfs {
        println!(
            "  ℹ Note: Some laptop ECs reset charge_control_end_threshold after suspend/hibernate; add a /usr/lib/systemd/system-sleep/ post-resume hook to re-apply {pct}% if reset."
        );
    } else {
        let base = Path::new("/sys/class/power_supply");
        println!(
            "  ℹ No `charge_control_end_threshold` exposed under {} on this hardware/driver.",
            base.display()
        );
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BatteryWearProjection {
    pub span_days: f64,
    pub pct_per_month: f64,
    pub current_health_pct: f64,
    pub est_months_to_80_pct: Option<f64>,
}

/// Estimates monthly battery health degradation via linear regression over daily health samples
/// (requires >= 3 daily samples spanning >= 3 days).
pub fn compute_battery_wear_projection(
    points: &[BatteryHealthPoint],
) -> Option<BatteryWearProjection> {
    if points.len() < 3 {
        return None;
    }
    let first_ts = points.first()?.day_ts;
    let last = points.last()?;
    let span_days = (last.day_ts - first_ts) as f64 / 86_400.0;
    if span_days < 3.0 {
        return None;
    }

    let n = points.len() as f64;
    let xs: Vec<f64> = points
        .iter()
        .map(|p| (p.day_ts - first_ts) as f64 / 86_400.0)
        .collect();
    let ys: Vec<f64> = points.iter().map(|p| p.health_pct).collect();
    let mean_x = xs.iter().sum::<f64>() / n;
    let mean_y = ys.iter().sum::<f64>() / n;

    let mut var_x = 0.0;
    let mut cov_xy = 0.0;
    for (x, y) in xs.iter().zip(ys.iter()) {
        let dx = x - mean_x;
        var_x += dx * dx;
        cov_xy += dx * (y - mean_y);
    }
    if var_x < 1e-6 {
        return None;
    }
    let pct_per_day = cov_xy / var_x;
    let raw_month = (pct_per_day * 30.0).clamp(-20.0, 20.0);
    let pct_per_month = if raw_month.abs() < 0.005 {
        0.0
    } else {
        raw_month
    };
    let est_months_to_80_pct = if pct_per_month < -0.05 && last.health_pct > 80.0 {
        Some(((last.health_pct - 80.0) / (-pct_per_month)).min(240.0))
    } else {
        None
    };

    Some(BatteryWearProjection {
        span_days,
        pct_per_month,
        current_health_pct: last.health_pct,
        est_months_to_80_pct,
    })
}

pub fn run_charge_limit(set_pct: Option<u8>) -> Result<()> {
    let Some(pct) = set_pct else {
        print_charge_limit_helper_for(80);
        return Ok(());
    };
    if !(20..=100).contains(&pct) {
        anyhow::bail!("Charge limit must be between 20 and 100 (got {pct}%).");
    }

    let dirs = crate::battery::find_battery_dirs();
    let mut found = false;
    for dir in dirs {
        let name = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "BAT0".to_string());
        let thresh = dir.join("charge_control_end_threshold");
        if thresh.exists() {
            found = true;
            match fs::write(&thresh, format!("{pct}\n")) {
                Ok(()) => {
                    println!("✅ Set {name} charge_control_end_threshold to {pct}%");
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    // Fallback: try unprivileged vendor helper `asusctl -c <pct>` when available
                    let asusctl_ok = std::process::Command::new("asusctl")
                        .args(["-c", &pct.to_string()])
                        .output()
                        .is_ok_and(|o| o.status.success());
                    if asusctl_ok {
                        println!("✅ Set {name} charge limit to {pct}% via `asusctl`");
                        continue;
                    }
                    print_charge_limit_helper_for(pct);
                    anyhow::bail!(
                        "Permission denied writing {} (run with sudo or install the udev rule printed above).",
                        thresh.display()
                    );
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    if !found {
        print_charge_limit_helper_for(pct);
        anyhow::bail!("No `charge_control_end_threshold` sysfs interface found on this hardware.");
    }
    Ok(())
}

pub fn print_report(
    db: &Database,
    days: u64,
    format: ReportFormat,
    top: usize,
    output: Option<&Path>,
) -> Result<()> {
    let days_i = days.clamp(1, 90) as i64;
    let since_ts = chrono::Utc::now().timestamp() - days_i * 86_400;
    let bat = read_battery_snapshot()?;
    let drain: PeriodDrainStats = db.get_period_drain_stats(since_ts).unwrap_or_default();
    let mut apps = db.get_app_breakdown(since_ts, &[]).unwrap_or_default();
    apps.sort_by(|a, b| {
        b.battery_pct
            .partial_cmp(&a.battery_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let health: Vec<BatteryHealthPoint> = db.get_health_history(days_i);
    let health_90d: Vec<BatteryHealthPoint> = db.get_health_history(90);
    let wear_projection = compute_battery_wear_projection(&health_90d);
    let health_delta = match (health.first(), health.last()) {
        (Some(first), Some(last)) => last.health_pct - first.health_pct,
        _ => 0.0,
    };

    if format == ReportFormat::Json {
        let payload = serde_json::json!({
            "period_days": days_i,
            "generated_at": chrono::Utc::now().timestamp(),
            "battery": bat,
            "drain_stats": drain,
            "health_trend": {
                "samples": health,
                "delta_pct": health_delta,
                "wear_projection": wear_projection,
            },
            "top_apps": apps.into_iter().take(top).map(|a| serde_json::json!({
                "app_name": a.app_name,
                "category": a.category,
                "battery_pct": a.battery_pct,
                "energy_wh": a.energy_wh,
                "share_of_drain_pct": a.share_of_drain_pct,
                "confidence": a.confidence.as_str(),
            })).collect::<Vec<_>>()
        });
        let text = format!("{}\n", serde_json::to_string_pretty(&payload)?);
        return emit_output(output, &text);
    }

    let now_str = Local::now().format("%Y-%m-%d %H:%M").to_string();
    let sot_h = drain.sot_secs / 3600;
    let sot_m = (drain.sot_secs % 3600) / 60;
    let sleep_h = drain.sleep_secs / 3600;
    let sleep_m = (drain.sleep_secs % 3600) / 60;

    let mut out = String::new();
    writeln!(out, "# 🦀 RustyBattery {days_i}-Day Battery Report")?;
    writeln!(out)?;
    writeln!(
        out,
        "*Generated: {now_str} · Device: {} ({} {})*",
        escape_markdown_cell(&bat.device_name),
        escape_markdown_cell(&bat.manufacturer),
        escape_markdown_cell(&bat.model_name)
    )?;
    writeln!(out)?;
    writeln!(out, "## Summary")?;
    writeln!(
        out,
        "- **Current Battery:** {:.1}% ({}) — {:.2} W",
        bat.capacity_pct,
        bat.status.as_str(),
        bat.power_w
    )?;
    writeln!(
        out,
        "- **Battery Health:** {:.1}% ({:.1} / {:.1} Wh design, {} cycles, {days_i}d trend: {:+.2}%)",
        bat.health_pct, bat.energy_full_wh, bat.energy_design_wh, bat.cycle_count, health_delta
    )?;
    if let Some(ref wp) = wear_projection {
        let eta = wp
            .est_months_to_80_pct
            .map(|m| format!(" · ~{m:.0} months to 80%"))
            .unwrap_or_else(|| " · stable".to_string());
        writeln!(
            out,
            "- **Wear Projection ({:.0}d history):** {:+.2}%/month{eta}",
            wp.span_days, wp.pct_per_month
        )?;
    }
    writeln!(
        out,
        "- **Screen-On Time (on battery):** {}h {:02}m ({:.1}% drained)",
        sot_h, sot_m, drain.sot_drain_pct
    )?;
    writeln!(
        out,
        "- **Sleep / Suspend:** {}h {:02}m across {} event(s) ({:.1}% lost · {:.2}%/hr)",
        sleep_h, sleep_m, drain.sleep_events, drain.sleep_drain_pct, drain.sleep_drain_pct_per_hr
    )?;
    writeln!(out)?;
    writeln!(out, "## Top {top} Battery Consumers ({days_i}d)")?;
    writeln!(out)?;
    writeln!(
        out,
        "| # | Application | Category | Share | Battery % | Energy (Wh) | Confidence |"
    )?;
    writeln!(out, "|---:|---|---|---:|---:|---:|---|")?;
    for (i, a) in apps.iter().take(top).enumerate() {
        writeln!(
            out,
            "| {} | {} | {} | {:.1}% | {:.2}% | {:.2} | {} |",
            i + 1,
            escape_markdown_cell(&a.app_name),
            escape_markdown_cell(&a.category),
            a.share_of_drain_pct,
            a.battery_pct,
            a.energy_wh,
            escape_markdown_cell(a.confidence.display_label())
        )?;
    }

    if !health.is_empty() {
        writeln!(out)?;
        writeln!(out, "## Battery Health History")?;
        writeln!(out)?;
        writeln!(out, "| Date | Full Capacity (Wh) | Health % | Cycles |")?;
        writeln!(out, "|---|---:|---:|---:|")?;
        for h in health.iter().rev().take(10).rev() {
            let dt = Local
                .timestamp_opt(h.day_ts, 0)
                .single()
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| h.day_ts.to_string());
            writeln!(
                out,
                "| {} | {:.2} | {:.1}% | {} |",
                dt, h.energy_full_wh, h.health_pct, h.cycle_count
            )?;
        }
    }

    emit_output(output, &out)
}

#[derive(Debug, Clone, Serialize)]
pub struct AppDiffRow {
    pub app_name: String,
    pub category: String,
    pub prev_wh: f64,
    pub curr_wh: f64,
    pub delta_wh: f64,
    pub prev_pct: f64,
    pub curr_pct: f64,
    pub delta_pct: f64,
}

/// Computes per-app energy & battery deltas between two windows (`curr - prev`),
/// sorted by largest absolute Wh change first so regressions and savings stand out.
pub fn compute_app_diff_rows(
    prev: &[AppSummaryRow],
    curr: &[AppSummaryRow],
) -> Vec<AppDiffRow> {
    let mut by_name: HashMap<String, (String, f64, f64, f64, f64)> = HashMap::new();
    for p in prev {
        by_name.insert(
            p.app_name.clone(),
            (p.category.clone(), p.energy_wh, 0.0, p.battery_pct, 0.0),
        );
    }
    for c in curr {
        let entry = by_name
            .entry(c.app_name.clone())
            .or_insert_with(|| (c.category.clone(), 0.0, 0.0, 0.0, 0.0));
        entry.0 = c.category.clone();
        entry.2 += c.energy_wh;
        entry.4 += c.battery_pct;
    }
    let mut rows: Vec<AppDiffRow> = by_name
        .into_iter()
        .map(|(app_name, (category, prev_wh, curr_wh, prev_pct, curr_pct))| AppDiffRow {
            app_name,
            category,
            prev_wh,
            curr_wh,
            delta_wh: curr_wh - prev_wh,
            prev_pct,
            curr_pct,
            delta_pct: curr_pct - prev_pct,
        })
        .filter(|r| r.prev_wh >= 0.01 || r.curr_wh >= 0.01)
        .collect();
    rows.sort_by(|a, b| {
        b.delta_wh
            .abs()
            .partial_cmp(&a.delta_wh.abs())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    rows
}

fn drain_rate_pct_per_hr(drain: &PeriodDrainStats) -> f64 {
    if drain.sot_secs >= 60 {
        drain.sot_drain_pct / (drain.sot_secs as f64 / 3600.0)
    } else {
        0.0
    }
}

/// Compares the last `days` window against the immediately preceding `days` window (`battery diff`).
pub fn print_diff(db: &Database, days: u64, top: usize, json: bool) -> Result<()> {
    let days_i = days.clamp(1, 90) as i64;
    let span = days_i * 86_400;
    let now = chrono::Utc::now().timestamp();
    let curr_start = now - span;
    let prev_start = now - 2 * span;

    let prev_drain = db
        .get_period_drain_stats_range(prev_start, curr_start)
        .unwrap_or_default();
    let curr_drain = db
        .get_period_drain_stats_range(curr_start, now)
        .unwrap_or_default();
    let prev_apps = db
        .get_app_breakdown_range(prev_start, curr_start)
        .unwrap_or_default();
    let curr_apps = db
        .get_app_breakdown_range(curr_start, now)
        .unwrap_or_default();

    let prev_total_wh: f64 = prev_apps.iter().map(|a| a.energy_wh).sum();
    let curr_total_wh: f64 = curr_apps.iter().map(|a| a.energy_wh).sum();
    let prev_sot_rate = drain_rate_pct_per_hr(&prev_drain);
    let curr_sot_rate = drain_rate_pct_per_hr(&curr_drain);
    let diff_rows = compute_app_diff_rows(&prev_apps, &curr_apps);

    let (curr_label, prev_label) = if days_i == 1 {
        ("Last 24h".to_string(), "Prev 24h".to_string())
    } else {
        (format!("Last {days_i}d"), format!("Prev {days_i}d"))
    };

    if json {
        let payload = serde_json::json!({
            "window_days": days_i,
            "current_window": {
                "label": curr_label,
                "start_ts": curr_start,
                "end_ts": now,
                "sot_secs": curr_drain.sot_secs,
                "sot_drain_pct": curr_drain.sot_drain_pct,
                "sot_rate_pct_per_hr": curr_sot_rate,
                "sleep_secs": curr_drain.sleep_secs,
                "sleep_rate_pct_per_hr": curr_drain.sleep_drain_pct_per_hr,
                "attributed_wh": curr_total_wh,
            },
            "previous_window": {
                "label": prev_label,
                "start_ts": prev_start,
                "end_ts": curr_start,
                "sot_secs": prev_drain.sot_secs,
                "sot_drain_pct": prev_drain.sot_drain_pct,
                "sot_rate_pct_per_hr": prev_sot_rate,
                "sleep_secs": prev_drain.sleep_secs,
                "sleep_rate_pct_per_hr": prev_drain.sleep_drain_pct_per_hr,
                "attributed_wh": prev_total_wh,
            },
            "deltas": {
                "sot_secs": curr_drain.sot_secs - prev_drain.sot_secs,
                "sot_rate_pct_per_hr": curr_sot_rate - prev_sot_rate,
                "sleep_rate_pct_per_hr": curr_drain.sleep_drain_pct_per_hr - prev_drain.sleep_drain_pct_per_hr,
                "attributed_wh": curr_total_wh - prev_total_wh,
            },
            "top_movers": diff_rows.into_iter().take(top.max(1)).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    let fmt_hm = |secs: i64| format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60);
    println!("📊 RustyBattery — Usage Diff ({curr_label} vs {prev_label})");
    println!("──────────────────────────────────────────────────────────────────────────────");
    println!(
        "  Screen-On Time:     {} vs {} ({:+.1}m)",
        fmt_hm(curr_drain.sot_secs),
        fmt_hm(prev_drain.sot_secs),
        (curr_drain.sot_secs - prev_drain.sot_secs) as f64 / 60.0
    );
    println!(
        "  Active Drain Rate:  {:.1}%/hr vs {:.1}%/hr ({:+.1}%/hr)",
        curr_sot_rate,
        prev_sot_rate,
        curr_sot_rate - prev_sot_rate
    );
    println!(
        "  Sleep Drain Rate:   {:.2}%/hr vs {:.2}%/hr ({:+.2}%/hr)",
        curr_drain.sleep_drain_pct_per_hr,
        prev_drain.sleep_drain_pct_per_hr,
        curr_drain.sleep_drain_pct_per_hr - prev_drain.sleep_drain_pct_per_hr
    );
    println!(
        "  Attributed Energy:  {:.2} Wh vs {:.2} Wh ({:+.2} Wh)",
        curr_total_wh,
        prev_total_wh,
        curr_total_wh - prev_total_wh
    );
    println!();
    if diff_rows.is_empty() {
        println!("  (Not enough per-app history in either window yet.)");
        return Ok(());
    }
    println!(
        "  {:<24} {:<13} {:>9} {:>9} {:>10} {:>8}",
        "Application", "Category", prev_label, curr_label, "Delta Wh", "Delta %"
    );
    println!("  ────────────────────────────────────────────────────────────────────────────");
    for r in diff_rows.into_iter().take(top.max(1)) {
        let name: String = r.app_name.chars().take(24).collect();
        let cat: String = r.category.chars().take(13).collect();
        let trend = if r.delta_wh > 0.05 {
            "▲"
        } else if r.delta_wh < -0.05 {
            "▼"
        } else {
            "·"
        };
        println!(
            "  {:<24} {:<13} {:>7.2}Wh {:>7.2}Wh {:>+8.2}Wh {:>+6.1}% {trend}",
            name, cat, r.prev_wh, r.curr_wh, r.delta_wh, r.delta_pct
        );
    }
    Ok(())
}

pub fn print_export(
    db: &Database,
    format: ExportFormat,
    hours: u64,
    per_app: bool,
    top: usize,
    output: Option<&Path>,
) -> Result<()> {
    let since_ts = if hours == 0 {
        db.get_last_full_charge_ts()
    } else {
        chrono::Utc::now().timestamp() - (hours as i64) * 3600
    };

    let mut out = String::new();
    let limit = if top == 0 { usize::MAX } else { top };

    if format == ExportFormat::Prometheus {
        let bat: BatterySnapshot = read_battery_snapshot()?;
        let drain = db.get_period_drain_stats(since_ts).unwrap_or_default();
        let apps = db.get_app_breakdown(since_ts, &[]).unwrap_or_default();
        let cumulative = db.get_cumulative_app_energy(limit);
        let latest_ts = db.get_latest_sample_timestamp().unwrap_or(0);
        let dev = escape_prometheus_label(&bat.device_name);
        let status = escape_prometheus_label(bat.status.as_str());

        writeln!(
            out,
            "# HELP rustybattery_up 1 if RustyBattery metrics collection succeeded."
        )?;
        writeln!(out, "# TYPE rustybattery_up gauge")?;
        writeln!(out, "rustybattery_up 1")?;
        writeln!(
            out,
            "# HELP rustybattery_last_sample_timestamp_seconds Unix timestamp of the latest stored sample."
        )?;
        writeln!(out, "# TYPE rustybattery_last_sample_timestamp_seconds gauge")?;
        writeln!(out, "rustybattery_last_sample_timestamp_seconds {latest_ts}")?;
        writeln!(
            out,
            "# HELP rustybattery_capacity_percent Current battery charge percentage."
        )?;
        writeln!(out, "# TYPE rustybattery_capacity_percent gauge")?;
        writeln!(
            out,
            "rustybattery_capacity_percent{{device=\"{dev}\"}} {:.2}",
            bat.capacity_pct
        )?;
        writeln!(
            out,
            "# HELP rustybattery_power_watts Current battery power draw or charge rate in Watts."
        )?;
        writeln!(out, "# TYPE rustybattery_power_watts gauge")?;
        writeln!(
            out,
            "rustybattery_power_watts{{device=\"{dev}\",status=\"{status}\"}} {:.3}",
            bat.power_w
        )?;
        writeln!(
            out,
            "# HELP rustybattery_health_percent Battery health percentage relative to design capacity."
        )?;
        writeln!(out, "# TYPE rustybattery_health_percent gauge")?;
        writeln!(
            out,
            "rustybattery_health_percent{{device=\"{dev}\"}} {:.2}",
            bat.health_pct
        )?;
        writeln!(
            out,
            "# HELP rustybattery_energy_now_wh Current stored energy in Watt-hours."
        )?;
        writeln!(out, "# TYPE rustybattery_energy_now_wh gauge")?;
        writeln!(
            out,
            "rustybattery_energy_now_wh{{device=\"{dev}\"}} {:.3}",
            bat.energy_now_wh
        )?;
        writeln!(
            out,
            "# HELP rustybattery_sleep_drain_percent_per_hour Sleep drain rate in percent per hour."
        )?;
        writeln!(out, "# TYPE rustybattery_sleep_drain_percent_per_hour gauge")?;
        writeln!(
            out,
            "rustybattery_sleep_drain_percent_per_hour {:.3}",
            drain.sleep_drain_pct_per_hr
        )?;
        if let Some(hw_w) = bat.hardware.hwmon_power_w {
            let src = escape_prometheus_label(
                bat.hardware
                    .hwmon_power_source
                    .as_deref()
                    .unwrap_or("hwmon"),
            );
            writeln!(
                out,
                "# HELP rustybattery_hardware_power_watts Hardware-measured APU/SoC/GPU power in Watts from hwmon."
            )?;
            writeln!(out, "# TYPE rustybattery_hardware_power_watts gauge")?;
            writeln!(
                out,
                "rustybattery_hardware_power_watts{{source=\"{src}\"}} {:.3}",
                hw_w
            )?;
        }
        if let Some(gpu_pct) = bat.hardware.gpu_busy_pct {
            writeln!(
                out,
                "# HELP rustybattery_gpu_busy_percent Current GPU busy utilization percentage."
            )?;
            writeln!(out, "# TYPE rustybattery_gpu_busy_percent gauge")?;
            writeln!(out, "rustybattery_gpu_busy_percent {gpu_pct}")?;
        }
        if let Some(cpu_c) = bat.hardware.cpu_temp_c {
            writeln!(
                out,
                "# HELP rustybattery_cpu_temp_celsius Current CPU package temperature in Celsius."
            )?;
            writeln!(out, "# TYPE rustybattery_cpu_temp_celsius gauge")?;
            writeln!(out, "rustybattery_cpu_temp_celsius {:.1}", cpu_c)?;
        }
        if let Some(rpm) = bat.hardware.fan_rpm {
            writeln!(
                out,
                "# HELP rustybattery_fan_rpm Current cooling fan speed in RPM."
            )?;
            writeln!(out, "# TYPE rustybattery_fan_rpm gauge")?;
            writeln!(out, "rustybattery_fan_rpm {rpm}")?;
        }
        writeln!(
            out,
            "# HELP rustybattery_app_energy_wh Per-application attributed energy in Watt-hours over the requested window."
        )?;
        writeln!(out, "# TYPE rustybattery_app_energy_wh gauge")?;
        for a in apps.iter().take(limit) {
            let safe_app = escape_prometheus_label(&a.app_name);
            let safe_cat = escape_prometheus_label(&a.category);
            writeln!(
                out,
                "rustybattery_app_energy_wh{{app=\"{safe_app}\",category=\"{safe_cat}\"}} {:.4}",
                a.energy_wh
            )?;
        }
        writeln!(
            out,
            "# HELP rustybattery_app_energy_wh_total Cumulative attributed energy in Watt-hours stored per application."
        )?;
        writeln!(out, "# TYPE rustybattery_app_energy_wh_total counter")?;
        for (app_name, cat, wh) in cumulative {
            let safe_app = escape_prometheus_label(&app_name);
            let safe_cat = escape_prometheus_label(&cat);
            writeln!(
                out,
                "rustybattery_app_energy_wh_total{{app=\"{safe_app}\",category=\"{safe_cat}\"}} {:.4}",
                wh
            )?;
        }
        return emit_output(output, &out);
    }

    if per_app {
        let apps = db.get_app_breakdown(since_ts, &[]).unwrap_or_default();
        writeln!(
            out,
            "app_name,category,battery_pct,energy_wh,share_of_drain_pct,active_secs,focused_secs,confidence"
        )?;
        for a in apps.into_iter().take(limit) {
            writeln!(
                out,
                "{},{},{:.2},{:.4},{:.2},{:.0},{:.0},{}",
                escape_csv_field(&a.app_name),
                escape_csv_field(&a.category),
                a.battery_pct,
                a.energy_wh,
                a.share_of_drain_pct,
                a.active_secs,
                a.focused_secs,
                escape_csv_field(a.confidence.as_str())
            )?;
        }
        return emit_output(output, &out);
    }

    // Default: CSV export of battery history
    let history = db.get_battery_history(since_ts)?;
    writeln!(out, "timestamp,capacity_pct,status,power_w")?;
    for pt in history {
        writeln!(
            out,
            "{},{:.2},{},{:.3}",
            pt.timestamp,
            pt.capacity_pct,
            escape_csv_field(&pt.status),
            pt.power_w
        )?;
    }
    emit_output(output, &out)
}

/// Generates shell completion scripts dynamically from `clap::Command` (`N-14`).
pub fn generate_shell_completions(shell: CompletionShell, cmd: &clap::Command) -> String {
    let visible_subs: Vec<&clap::Command> = cmd
        .get_subcommands()
        .filter(|s| !s.is_hide_set())
        .collect();

    match shell {
        CompletionShell::Bash => {
            let top_names: Vec<&str> = visible_subs.iter().map(|s| s.get_name()).collect();
            let mut cases = String::new();
            for sub in &visible_subs {
                let mut opts: Vec<String> = sub
                    .get_subcommands()
                    .filter(|c| !c.is_hide_set())
                    .map(|c| c.get_name().to_string())
                    .collect();
                for arg in sub.get_arguments() {
                    if let Some(long) = arg.get_long() {
                        opts.push(format!("--{long}"));
                    }
                }
                if !opts.is_empty() {
                    let _ = writeln!(
                        cases,
                        "        {}) COMPREPLY=( $(compgen -W \"{}\" -- \"${{cur}}\") ) ;;",
                        sub.get_name(),
                        opts.join(" ")
                    );
                }
            }
            format!(
                r#"_rustybattery_completions() {{
    local cur sub cmds
    cur="${{COMP_WORDS[COMP_CWORD]}}"
    sub="${{COMP_WORDS[1]}}"
    cmds="{}"
    if [[ ${{COMP_CWORD}} -eq 1 ]]; then
        COMPREPLY=( $(compgen -W "${{cmds}}" -- "${{cur}}") )
        return 0
    fi
    case "${{sub}}" in
{cases}    esac
}}
complete -F _rustybattery_completions battery rustybattery
"#,
                top_names.join(" ")
            )
        }
        CompletionShell::Zsh => {
            let mut entries = String::new();
            let mut flag_cases = String::new();
            for sub in &visible_subs {
                let name = sub.get_name();
                let desc = sub
                    .get_about()
                    .map(|a| a.to_string())
                    .unwrap_or_default()
                    .replace('\'', "'\\''")
                    .replace(['\r', '\n'], " ");
                let _ = writeln!(entries, "        '{name}:{desc}'");
                let mut opts: Vec<String> = Vec::new();
                for arg in sub.get_arguments() {
                    if let Some(long) = arg.get_long() {
                        opts.push(format!("'--{long}'"));
                    }
                }
                if !opts.is_empty() {
                    let _ = writeln!(
                        flag_cases,
                        "                {name}) _arguments {} ;;",
                        opts.join(" ")
                    );
                }
            }
            format!(
                r#"#compdef battery rustybattery
_rustybattery() {{
    local -a commands
    commands=(
{entries}    )
    _arguments -C \
        '1:command:->cmd' \
        '*::arg:->args'
    case "$state" in
        cmd)
            _describe 'command' commands
            ;;
        args)
            case "$words[1]" in
{flag_cases}            esac
            ;;
    esac
}}
compdef _rustybattery battery rustybattery
"#
            )
        }
        CompletionShell::Fish => {
            let mut lines = String::from(
                "complete -c battery -f\ncomplete -c rustybattery -f\nfor cmd in battery rustybattery\n",
            );
            for sub in &visible_subs {
                let name = sub.get_name();
                let desc = sub
                    .get_about()
                    .map(|a| a.to_string())
                    .unwrap_or_default()
                    .replace('\'', "\\'")
                    .replace(['\r', '\n'], " ");
                let _ = writeln!(
                    lines,
                    "    complete -c $cmd -n '__fish_use_subcommand' -a '{name}' -d '{desc}'"
                );
                for arg in sub.get_arguments() {
                    if let Some(long) = arg.get_long() {
                        let _ = writeln!(
                            lines,
                            "    complete -c $cmd -n '__fish_seen_subcommand_from {name}' -l '{long}'"
                        );
                    }
                }
            }
            lines.push_str("end\n");
            lines
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_double_tab_kernel_wakeup_sources_fixture() {
        let sample = include_str!("../tests/fixtures/wakeup_sources.txt");
        let entries = parse_wakeup_sources_str(sample);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "xhci_hcd");
        assert_eq!(entries[0].active_count, 50);
        assert_eq!(entries[0].event_count, 64);
        assert_eq!(entries[0].wakeup_count, 2);
        assert_eq!(entries[0].total_time_ms, 12_000);

        assert_eq!(entries[1].name, "iwlwifi");
        assert_eq!(entries[1].event_count, 135);
        assert_eq!(entries[1].total_time_ms, 4_500);

        assert_eq!(entries[2].name, "Power Button");
        assert_eq!(entries[2].total_time_ms, 42);
    }

    #[test]
    fn reads_wakeup_sources_from_sysfs_dir() {
        let uniq = format!(
            "rb_wakeup_sysfs_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let root = std::env::temp_dir().join(uniq);
        let w0 = root.join("wakeup0");
        let w1 = root.join("wakeup1");
        let w2 = root.join("wakeup2");
        fs::create_dir_all(&w0).unwrap();
        fs::create_dir_all(&w1).unwrap();
        fs::create_dir_all(&w2).unwrap();

        fs::write(w0.join("name"), "AC0\n").unwrap();
        fs::write(w0.join("active_count"), "12\n").unwrap();
        fs::write(w0.join("event_count"), "17\n").unwrap();
        fs::write(w0.join("wakeup_count"), "0\n").unwrap();
        fs::write(w0.join("total_time_ms"), "38\n").unwrap();

        fs::write(w1.join("name"), "0000:74:00.6\n").unwrap();
        fs::write(w1.join("active_count"), "5\n").unwrap();
        fs::write(w1.join("event_count"), "11\n").unwrap();
        fs::write(w1.join("wakeup_count"), "1\n").unwrap();
        fs::write(w1.join("total_time_ms"), "527\n").unwrap();

        fs::write(w2.join("name"), "idle_dev\n").unwrap();
        fs::write(w2.join("active_count"), "0\n").unwrap();
        fs::write(w2.join("total_time_ms"), "0\n").unwrap();

        let entries = read_wakeup_sources_from_sysfs(&root).unwrap();
        let _ = fs::remove_dir_all(root);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "0000:74:00.6");
        assert_eq!(entries[0].total_time_ms, 527);
        assert_eq!(entries[1].name, "AC0");
        assert_eq!(entries[1].event_count, 17);
    }

    #[test]
    fn escapes_prometheus_markdown_and_csv_safely() {
        assert_eq!(
            escape_prometheus_label("App\"One\\Two\nThree\r"),
            "App\\\"One\\\\Two\\nThree"
        );
        assert_eq!(
            escape_markdown_cell("App|Pipe\nLine2"),
            "App\\|Pipe Line2"
        );
        assert_eq!(escape_csv_field("PlainApp"), "PlainApp");
        assert_eq!(
            escape_csv_field("App, \"Quoted\""),
            "\"App, \"\"Quoted\"\"\""
        );
    }

    #[test]
    fn atomic_write_sets_0600_mode_without_chmodding_existing_parent() {
        use std::os::unix::fs::PermissionsExt;
        let uniq = format!(
            "rb_atomic_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let dir = std::env::temp_dir().join(uniq);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        // Pre-existing parent dir must keep its permissions (0o755), while file is 0o600
        let direct_target = dir.join("direct.csv");
        write_atomic_text(&direct_target, "x\n").unwrap();
        let direct_file_mode = fs::metadata(&direct_target).unwrap().permissions().mode() & 0o777;
        let existing_dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(direct_file_mode, 0o600);
        assert_eq!(existing_dir_mode, 0o755);

        // Newly created nested subdir gets 0o700 and file gets 0o600
        let target = dir.join("nested").join("export.csv");
        write_atomic_text(&target, "a,b\n1,2\n").unwrap();
        let file_mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        let dir_mode = fs::metadata(target.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
        assert_eq!(fs::read_to_string(target).unwrap(), "a,b\n1,2\n");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn generates_dynamic_completions_for_bash_zsh_fish() {
        let cmd = clap::Command::new("battery")
            .subcommand(clap::Command::new("record-trace").about("Record trace"))
            .subcommand(clap::Command::new("charge-limit").about("Charge limit"));
        let bash = generate_shell_completions(CompletionShell::Bash, &cmd);
        let zsh = generate_shell_completions(CompletionShell::Zsh, &cmd);
        let fish = generate_shell_completions(CompletionShell::Fish, &cmd);
        assert!(bash.contains("complete -F") && bash.contains("record-trace"));
        assert!(zsh.contains("#compdef") && zsh.contains("charge-limit"));
        assert!(fish.contains("complete -c battery") && fish.contains("record-trace"));
    }

    #[test]
    fn wear_projection_estimates_monthly_degradation_and_eta() {
        let day = 86_400;
        let pts = [
            BatteryHealthPoint {
                day_ts: 100 * day,
                energy_full_wh: 55.0,
                energy_design_wh: 60.0,
                health_pct: 92.0,
                cycle_count: 100,
            },
            BatteryHealthPoint {
                day_ts: 115 * day,
                energy_full_wh: 54.7,
                energy_design_wh: 60.0,
                health_pct: 91.5,
                cycle_count: 110,
            },
            BatteryHealthPoint {
                day_ts: 130 * day,
                energy_full_wh: 54.4,
                energy_design_wh: 60.0,
                health_pct: 91.0,
                cycle_count: 120,
            },
        ];
        let wp = compute_battery_wear_projection(&pts).unwrap();
        assert!((wp.span_days - 30.0).abs() < 1e-6);
        assert!((wp.pct_per_month - (-1.0)).abs() < 0.05);
        assert!((wp.est_months_to_80_pct.unwrap() - 11.0).abs() < 0.2);

        // Fewer than 3 samples returns None
        assert!(compute_battery_wear_projection(&pts[..2]).is_none());
    }

    #[test]
    fn compute_app_diff_rows_ranks_regressions_and_savings() {
        let mk = |name: &str, cat: &str, wh: f64, pct: f64| AppSummaryRow {
            app_name: name.to_string(),
            category: cat.to_string(),
            unit_hint: "app.scope".to_string(),
            battery_pct: pct,
            focused_battery_pct: pct,
            focused_secs: 60.0,
            share_of_drain_pct: 10.0,
            energy_wh: wh,
            cpu_secs: 10.0,
            active_secs: 60.0,
            peak_power_w: 5.0,
            live_power_w: 0.0,
            live_cpu_pct: 0.0,
            live_gpu_pct: 0.0,
            io_mb_per_s: 0.0,
            memory_mb: 100.0,
            pids_count: 1,
            is_frozen: false,
            is_focused: false,
            confidence: crate::apps::Confidence::Modelled,
        };
        let prev = [
            mk("Waterfox", "Browser", 2.0, 3.3),
            mk("Docker", "Development", 5.0, 8.3),
        ];
        let curr = [
            mk("Waterfox", "Browser", 6.5, 10.8),
            mk("Docker", "Development", 2.0, 3.3),
            mk("Ghostty", "Terminal", 1.0, 1.7),
        ];
        let diff = compute_app_diff_rows(&prev, &curr);
        assert_eq!(diff.len(), 3);
        // Largest absolute delta first: Waterfox (+4.5 Wh), Docker (-3.0 Wh), Ghostty (+1.0 Wh)
        assert_eq!(diff[0].app_name, "Waterfox");
        assert!((diff[0].delta_wh - 4.5).abs() < 1e-6);
        assert_eq!(diff[1].app_name, "Docker");
        assert!((diff[1].delta_wh - (-3.0)).abs() < 1e-6);
        assert_eq!(diff[2].app_name, "Ghostty");
        assert!((diff[2].delta_wh - 1.0).abs() < 1e-6);
    }
}
