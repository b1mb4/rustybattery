use super::modals::{
    draw_app_details_modal, draw_app_inspector, draw_autopilot_modal, draw_confirm_stop_modal,
    draw_optimizer_modal,
};
use super::state::{ActiveView, AppUi, PanelVisibility, TimeWindow};
use super::views::{draw_autopilot_view, draw_health_view, draw_sleep_view, draw_view_bar};
use crate::autopilot::is_app_whitelisted;
use crate::battery::BatteryStatus;
use crate::db::BatteryHistoryPoint;
use chrono::{Local, TimeZone};
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    symbols,
    text::{Line, Span},
    widgets::{
        Axis, Block, Borders, Cell, Chart, Dataset, Gauge, GraphType, Paragraph, Row, Table, Tabs,
        Wrap,
    },
    Frame,
};
use std::time::Duration;

pub(super) fn should_show_charts(app: &AppUi, size: Rect) -> bool {
    match app.charts_mode {
        PanelVisibility::Auto => size.width >= 120 && size.height >= 28,
        PanelVisibility::ForceShow => size.height >= 19,
        PanelVisibility::ForceHide => false,
    }
}

pub(super) fn should_show_details_panel(app: &AppUi, size: Rect) -> bool {
    match app.details_mode {
        PanelVisibility::Auto => size.width >= 120,
        PanelVisibility::ForceShow => size.width >= 96,
        PanelVisibility::ForceHide => false,
    }
}

pub(super) fn draw_ui(f: &mut Frame, app: &mut AppUi) {
    app.reset_hit_areas();
    let size = f.area();
    let show_charts = should_show_charts(app, size);
    let header_height = if size.height < 18 || size.width < 72 {
        3
    } else {
        5
    };
    let footer_height = if size.height < 16 { 1 } else { 2 };

    if app.active_view != ActiveView::Apps {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(header_height),
                Constraint::Length(1),
                Constraint::Min(8),
                Constraint::Length(footer_height),
            ])
            .split(size);
        draw_battery_header(f, app, chunks[0]);
        draw_view_bar(f, app, chunks[1]);
        match app.active_view {
            ActiveView::Sleep => draw_sleep_view(f, app, chunks[2]),
            ActiveView::Health => draw_health_view(f, app, chunks[2]),
            ActiveView::Autopilot => draw_autopilot_view(f, app, chunks[2]),
            ActiveView::Apps => {}
        }
        draw_footer(f, app, chunks[3], size);
    } else {
        let constraints = if show_charts {
            let chart_h = if size.height >= 30 { 10 } else { 8 };
            vec![
                Constraint::Length(header_height), // Top phone battery header card
                Constraint::Length(1),             // Clickable view switcher strip
                Constraint::Length(3),             // Time window tabs + KPI strip
                Constraint::Length(chart_h),       // Battery % & Wattage charts
                Constraint::Min(7),                // Per-app table (+ optional App inspector)
                Constraint::Length(footer_height), // Footer keybindings
            ]
        } else {
            vec![
                Constraint::Length(header_height), // Top phone battery header card
                Constraint::Length(1),             // Clickable view switcher strip
                Constraint::Length(3),             // Time window tabs + KPI strip
                Constraint::Min(7),                // Per-app table (+ optional App inspector)
                Constraint::Length(footer_height), // Footer keybindings
            ]
        };

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(size);

        draw_battery_header(f, app, chunks[0]);
        draw_view_bar(f, app, chunks[1]);
        draw_tabs_and_kpis(f, app, chunks[2]);

        if show_charts {
            draw_charts(f, app, chunks[3]);
            draw_apps_section(f, app, chunks[4], size);
            draw_footer(f, app, chunks[5], size);
        } else {
            draw_apps_section(f, app, chunks[3], size);
            draw_footer(f, app, chunks[4], size);
        }
    }

    if app.details_modal_open {
        draw_app_details_modal(f, app, size);
    }

    if app.optimizer_modal.is_some() {
        draw_optimizer_modal(f, app, size);
    }

    if app.autopilot_modal.is_some() {
        draw_autopilot_modal(f, app, size);
    }

    if app.confirm_stop_app.is_some() {
        draw_confirm_stop_modal(f, app, size);
    }
}

