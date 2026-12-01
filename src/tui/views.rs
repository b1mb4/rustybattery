use super::state::{ActiveView, AppUi};
use chrono::{Local, TimeZone};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, List, ListItem, Paragraph, Row, Sparkline, Table, Tabs},
    Frame,
};

pub(super) fn draw_view_bar(f: &mut Frame, app: &AppUi, area: Rect) {
    let titles: Vec<Line> = ActiveView::all()
        .iter()
        .map(|v| {
            if *v == app.active_view {
                Line::from(Span::styled(
                    format!(" {} ", v.label()),
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(Span::styled(
                    format!(" {} ", v.label()),
                    Style::default().fg(Color::Gray),
                ))
            }
        })
        .collect();
    let tabs = Tabs::new(titles)
        .select(app.active_view.index())
        .divider(Span::styled(" │ ", Style::default().fg(Color::DarkGray)))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " Views ([v] / F1–F4 · Esc -> Apps) ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
        );
    f.render_widget(tabs, area);
}

pub(super) fn draw_sleep_view(f: &mut Frame, app: &AppUi, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4), Constraint::Min(8)])
        .split(area);

    let s2_line = if let Some(ref s2) = app.s2idle_status {
        let noisy_color = if s2.noisy_wakeups.is_empty() {
            Color::Green
        } else {
            Color::LightRed
        };
        vec![
            Line::from(vec![
                Span::styled(" Sleep Mode: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    s2.mem_sleep.clone(),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("  ·  Suspend OK/Fail: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{}/{}", s2.suspend_success, s2.suspend_fail),
                    Style::default().fg(Color::White),
                ),
                Span::styled("  ·  Noisy ACPI Wakeups: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{}", s2.noisy_wakeups.len()),
                    Style::default()
                        .fg(noisy_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("  ·  BT Unblocked: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    if s2.bluetooth_unblocked { "yes" } else { "no" },
                    Style::default().fg(if s2.bluetooth_unblocked {
                        Color::Yellow
                    } else {
                        Color::Green
                    }),
                ),
            ]),
            Line::from(vec![
                Span::styled(" Period Sleep: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!(
                        "{}h {:02}m across {} event(s)  ·  Drain: {:.1}% ({:.2}%/hr)",
                        app.drain_stats.sleep_secs / 3600,
                        (app.drain_stats.sleep_secs % 3600) / 60,
                        app.drain_stats.sleep_events,
                        app.drain_stats.sleep_drain_pct,
                        app.drain_stats.sleep_drain_pct_per_hr
                    ),
                    Style::default().fg(Color::White),
                ),
            ]),
        ]
    } else {
        vec![Line::from(" Loading s2idle telemetry...")]
    };

    f.render_widget(
        Paragraph::new(s2_line).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " 🌙 Sleep & s2idle Overview ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
        ),
        chunks[0],
    );

    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(chunks[1]);

    // Left: Sleep sessions table
    let session_rows: Vec<Row> = app
        .sleep_sessions
        .iter()
        .map(|s| {
            let start_str = Local
                .timestamp_opt(s.start_ts, 0)
                .single()
                .map(|d| d.format("%m-%d %H:%M").to_string())
                .unwrap_or_else(|| s.start_ts.to_string());
            let dur_s = (s.end_ts - s.start_ts).max(0);
            let dur_str = format!("{}h {:02}m", dur_s / 3600, (dur_s % 3600) / 60);
            let drop_pct = (s.start_pct - s.end_pct).max(0.0);
            let rate = if dur_s >= 60 {
                drop_pct / (dur_s as f64 / 3600.0)
            } else {
                0.0
            };
            let rate_color = if !s.on_battery {
                Color::DarkGray
            } else if rate >= 1.5 {
                Color::LightRed
            } else if rate >= 0.7 {
                Color::Yellow
            } else {
                Color::Green
            };
            Row::new(vec![
                Cell::from(start_str),
                Cell::from(dur_str),
                Cell::from(format!("-{drop_pct:.1}%")),
                Cell::from(format!("{rate:.2}%/hr")).style(Style::default().fg(rate_color)),
                Cell::from(if s.on_battery { "Battery" } else { "AC" }),
            ])
        })
        .collect();

    let session_table = Table::new(
        session_rows,
        [
            Constraint::Length(12),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Min(8),
        ],
    )
    .header(
        Row::new(["Start", "Duration", "Lost", "Rate", "Power"])
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .bottom_margin(1),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(
                format!(" Recent Sleep Sessions ({}) ", app.sleep_sessions.len()),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
    );
    f.render_widget(session_table, split[0]);

    // Right: Kernel wakeup sources
    let wakeup_rows: Vec<Row> = app
        .wakeup_sources
        .iter()
        .take(20)
        .map(|w| {
            let secs = w.total_time_ms as f64 / 1000.0;
            let time_str = if secs >= 60.0 {
                format!("{:.1}m", secs / 60.0)
            } else {
                format!("{secs:.1}s")
            };
            Row::new(vec![
                Cell::from(w.name.chars().take(22).collect::<String>()),
                Cell::from(format!("{}", w.event_count)),
                Cell::from(format!("{}", w.wakeup_count)),
                Cell::from(time_str).style(Style::default().fg(if secs >= 10.0 {
                    Color::Yellow
                } else {
                    Color::Gray
                })),
            ])
        })
        .collect();

    let wakeup_table = Table::new(
        wakeup_rows,
        [
            Constraint::Min(14),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(9),
        ],
    )
    .header(
        Row::new(["Wakeup Source", "Events", "Wakeups", "Active"])
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .bottom_margin(1),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(
                " Top Kernel Wakeups (/sys/class/wakeup) ",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
    );
    f.render_widget(wakeup_table, split[1]);
}

pub(super) fn draw_health_view(f: &mut Frame, app: &AppUi, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(5), Constraint::Min(8)])
        .split(area);

    let b = &app.battery;
    let wear_text = match &app.wear_projection {
        Some(wp) => {
            let eta = wp
                .est_months_to_80_pct
                .map(|m| format!(" · ~{m:.0} months to 80%"))
                .unwrap_or_else(|| " · stable".to_string());
            format!(
                "{:+.2}%/month over {:.0}d{eta}",
                wp.pct_per_month, wp.span_days
            )
        }
        None => "Needs >= 3 days of daily health samples".to_string(),
    };
    let limit_text = b
        .charge_limit_pct
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "100% (none)".to_string());
    let health_color = if b.health_pct >= 85.0 {
        Color::Green
    } else if b.health_pct >= 75.0 {
        Color::Yellow
    } else {
        Color::LightRed
    };

    let summary_lines = vec![
        Line::from(vec![
            Span::styled(" Health: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.1}%", b.health_pct),
                Style::default()
                    .fg(health_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "  ({:.2} / {:.2} Wh design)  ·  Cycles: ",
                    b.energy_full_wh, b.energy_design_wh
                ),
                Style::default().fg(Color::White),
            ),
            Span::styled(
                format!("{}", b.cycle_count),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ·  Charge Limit: ", Style::default().fg(Color::Gray)),
            Span::styled(limit_text, Style::default().fg(Color::Yellow)),
        ]),
        Line::from(vec![
            Span::styled(" Wear Projection: ", Style::default().fg(Color::Gray)),
            Span::styled(wear_text, Style::default().fg(Color::White)),
        ]),
        Line::from(vec![
            Span::styled(" Device: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!(
                    "{} ({} {}) · {} · {:.2} V",
                    b.device_name, b.manufacturer, b.model_name, b.technology, b.voltage_v
                ),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
    ];

    f.render_widget(
        Paragraph::new(summary_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " 🔋 Battery Health, Cycles & Longevity ",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )),
        ),
        chunks[0],
    );

    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(chunks[1]);

    // Left: Sparkline of daily health %
    let spark_data: Vec<u64> = app
        .health_history
        .iter()
        .map(|h| (h.health_pct.clamp(0.0, 100.0) * 10.0).round() as u64)
        .collect();
    let spark = Sparkline::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    format!(" Health Trend ({} days) ", app.health_history.len()),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
        )
        .data(&spark_data)
        .max(1000)
        .style(Style::default().fg(health_color));
    f.render_widget(spark, split[0]);

    // Right: Daily Health table (newest first)
    let health_rows: Vec<Row> = app
        .health_history
        .iter()
        .rev()
        .take(30)
        .map(|h| {
            let dt = Local
                .timestamp_opt(h.day_ts, 0)
                .single()
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| h.day_ts.to_string());
            Row::new(vec![
                Cell::from(dt),
                Cell::from(format!("{:.1}%", h.health_pct)),
                Cell::from(format!("{:.2} Wh", h.energy_full_wh)),
                Cell::from(format!("{:.2} Wh", h.energy_design_wh)),
                Cell::from(format!("{}", h.cycle_count)),
            ])
        })
        .collect();

    let table = Table::new(
        health_rows,
        [
            Constraint::Length(12),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Min(7),
        ],
    )
    .header(
        Row::new(["Date", "Health", "Full Wh", "Design", "Cycles"])
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .bottom_margin(1),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(
                " Daily Battery Health Log ",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
    );
    f.render_widget(table, split[1]);
}