fn draw_battery_header(f: &mut Frame, app: &AppUi, area: Rect) {
    let b = &app.battery;

    let (bat_color, status_badge) = match b.status {
        BatteryStatus::Charging => (Color::Cyan, "⚡ CHARGING"),
        BatteryStatus::Full => (Color::Green, "✓ FULL CHARGE"),
        BatteryStatus::NotCharging => (Color::Blue, "🔌 PLUGGED IN"),
        BatteryStatus::Discharging => {
            if b.capacity_pct >= 50.0 {
                (Color::Green, "🔋 ON BATTERY")
            } else if b.capacity_pct >= 20.0 {
                (Color::Yellow, "🔋 ON BATTERY")
            } else {
                (Color::Red, "⚠ LOW BATTERY")
            }
        }
        BatteryStatus::Unknown => (Color::Gray, "• UNKNOWN"),
    };

    let title_text = if area.width < 75 {
        " 🦀 RustyBattery "
    } else {
        " 🦀 RustyBattery — Per-App Power Tracker for Linux "
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            title_text,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));

    let inner = block.inner(area);
    f.render_widget(block, area);

    let time_str = match b.time_remaining_mins {
        Some(mins) => {
            let h = mins / 60;
            let m = mins % 60;
            if b.status == BatteryStatus::Charging {
                format!("Full in {h}h {m:02}m")
            } else {
                format!("~{h}h {m:02}m left")
            }
        }
        None => "N/A".to_string(),
    };

    let power_color = if b.power_w > 18.0 {
        Color::LightRed
    } else if b.power_w > 11.0 {
        Color::Yellow
    } else {
        Color::LightGreen
    };

    // Ultra-compact 1-line header for short or narrow tiled windows
    if inner.height <= 1 || area.width < 72 {
        let compact_line = Line::from(vec![
            Span::styled(
                format!(" {:.1}% {} ", b.capacity_pct, status_badge),
                Style::default().fg(bat_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("({time_str})  •  "), Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.2} W", b.power_w),
                Style::default().fg(power_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  •  Smart Saver: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                if app.autopilot_enabled { "ON [a]" } else { "OFF [a]" },
                Style::default().fg(if app.autopilot_enabled {
                    Color::LightGreen
                } else {
                    Color::DarkGray
                }),
            ),
        ]);
        f.render_widget(Paragraph::new(compact_line), inner);
        return;
    }

    // 2-column layout for medium/half-screen tiling (72..108 cols), 3-column for wide (>= 108 cols)
    let is_wide_header = area.width >= 108;
    let cols = if is_wide_header {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(34),
                Constraint::Percentage(36),
                Constraint::Percentage(30),
            ])
            .split(inner)
    } else {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(52), Constraint::Percentage(48)])
            .split(inner)
    };

    // Left: Big Battery Gauge
    let gauge_label = format!(
        "{:.1}%  {}  ({})",
        b.capacity_pct, status_badge, time_str
    );

    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::NONE))
        .gauge_style(
            Style::default()
                .fg(bat_color)
                .bg(Color::Rgb(30, 34, 42))
                .add_modifier(Modifier::BOLD),
        )
        .ratio((b.capacity_pct / 100.0).clamp(0.0, 1.0))
        .label(Span::styled(
            gauge_label,
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
        ));

    let left_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Length(1)])
        .split(cols[0]);

    f.render_widget(gauge, left_rows[0]);

    let sub_info = Line::from(vec![
        Span::styled(" Energy: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{:.1}/{:.1} Wh", b.energy_now_wh, b.energy_full_wh),
            Style::default().fg(Color::Gray),
        ),
        Span::styled(" • Health: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{:.0}% ({}c)", b.health_pct, b.cycle_count),
            Style::default().fg(Color::Cyan),
        ),
    ]);
    f.render_widget(Paragraph::new(sub_info), left_rows[1]);

    let last_charge_ts = app.last_full_charge_ts;
    let hours_ago = ((chrono::Utc::now().timestamp() - last_charge_ts).max(0) as f64) / 3600.0;

    let daemon_span = if app.daemon_running {
        Span::styled(
            "● 24/7 Service",
            Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD),
        )
    } else if app.service_installed {
        Span::styled(
            "◐ Svc Installed",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            "◉ Live [i:svc]",
            Style::default().fg(Color::Yellow),
        )
    };

    let autopilot_span = if app.autopilot_enabled {
        Span::styled(
            "● ON [a]",
            Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            "○ OFF [a]",
            Style::default().fg(Color::DarkGray),
        )
    };

    if is_wide_header {
        let mut sensor_parts = Vec::new();
        if let Some(w) = b.hardware.hwmon_power_w {
            let lbl = b
                .hardware
                .hwmon_power_source
                .as_deref()
                .and_then(|s| s.split(':').next_back())
                .unwrap_or("SoC");
            sensor_parts.push(format!("{lbl} {w:.1}W"));
        }
        if let Some(gpu) = b.hardware.gpu_busy_pct {
            sensor_parts.push(format!("GPU {gpu}%"));
        }
        if let Some(t) = b.hardware.cpu_temp_c {
            sensor_parts.push(format!("CPU {t:.0}°C"));
        }
        if let Some(rpm) = b.hardware.fan_rpm {
            sensor_parts.push(format!("Fan {rpm}"));
        }
        let hw_label = if sensor_parts.is_empty() {
            "   Hardware:   "
        } else {
            "   Sensors:    "
        };
        let hw_text = if sensor_parts.is_empty() {
            format!("{} {} ({})", b.manufacturer, b.model_name, b.technology)
        } else {
            sensor_parts.join(" · ")
        };

        let center_lines = vec![
            Line::from(vec![
                Span::styled("   Live Power: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:.2} W", b.power_w),
                    Style::default()
                        .fg(power_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    if b.ac_online { " (AC Connected)" } else { " (Battery Drain)" },
                    Style::default().fg(Color::DarkGray),
                ),
            ]),
            Line::from(vec![
                Span::styled("   Health:     ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:.1}%", b.health_pct),
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        " ({} cycles · {:.1} Wh design)",
                        b.cycle_count, b.energy_design_wh
                    ),
                    Style::default().fg(Color::DarkGray),
                ),
            ]),
            Line::from(vec![
                Span::styled(hw_label, Style::default().fg(Color::Gray)),
                Span::styled(hw_text, Style::default().fg(Color::LightCyan)),
            ]),
        ];
        f.render_widget(Paragraph::new(center_lines), cols[1]);

        let right_lines = vec![
            Line::from(vec![
                Span::styled("Collector:   ", Style::default().fg(Color::Gray)),
                daemon_span,
            ]),
            Line::from(vec![
                Span::styled("Smart Saver: ", Style::default().fg(Color::Gray)),
                autopilot_span,
                Span::styled(
                    format!(" · Full {:.1}h ago", hours_ago),
                    Style::default().fg(Color::DarkGray),
                ),
            ]),
            Line::from(vec![
                Span::styled("Sort By:     ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{} [s]", app.sort_by.label()),
                    Style::default().fg(Color::LightCyan),
                ),
            ]),
        ];
        f.render_widget(
            Paragraph::new(right_lines).alignment(Alignment::Left),
            cols[2],
        );
    } else {
        // Half-screen 2nd column: merges Live Power + Smart Saver + Sort By cleanly
        let mid_lines = vec![
            Line::from(vec![
                Span::styled(" Power: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:.2} W", b.power_w),
                    Style::default().fg(power_color).add_modifier(Modifier::BOLD),
                ),
                Span::styled("  •  ", Style::default().fg(Color::DarkGray)),
                daemon_span,
            ]),
            Line::from(vec![
                Span::styled(" Smart Saver: ", Style::default().fg(Color::Gray)),
                autopilot_span,
                Span::styled(
                    format!(" · {:.1}h", hours_ago),
                    Style::default().fg(Color::DarkGray),
                ),
            ]),
            Line::from(vec![
                Span::styled(" Sort: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{} [s]", app.sort_by.label()),
                    Style::default().fg(Color::LightCyan),
                ),
                Span::styled(" • Details [Enter/d]", Style::default().fg(Color::DarkGray)),
            ]),
        ];
        f.render_widget(Paragraph::new(mid_lines), cols[1]);
    }
}

fn draw_tabs_and_kpis(f: &mut Frame, app: &mut AppUi, area: Rect) {
    let is_compact = area.width < 115;
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(if area.width >= 186 {
            [Constraint::Length(78), Constraint::Min(0)]
        } else if area.width >= 72 {
            [Constraint::Length(36), Constraint::Min(0)]
        } else {
            [Constraint::Percentage(50), Constraint::Percentage(50)]
        })
        .split(area);
    let use_short_tabs = cols[0].width < 78;
    app.tabs_area = cols[0];
    app.filter_area = cols[1];
    app.time_tab_rects.clear();

    // Compute exact hit-test rects matching Ratatui Tabs default layout (" " + title + " " + "│").
    if cols[0].width >= 3 {
        let right_edge = cols[0].x.saturating_add(cols[0].width.saturating_sub(1));
        let mut cursor_x = cols[0].x.saturating_add(1);
        for &win in TimeWindow::all() {
            if cursor_x >= right_edge {
                break;
            }
            let label = if use_short_tabs {
                win.short_title()
            } else {
                win.title()
            };
            let tab_w = (label.chars().count() + 2) as u16;
            let clamped_w = tab_w.min(right_edge.saturating_sub(cursor_x));
            if clamped_w > 0 {
                app.time_tab_rects
                    .push((Rect::new(cursor_x, cols[0].y, clamped_w, cols[0].height), win));
            }
            cursor_x = cursor_x.saturating_add(tab_w + 1);
        }
    }

    let titles: Vec<Line> = TimeWindow::all()
        .iter()
        .map(|w| {
            Line::from(if use_short_tabs {
                w.short_title()
            } else {
                w.title()
            })
        })
        .collect();

    let selected_idx = TimeWindow::all()
        .iter()
        .position(|&w| w == app.window)
        .unwrap_or(0);

    let tabs = Tabs::new(titles)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(if use_short_tabs {
                    " Range (Tab/1-4) "
                } else {
                    " Time Range (Tab / 1-4) "
                }),
        )
        .select(selected_idx)
        .style(Style::default().fg(Color::Gray))
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    f.render_widget(tabs, cols[0]);

    // Calculate summary stats for selected window
    let total_app_pct: f64 = app.apps.iter().map(|a| a.battery_pct).sum();
    let total_app_wh: f64 = app.apps.iter().map(|a| a.energy_wh).sum();
    let avg_watts = if !app.history.is_empty() {
        let discharging: Vec<f64> = app
            .history
            .iter()
            .filter(|p| p.status == "Discharging" && p.power_w > 0.5)
            .map(|p| p.power_w)
            .collect();
        if discharging.is_empty() {
            if app.battery.status.is_discharging() {
                app.battery.power_w
            } else {
                0.0
            }
        } else {
            discharging.iter().sum::<f64>() / (discharging.len() as f64)
        }
    } else if app.battery.status.is_discharging() {
        app.battery.power_w
    } else {
        0.0
    };

    let sot_secs = if app.drain_stats.sot_secs > 0 {
        app.drain_stats.sot_secs
    } else {
        app.drain_stats.awake_total_secs
    };
    let sot_label = format_duration_short(sot_secs as f64);
    let has_sleep = app.drain_stats.sleep_secs >= 60;
    let sleep_label = if has_sleep {
        if cols[1].width >= 88 {
            format!(
                "{:.1}% ({:.1}%/h · {})",
                app.drain_stats.sleep_drain_pct,
                app.drain_stats.sleep_drain_pct_per_hr,
                format_duration_short(app.drain_stats.sleep_secs as f64)
            )
        } else {
            format!(
                "{:.1}%/h ({})",
                app.drain_stats.sleep_drain_pct_per_hr,
                format_duration_short(app.drain_stats.sleep_secs as f64)
            )
        }
    } else {
        "0m".to_string()
    };

    let filter_text = if cols[1].width >= 96 {
        app.filter.label()
    } else {
        app.filter.short_label()
    };

    let drain_prefix = if has_sleep { " Active: " } else { " Drain: " };
    let compact_drain_prefix = if has_sleep { " Act:" } else { " Drain:" };

    let kpi_line = if is_compact || cols[1].width < 68 {
        Line::from(vec![
            Span::styled(compact_drain_prefix, Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.1}%", total_app_pct),
                Style::default().fg(Color::LightYellow).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" │ SoT:", Style::default().fg(Color::DarkGray)),
            Span::styled(
                sot_label,
                Style::default().fg(Color::LightCyan).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" │ Sleep:", Style::default().fg(Color::DarkGray)),
            Span::styled(
                if has_sleep {
                    format!("{:.1}%/h", app.drain_stats.sleep_drain_pct_per_hr)
                } else {
                    "0m".to_string()
                },
                Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                app.filter.short_label(),
                Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(drain_prefix, Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.1}%", total_app_pct),
                Style::default().fg(Color::LightYellow).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" ({:.1}Wh)", total_app_wh),
                Style::default().fg(Color::Gray),
            ),
            Span::styled(" │ Avg:", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:.1}W", avg_watts),
                Style::default().fg(Color::LightCyan).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" │ SoT:", Style::default().fg(Color::DarkGray)),
            Span::styled(
                sot_label,
                Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" │ Sleep:", Style::default().fg(Color::DarkGray)),
            Span::styled(
                sleep_label,
                Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                filter_text,
                Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
            ),
        ])
    };

    let kpi_block = Paragraph::new(kpi_line).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(if is_compact {
                " Summary & Filter [f] "
            } else {
                " Period Summary & Filter [f] "
            }),
    );
    f.render_widget(kpi_block, cols[1]);
}