pub(super) fn draw_autopilot_view(f: &mut Frame, app: &AppUi, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4), Constraint::Min(8)])
        .split(area);

    let cfg = &app.autopilot_config;
    let wl = if cfg.whitelist.is_empty() {
        "(none)".to_string()
    } else {
        cfg.whitelist.join(", ")
    };

    let banner = vec![
        Line::from(vec![
            Span::styled(" Smart Saver: ", Style::default().fg(Color::Gray)),
            Span::styled(
                if app.autopilot_enabled { "ON" } else { "OFF" },
                Style::default()
                    .fg(if app.autopilot_enabled {
                        Color::Green
                    } else {
                        Color::DarkGray
                    })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ·  Auto-Freeze: ", Style::default().fg(Color::Gray)),
            Span::styled(
                if cfg.auto_freeze_enabled { "ON" } else { "OFF" },
                Style::default()
                    .fg(if cfg.auto_freeze_enabled {
                        Color::Cyan
                    } else {
                        Color::Yellow
                    })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "  ·  Threshold: {:.2}W / 3.5% CPU  ·  Timeout: {}m  ([a] Toggle · [A] Rules)",
                    cfg.idle_power_threshold_w, cfg.idle_freeze_mins
                ),
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(vec![
            Span::styled(" Whitelisted: ", Style::default().fg(Color::Gray)),
            Span::styled(wl, Style::default().fg(Color::Yellow)),
        ]),
    ];

    f.render_widget(
        Paragraph::new(banner).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " 🤖 Smart Saver & Per-App Guard Explainability ",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                )),
        ),
        chunks[0],
    );

    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(65), Constraint::Percentage(35)])
        .split(chunks[1]);

    // Left: Explainability table
    let rows: Vec<Row> = app
        .autopilot_explanations
        .iter()
        .filter(|r| {
            r.is_frozen
                || r.live_power_w >= 0.05
                || r.live_cpu_pct >= 0.1
                || !matches!(r.category.as_str(), "System" | "Background" | "Desktop UI")
        })
        .map(|r| {
            let st_color = if r.is_frozen {
                Color::LightBlue
            } else if r.status.starts_with("Eligible") {
                Color::Green
            } else if r.status.starts_with("Blocked by guard") {
                Color::Yellow
            } else if r.is_focused {
                Color::Cyan
            } else {
                Color::DarkGray
            };
            Row::new(vec![
                Cell::from(r.app_name.chars().take(20).collect::<String>()),
                Cell::from(r.category.chars().take(12).collect::<String>()),
                Cell::from(format!("{:.2}W", r.live_power_w)),
                Cell::from(format!("{:.1}%", r.live_cpu_pct)),
                Cell::from(r.status.clone()).style(Style::default().fg(st_color)),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(20),
            Constraint::Length(12),
            Constraint::Length(7),
            Constraint::Length(6),
            Constraint::Min(20),
        ],
    )
    .header(
        Row::new(["Application", "Category", "Live W", "CPU %", "Decision / Blocker"])
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .bottom_margin(1),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(
                " Live Guard & Freeze Status ",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
    );
    f.render_widget(table, split[0]);

    // Right: Recent Smart Saver activity log
    let log_items: Vec<ListItem> = if app.autopilot_logs.is_empty() {
        vec![ListItem::new(Span::styled(
            " No Smart Saver events recorded yet.",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        app.autopilot_logs
            .iter()
            .take(25)
            .map(|l| ListItem::new(Span::styled(l.clone(), Style::default().fg(Color::Gray))))
            .collect()
    };

    f.render_widget(
        List::new(log_items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " Recent Activity Log ",
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )),
        ),
        split[1],
    );
}