fn draw_charts(f: &mut Frame, app: &AppUi, area: Rect) {
    let show_two_charts = area.width >= 92;
    let cols = if show_two_charts {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(62), Constraint::Percentage(38)])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(100)])
            .split(area)
    };

    // 1. Left Chart: Battery Level (%) Curve
    let mut pct_points: Vec<(f64, f64)> = app
        .history
        .iter()
        .map(|p| (p.timestamp as f64, p.capacity_pct))
        .collect();

    if pct_points.is_empty() {
        pct_points.push((app.battery.timestamp as f64 - 60.0, app.battery.capacity_pct));
        pct_points.push((app.battery.timestamp as f64, app.battery.capacity_pct));
    }

    let min_x = pct_points.first().map(|p| p.0).unwrap_or(0.0);
    let max_x = pct_points
        .last()
        .map(|p| p.0)
        .unwrap_or(1.0)
        .max(min_x + 60.0);
    let mid_x = (min_x + max_x) / 2.0;

    let fmt_ts = |ts: f64| -> String {
        Local
            .timestamp_opt(ts as i64, 0)
            .single()
            .map(|dt| dt.format("%H:%M").to_string())
            .unwrap_or_default()
    };

    let datasets = vec![Dataset::default()
        .name("Battery %")
        .marker(symbols::Marker::Braille)
        .graph_type(GraphType::Line)
        .style(Style::default().fg(Color::LightGreen))
        .data(&pct_points)];

    let bat_chart = Chart::new(datasets)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " 📈 Battery Level (%) History [c: hide] ",
                    Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                )),
        )
        .x_axis(
            Axis::default()
                .style(Style::default().fg(Color::DarkGray))
                .bounds([min_x, max_x])
                .labels(vec![
                    Span::raw(fmt_ts(min_x)),
                    Span::raw(fmt_ts(mid_x)),
                    Span::raw(fmt_ts(max_x)),
                ]),
        )
        .y_axis(
            Axis::default()
                .style(Style::default().fg(Color::DarkGray))
                .bounds([0.0, 100.0])
                .labels(vec![
                    Span::raw("  0%"),
                    Span::raw(" 50%"),
                    Span::raw("100%"),
                ]),
        );

    f.render_widget(bat_chart, cols[0]);
    if !show_two_charts {
        return;
    }

    // 2. Right Chart: Power Discharge Rate (Watts) Curve
    // Across sleep / power-off gaps (>5 min without samples), drop the curve to the
    // actual average sleep power draw instead of drawing a misleading flat ~10 W line.
    let mut watt_points = build_watt_chart_points(&app.history, app.battery.energy_full_wh);

    if watt_points.is_empty() {
        watt_points.push((app.battery.timestamp as f64 - 60.0, app.battery.power_w));
        watt_points.push((app.battery.timestamp as f64, app.battery.power_w));
    }

    let max_watts = watt_points
        .iter()
        .map(|p| p.1)
        .fold(20.0_f64, f64::max)
        .ceil();

    let watt_datasets = vec![Dataset::default()
        .name("Watts")
        .marker(symbols::Marker::Braille)
        .graph_type(GraphType::Line)
        .style(Style::default().fg(Color::LightYellow))
        .data(&watt_points)];

    let watt_chart = Chart::new(watt_datasets)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " ⚡ Power Draw (Watts) ",
                    Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                )),
        )
        .x_axis(
            Axis::default()
                .style(Style::default().fg(Color::DarkGray))
                .bounds([min_x, max_x])
                .labels(vec![Span::raw(fmt_ts(min_x)), Span::raw(fmt_ts(max_x))]),
        )
        .y_axis(
            Axis::default()
                .style(Style::default().fg(Color::DarkGray))
                .bounds([0.0, max_watts])
                .labels(vec![
                    Span::raw("0W"),
                    Span::raw(format!("{:.0}W", max_watts / 2.0)),
                    Span::raw(format!("{:.0}W", max_watts)),
                ]),
        );

    f.render_widget(watt_chart, cols[1]);
}

/// Converts battery history buckets into `(timestamp, watts)` chart coordinates.
/// Whenever two adjacent points are separated by more than 5 minutes (sleep / hibernate / off),
/// inserts boundary anchor points at the gap's true average discharge wattage so the chart
/// drops to ~0.1–0.8 W during sleep instead of linearly connecting awake ~10 W readings.
pub(super) fn build_watt_chart_points(history: &[BatteryHistoryPoint], energy_full_wh: f64) -> Vec<(f64, f64)> {
    const SLEEP_GAP_SECS: i64 = 300;
    let mut out = Vec::with_capacity(history.len());
    for pair in history.windows(2) {
        let prev = &pair[0];
        let curr = &pair[1];
        if out.is_empty() {
            out.push((prev.timestamp as f64, prev.power_w));
        }
        let dt = curr.timestamp - prev.timestamp;
        if dt > SLEEP_GAP_SECS {
            let delta_pct = (prev.capacity_pct - curr.capacity_pct).max(0.0);
            let gap_w = if energy_full_wh > 0.0 && delta_pct > 0.0 {
                let dwh = (delta_pct / 100.0) * energy_full_wh;
                (dwh / (dt as f64 / 3600.0)).clamp(0.0, 5.0)
            } else {
                0.0
            };
            out.push(((prev.timestamp + 1) as f64, gap_w));
            out.push(((curr.timestamp - 1) as f64, gap_w));
        }
        out.push((curr.timestamp as f64, curr.power_w));
    }
    if history.len() == 1 {
        let p = &history[0];
        out.push((p.timestamp as f64, p.power_w));
    }
    out
}

pub(super) fn category_icon_and_color(category: &str) -> (&'static str, Color) {
    match category {
        "Browser" => ("🌐", Color::LightCyan),
        "Development" => ("💻", Color::LightBlue),
        "Productivity" => ("📝", Color::LightMagenta),
        "Terminal" => ("⌨ ", Color::LightGreen),
        "Desktop UI" => ("🖥 ", Color::Yellow),
        "Audio & Media" => ("🔊", Color::Magenta),
        "Social & Chat" => ("💬", Color::Cyan),
        "Gaming" => ("🎮", Color::LightRed),
        "Connectivity" => ("📡", Color::Blue),
        "Background" => ("⚙ ", Color::Gray),
        "System" => ("🔧", Color::DarkGray),
        _ => ("📦", Color::White),
    }
}

pub(super) fn format_duration_short(secs: f64) -> String {
    let total = secs.round() as u64;
    if total >= 3600 {
        format!("{}h {:02}m", total / 3600, (total % 3600) / 60)
    } else if total >= 60 {
        format!("{}m {:02}s", total / 60, total % 60)
    } else {
        format!("{}s", total)
    }
}

pub(super) fn make_usage_bar(share_pct: f64, width: usize) -> String {
    let filled_exact = (share_pct.clamp(0.0, 100.0) / 100.0) * (width as f64);
    let full_blocks = filled_exact.floor() as usize;
    let rem = filled_exact - (full_blocks as f64);
    let mut s = String::with_capacity(width * 3);
    for _ in 0..full_blocks.min(width) {
        s.push('█');
    }
    if full_blocks < width {
        if rem >= 0.5 {
            s.push('▌');
        } else {
            s.push('░');
        }
        for _ in (full_blocks + 1)..width {
            s.push('░');
        }
    }
    s
}

fn draw_apps_section(f: &mut Frame, app: &mut AppUi, area: Rect, total_size: Rect) {
    let show_details = should_show_details_panel(app, total_size);

    let (table_outer_area, details_area) = if show_details {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(67), Constraint::Percentage(33)])
            .split(area);
        (cols[0], Some(cols[1]))
    } else {
        (area, None)
    };

    let show_search_bar = app.search_active || !app.search_query.is_empty();
    let table_area = if show_search_bar {
        let v = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(4)])
            .split(table_outer_area);
        let cursor = if app.search_active { "▌" } else { "" };
        let search_line = Line::from(vec![
            Span::styled(" 🔍 ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(
                format!("{}{}", app.search_query, cursor),
                Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                if app.search_active {
                    "   (Enter: apply · Esc: clear)"
                } else {
                    "   (/: edit · Esc: clear)"
                },
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        let search_box = Paragraph::new(search_line).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if app.search_active {
                    Color::Cyan
                } else {
                    Color::DarkGray
                }))
                .title(Span::styled(
                    " Search Apps & Categories [/] ",
                    Style::default().fg(Color::LightCyan),
                )),
        );
        f.render_widget(search_box, v[0]);
        v[1]
    } else {
        table_outer_area
    };
    app.table_area = table_area;

    // Adaptive column tier based on the actual width available to the table
    let table_w = table_area.width;
    let col_tier = if table_w >= 88 {
        2 // Full 9 columns
    } else if table_w >= 66 {
        1 // Medium 7 columns (drops Category & CPU Time for clean half-screen reading)
    } else {
        0 // Compact 6 columns (essential stats for narrow tiles)
    };

    let header_labels: Vec<&str> = match col_tier {
        2 => vec![
            "#",
            "Application",
            "Category",
            "Battery Share",
            "Batt %",
            "Focused %",
            "Energy",
            "Live W",
            "CPU Time",
        ],
        1 => vec![
            "#",
            "Application",
            "Battery Share",
            "Batt %",
            "Focused %",
            "Energy",
            "Live W",
        ],
        _ => vec!["#", "Application", "Share", "Batt %", "Focused %", "Live W"],
    };

    let header = Row::new(header_labels.into_iter().map(|h| {
        Cell::from(h).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    }))
    .style(Style::default().bg(Color::Rgb(24, 28, 36)))
    .height(1);

    let rows: Vec<Row> = app
        .apps
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let (icon, cat_color) = category_icon_and_color(&row.category);
            let bar_w = if col_tier == 2 {
                9
            } else if col_tier == 1 {
                8
            } else {
                5
            };
            let bar = make_usage_bar(row.share_of_drain_pct, bar_w);

            let pct_color = if row.share_of_drain_pct >= 25.0 {
                Color::LightRed
            } else if row.share_of_drain_pct >= 10.0 {
                Color::LightYellow
            } else {
                Color::LightGreen
            };

            let whitelisted = is_app_whitelisted(&app.autopilot_config, &row.app_name);
            let shield = if whitelisted { "🛡 " } else { "" };
            let spiking = app.is_app_spiking(row);
            let name_display = if row.is_frozen {
                format!("❄ {shield}{} [FROZEN]", row.app_name)
            } else if row.is_focused {
                format!("🎯 {shield}{} {}", icon, row.app_name)
            } else if spiking {
                format!("🔥 {shield}{} [Spike]", row.app_name)
            } else {
                format!("{shield}{} {}", icon, row.app_name)
            };

            let name_style = if row.is_frozen {
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD)
            } else if row.is_focused {
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD)
            } else if spiking {
                Style::default()
                    .fg(Color::LightRed)
                    .add_modifier(Modifier::BOLD)
            } else if row.pids_count == 0 {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            };

            let focused_style = if row.focused_battery_pct > 0.005 {
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };

            let live_w_cell = Cell::from(format!("{:>4.2} W", row.live_power_w)).style(
                if spiking {
                    Style::default()
                        .fg(Color::LightRed)
                        .add_modifier(Modifier::BOLD)
                } else if row.live_power_w >= 2.0 {
                    Style::default().fg(Color::Yellow)
                } else {
                    Style::default().fg(Color::DarkGray)
                },
            );

            match col_tier {
                2 => Row::new(vec![
                    Cell::from(format!("{:>2}", i + 1)).style(Style::default().fg(Color::DarkGray)),
                    Cell::from(name_display).style(name_style),
                    Cell::from(row.category.clone()).style(Style::default().fg(cat_color)),
                    Cell::from(format!("{} {:>4.0}%", bar, row.share_of_drain_pct))
                        .style(Style::default().fg(pct_color)),
                    Cell::from(format!("{:>5.2}%", row.battery_pct))
                        .style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
                    Cell::from(format!("{:>6.2}%", row.focused_battery_pct)).style(focused_style),
                    Cell::from(format!("{:>5.2} Wh", row.energy_wh))
                        .style(Style::default().fg(Color::Gray)),
                    live_w_cell,
                    Cell::from(format!("{:>7}", format_duration_short(row.cpu_secs)))
                        .style(Style::default().fg(Color::Gray)),
                ]),
                1 => Row::new(vec![
                    Cell::from(format!("{:>2}", i + 1)).style(Style::default().fg(Color::DarkGray)),
                    Cell::from(name_display).style(name_style),
                    Cell::from(format!("{} {:>4.0}%", bar, row.share_of_drain_pct))
                        .style(Style::default().fg(pct_color)),
                    Cell::from(format!("{:>5.2}%", row.battery_pct))
                        .style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
                    Cell::from(format!("{:>6.2}%", row.focused_battery_pct)).style(focused_style),
                    Cell::from(format!("{:>5.2} Wh", row.energy_wh))
                        .style(Style::default().fg(Color::Gray)),
                    live_w_cell,
                ]),
                _ => Row::new(vec![
                    Cell::from(format!("{:>2}", i + 1)).style(Style::default().fg(Color::DarkGray)),
                    Cell::from(name_display).style(name_style),
                    Cell::from(format!("{:>4.0}%", row.share_of_drain_pct))
                        .style(Style::default().fg(pct_color)),
                    Cell::from(format!("{:>5.2}%", row.battery_pct))
                        .style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
                    Cell::from(format!("{:>6.2}%", row.focused_battery_pct)).style(focused_style),
                    live_w_cell,
                ]),
            }
        })
        .collect();

    let table_title = if show_details {
        format!(
            " 🔋 Battery Usage by Application ({} apps) — Sorted by {} ",
            app.apps.len(),
            app.sort_by.label()
        )
    } else {
        format!(
            " 🔋 Battery Usage ({} apps) — Sort: {} [Enter/d: App Details · c: Charts] ",
            app.apps.len(),
            app.sort_by.label()
        )
    };

    let widths: Vec<Constraint> = match col_tier {
        2 => vec![
            Constraint::Length(3),
            Constraint::Min(17),
            Constraint::Length(12),
            Constraint::Length(15),
            Constraint::Length(7),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(7),
            Constraint::Length(8),
        ],
        1 => vec![
            Constraint::Length(3),
            Constraint::Min(16),
            Constraint::Length(14),
            Constraint::Length(7),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(7),
        ],
        _ => vec![
            Constraint::Length(3),
            Constraint::Min(14),
            Constraint::Length(6),
            Constraint::Length(7),
            Constraint::Length(9),
            Constraint::Length(7),
        ],
    };

    let table = Table::new(rows, widths)
        .header(header)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    table_title,
                    Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                )),
        )
        .row_highlight_style(
            Style::default()
                .bg(Color::Rgb(42, 54, 72))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    f.render_stateful_widget(table, table_area, &mut app.table_state);

    // 2. Right: Phone-Style Selected App Inspector Card (only when wide or toggled on)
    if let Some(insp_area) = details_area {
        draw_app_inspector(f, app, insp_area, false);
    }
}


fn draw_footer(f: &mut Frame, app: &AppUi, area: Rect, total_size: Rect) {
    if let Some((msg, ts)) = &app.status_message {
        if ts.elapsed() < Duration::from_secs(6) {
            let line = Line::from(vec![
                Span::styled(
                    " ✔ ",
                    Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    msg.clone(),
                    Style::default().fg(Color::LightYellow).add_modifier(Modifier::BOLD),
                ),
            ]);
            f.render_widget(Paragraph::new(line), area);
            return;
        }
    }

    let keys = match app.active_view {
        ActiveView::Sleep => Line::from(vec![
            Span::styled(" ↑/↓/Wheel", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Scroll  ", Style::default().fg(Color::Gray)),
            Span::styled("←/→/Click", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Switch Pane  ", Style::default().fg(Color::Gray)),
            Span::styled("o", Style::default().fg(Color::LightYellow).add_modifier(Modifier::BOLD)),
            Span::styled(": ⚡ Optimize  ", Style::default().fg(Color::White)),
            Span::styled("a", Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD)),
            Span::styled(": Smart Saver  ", Style::default().fg(Color::Gray)),
            Span::styled("v/F1-F4", Style::default().fg(Color::LightMagenta).add_modifier(Modifier::BOLD)),
            Span::styled(": Views  ", Style::default().fg(Color::Gray)),
            Span::styled("Esc", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Apps  ", Style::default().fg(Color::Gray)),
            Span::styled("q", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Quit", Style::default().fg(Color::Gray)),
        ]),
        ActiveView::Health => Line::from(vec![
            Span::styled(" ↑/↓/Wheel", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Scroll History  ", Style::default().fg(Color::Gray)),
            Span::styled("r", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Refresh  ", Style::default().fg(Color::Gray)),
            Span::styled("v/F1-F4", Style::default().fg(Color::LightMagenta).add_modifier(Modifier::BOLD)),
            Span::styled(": Views  ", Style::default().fg(Color::Gray)),
            Span::styled("Esc", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Apps  ", Style::default().fg(Color::Gray)),
            Span::styled("q", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Quit", Style::default().fg(Color::Gray)),
        ]),
        ActiveView::Autopilot => Line::from(vec![
            Span::styled(" ↑/↓/Wheel", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Select  ", Style::default().fg(Color::Gray)),
            Span::styled("←/→/Click", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Switch Pane  ", Style::default().fg(Color::Gray)),
            Span::styled("w", Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD)),
            Span::styled(": Whitelist  ", Style::default().fg(Color::Gray)),
            Span::styled("z", Style::default().fg(Color::LightCyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Freeze  ", Style::default().fg(Color::Gray)),
            Span::styled("a", Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD)),
            Span::styled(": Toggle  ", Style::default().fg(Color::Gray)),
            Span::styled("A", Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD)),
            Span::styled(": Rules  ", Style::default().fg(Color::Gray)),
            Span::styled("v/F1-F4", Style::default().fg(Color::LightMagenta).add_modifier(Modifier::BOLD)),
            Span::styled(": Views  ", Style::default().fg(Color::Gray)),
            Span::styled("Esc", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Apps  ", Style::default().fg(Color::Gray)),
            Span::styled("q", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Quit", Style::default().fg(Color::Gray)),
        ]),
        ActiveView::Apps if total_size.width < 85 => Line::from(vec![
            Span::styled(" o", Style::default().fg(Color::LightYellow).add_modifier(Modifier::BOLD)),
            Span::styled(":Opt ", Style::default().fg(Color::White)),
            Span::styled("a", Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD)),
            Span::styled(":Smart ", Style::default().fg(Color::Gray)),
            Span::styled("A", Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD)),
            Span::styled(":Rules ", Style::default().fg(Color::Gray)),
            Span::styled("w", Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD)),
            Span::styled(":Whitelist ", Style::default().fg(Color::Gray)),
            Span::styled("Enter/d", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(":Details ", Style::default().fg(Color::Gray)),
            Span::styled("/", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(":Search ", Style::default().fg(Color::Gray)),
            Span::styled("c", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(":Chart ", Style::default().fg(Color::Gray)),
            Span::styled("z", Style::default().fg(Color::LightCyan).add_modifier(Modifier::BOLD)),
            Span::styled(":Freeze ", Style::default().fg(Color::Gray)),
            Span::styled("s", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(":Sort ", Style::default().fg(Color::Gray)),
            Span::styled("q", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(":Quit", Style::default().fg(Color::Gray)),
        ]),
        ActiveView::Apps => Line::from(vec![
            Span::styled(
                " o",
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": ⚡ Optimize  ", Style::default().fg(Color::White)),
            Span::styled(
                "a",
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": Smart Saver  ", Style::default().fg(Color::Gray)),
            Span::styled(
                "A",
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": Rules  ", Style::default().fg(Color::Gray)),
            Span::styled(
                "w",
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": Whitelist  ", Style::default().fg(Color::Gray)),
            Span::styled(
                "Enter/d",
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
            Span::styled(": App Details  ", Style::default().fg(Color::Gray)),
            Span::styled(
                "z",
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": Freeze  ", Style::default().fg(Color::Gray)),
            Span::styled(
                "x",
                Style::default()
                    .fg(Color::LightRed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": Stop  ", Style::default().fg(Color::Gray)),
            Span::styled("Tab/1-4", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Time  ", Style::default().fg(Color::Gray)),
            Span::styled("s", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Sort  ", Style::default().fg(Color::Gray)),
            Span::styled("/", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Search  ", Style::default().fg(Color::Gray)),
            Span::styled("f", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Filter  ", Style::default().fg(Color::Gray)),
            Span::styled("c", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Charts  ", Style::default().fg(Color::Gray)),
            Span::styled(
                "v/F1-F4",
                Style::default()
                    .fg(Color::LightMagenta)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": Views  ", Style::default().fg(Color::Gray)),
            Span::styled("q", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(": Quit", Style::default().fg(Color::Gray)),
        ]),
    };

    f.render_widget(
        Paragraph::new(keys).wrap(Wrap { trim: true }),
        area,
    );
}

