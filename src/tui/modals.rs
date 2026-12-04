use super::render::{category_icon_and_color, format_duration_short, make_usage_bar};
use super::state::AppUi;
use crate::autopilot::{config_file_path, is_app_whitelisted};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Sparkline},
    Frame,
};

pub(super) fn draw_app_details_modal(f: &mut Frame, app: &mut AppUi, area: Rect) {
    let popup_width = area.width.saturating_sub(6).min(64);
    let popup_height = area.height.saturating_sub(4).min(20);
    let popup_area = Rect {
        x: (area.width.saturating_sub(popup_width)) / 2,
        y: (area.height.saturating_sub(popup_height)) / 2,
        width: popup_width,
        height: popup_height,
    };
    app.modal_area = popup_area;

    f.render_widget(Clear, popup_area);
    draw_app_inspector(f, app, popup_area, true);
}

pub(super) fn draw_app_inspector(f: &mut Frame, app: &mut AppUi, area: Rect, is_modal: bool) {
    let title = if is_modal {
        " 🔍 App Battery Details [Esc / Enter / d: Close] "
    } else {
        " 🔍 App Battery Details [d: hide] "
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(
            Style::default().fg(if is_modal {
                Color::Cyan
            } else {
                Color::DarkGray
            }),
        )
        .style(if is_modal {
            Style::default().bg(Color::Rgb(18, 22, 30))
        } else {
            Style::default()
        })
        .title(Span::styled(
            title,
            Style::default()
                .fg(if is_modal { Color::LightCyan } else { Color::White })
                .add_modifier(Modifier::BOLD),
        ));

    let inner = block.inner(area);
    f.render_widget(block, area);

    let Some(idx) = app.table_state.selected() else {
        f.render_widget(
            Paragraph::new("No application selected.").style(Style::default().fg(Color::DarkGray)),
            inner,
        );
        return;
    };
    let Some(sel) = app.apps.get(idx).cloned() else {
        return;
    };

    let (icon, cat_color) = category_icon_and_color(&sel.category);
    let is_spiking = app.is_app_spiking(&sel);

    let show_procs = !app.selected_app_procs.is_empty() && inner.height >= 18;
    let sections = if show_procs {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(11),
                Constraint::Length(5),
                Constraint::Length(4),
            ])
            .split(inner)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(10), Constraint::Length(4)])
            .split(inner)
    };

    let mwh = sel.energy_wh * 1000.0;
    let bar = make_usage_bar(sel.share_of_drain_pct, 16);
    let bg_pct = (sel.battery_pct - sel.focused_battery_pct).max(0.0);

    let status_badge = if sel.is_focused {
        Span::styled(
            " 🎯 FOCUSED",
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        )
    } else if is_spiking {
        Span::styled(
            " 🔥 Spike",
            Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        )
    } else if sel.is_frozen {
        Span::styled(
            " ❄ FROZEN",
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::raw("")
    };

    let z_label = if sel.is_frozen {
        "[z] Resume  "
    } else {
        "[z] Freeze  "
    };
    let w_label = if is_app_whitelisted(&app.autopilot_config, &sel.app_name) {
        "[w] Unwhitelist  "
    } else {
        "[w] Whitelist  "
    };
    let x_label = "[x] Stop";

    let live_power_text = if is_spiking {
        format!(
            "{:.2} W  (Peak: {:.2} W · 🔥 BG SPIKE)",
            sel.live_power_w, sel.peak_power_w
        )
    } else {
        format!(
            "{:.2} W  (Peak: {:.2} W · {})",
            sel.live_power_w, sel.peak_power_w, sel.confidence
        )
    };
    let live_power_style = if is_spiking {
        Style::default()
            .fg(Color::LightRed)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::LightGreen)
    };

    let items = vec![
        ListItem::new(Line::from(vec![
            Span::styled(
                format!(" {} {} ", icon, sel.app_name),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("[{}]", sel.category),
                Style::default().fg(cat_color),
            ),
            status_badge,
        ])),
        ListItem::new(Line::from("")),
        ListItem::new(Line::from(vec![
            Span::styled(" Share of Drain: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{} {:.1}%", bar, sel.share_of_drain_pct),
                Style::default().fg(Color::LightYellow).add_modifier(Modifier::BOLD),
            ),
        ])),
        ListItem::new(Line::from(vec![
            Span::styled(" Battery Used:   ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.2}% total", sel.battery_pct),
                Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
            ),
        ])),
        ListItem::new(Line::from(vec![
            Span::styled(" Focused Drain:  ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!(
                    "{:.2}% ({}) · Bg {:.2}%",
                    sel.focused_battery_pct,
                    format_duration_short(sel.focused_secs),
                    bg_pct
                ),
                Style::default().fg(Color::LightCyan).add_modifier(Modifier::BOLD),
            ),
        ])),
        ListItem::new(Line::from(vec![
            Span::styled(" Energy Used:    ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.2} Wh  ({:.0} mWh)", sel.energy_wh, mwh),
                Style::default().fg(Color::LightCyan).add_modifier(Modifier::BOLD),
            ),
        ])),
        ListItem::new(Line::from(vec![
            Span::styled(" Live Power:     ", Style::default().fg(Color::Gray)),
            Span::styled(live_power_text, live_power_style),
        ])),
        ListItem::new(Line::from(vec![
            Span::styled(" Live Load:      ", Style::default().fg(Color::Gray)),
            Span::styled(
                if sel.live_gpu_pct >= 0.1 || sel.io_mb_per_s >= 0.05 {
                    format!(
                        "CPU {:.1}% · GPU {:.1}% · I/O {:.1} MB/s",
                        sel.live_cpu_pct, sel.live_gpu_pct, sel.io_mb_per_s
                    )
                } else {
                    format!("CPU {:.1}%", sel.live_cpu_pct)
                },
                Style::default().fg(Color::White),
            ),
        ])),
        ListItem::new(Line::from(vec![
            Span::styled(" Active Time:    ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!(
                    "{}  (CPU: {})",
                    format_duration_short(sel.active_secs),
                    format_duration_short(sel.cpu_secs)
                ),
                Style::default().fg(Color::White),
            ),
        ])),
        ListItem::new(Line::from(vec![
            Span::styled(" Memory & PIDs:  ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.1} MB  ({} procs/threads)", sel.memory_mb, sel.pids_count),
                Style::default().fg(Color::Gray),
            ),
        ])),
        ListItem::new(Line::from(vec![
            Span::styled(" Systemd Unit:   ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                sel.unit_hint.chars().take(28).collect::<String>(),
                Style::default().fg(Color::DarkGray),
            ),
        ])),
        ListItem::new(Line::from(vec![
            Span::styled(" Smart Saver:    ", Style::default().fg(Color::Gray)),
            Span::styled(
                app.selected_app_freeze_status
                    .as_deref()
                    .unwrap_or("—")
                    .chars()
                    .take(36)
                    .collect::<String>(),
                Style::default().fg(Color::Yellow),
            ),
        ])),
        ListItem::new(Line::from(vec![
            Span::styled(" App Controls:   ", Style::default().fg(Color::Gray)),
            Span::styled(
                z_label,
                Style::default().fg(Color::LightCyan).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                w_label,
                Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                x_label,
                Style::default().fg(Color::LightRed).add_modifier(Modifier::BOLD),
            ),
        ])),
    ];

    app.details_action_rects.clear();
    if sections[0].height > 12 {
        let ctrl_y = sections[0].y.saturating_add(12);
        let right = sections[0].x.saturating_add(sections[0].width);
        let mut x = sections[0].x.saturating_add(17);
        for (lbl, ch) in [(z_label, 'z'), (w_label, 'w'), (x_label, 'x')] {
            let w = lbl.trim_end().chars().count() as u16;
            let clamped = w.min(right.saturating_sub(x));
            if clamped > 0 {
                app.details_action_rects
                    .push((Rect::new(x, ctrl_y, clamped, 1), ch));
            }
            x = x.saturating_add(lbl.chars().count() as u16);
        }
    }

    f.render_widget(List::new(items), sections[0]);

    if show_procs {
        let proc_items: Vec<ListItem> = app
            .selected_app_procs
            .iter()
            .take(4)
            .map(|p| {
                let name_short: String = p.name.chars().take(16).collect();
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!(" {:<16} ", name_short),
                        Style::default().fg(Color::White),
                    ),
                    Span::styled(
                        format!("{:>7} ", format_duration_short(p.cpu_secs)),
                        Style::default().fg(Color::LightCyan),
                    ),
                    Span::styled(
                        format!("{:>5.0} MB", p.memory_mb),
                        Style::default().fg(Color::Gray),
                    ),
                ]))
            })
            .collect();
        let proc_list = List::new(proc_items).block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " Top Processes (cgroup) ",
                    Style::default().fg(Color::DarkGray),
                )),
        );
        f.render_widget(proc_list, sections[1]);
    }

    // Mini Sparkline of this app's recent energy buckets
    let spark_data: Vec<u64> = if app.selected_app_buckets.is_empty() {
        vec![(sel.battery_pct * 100.0).round() as u64; 8]
    } else {
        app.selected_app_buckets
            .iter()
            .map(|&(_, pct, _)| (pct * 1000.0).round().max(1.0) as u64)
            .collect()
    };

    let spark = Sparkline::default()
        .block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " Activity Trend ",
                    Style::default().fg(Color::DarkGray),
                )),
        )
        .data(&spark_data)
        .style(Style::default().fg(Color::Cyan));

    let spark_area = if show_procs { sections[2] } else { sections[1] };
    f.render_widget(spark, spark_area);
}


pub(super) fn draw_optimizer_modal(f: &mut Frame, app: &mut AppUi, area: Rect) {
    let Some((targets, sel_idx)) = &app.optimizer_modal else {
        return;
    };
    let sel_idx = *sel_idx;

    let popup_width = area.width.saturating_sub(8).min(96);
    let popup_height = area.height.saturating_sub(4).min(24);
    let popup_area = Rect {
        x: (area.width.saturating_sub(popup_width)) / 2,
        y: (area.height.saturating_sub(popup_height)) / 2,
        width: popup_width,
        height: popup_height,
    };
    app.modal_area = popup_area;

    f.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        )
        .style(Style::default().bg(Color::Rgb(18, 22, 30)))
        .title(Span::styled(
            " ⚡ Battery Optimizer — Turn Off Unused Services & Background Hogs ",
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        ));

    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(6),
            Constraint::Length(2),
        ])
        .split(inner);
    app.modal_list_area = chunks[1];

    let total_sel_watts: f64 = targets
        .iter()
        .filter(|t| t.selected)
        .map(|t| t.estimated_watts)
        .sum();
    let total_sel_ram: f64 = targets
        .iter()
        .filter(|t| t.selected)
        .map(|t| t.memory_mb)
        .sum();
    let total_sel_count = targets.iter().filter(|t| t.selected).count();

    let header_line = Line::from(vec![
        Span::styled(
            format!(" Selected: {} item(s)", total_sel_count),
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
        ),
        Span::styled("   •   Estimated Savings: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("~{:.1} W", total_sel_watts),
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("   •   RAM to Free: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("{:.0} MB", total_sel_ram),
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    f.render_widget(Paragraph::new(header_line), chunks[0]);

    if targets.is_empty() {
        app.optimizer_list_state.select(None);
        f.render_widget(
            Paragraph::new(" ✨ Your system is already clean! No unused background hogs detected.")
                .style(Style::default().fg(Color::LightGreen)),
            chunks[1],
        );
    } else {
        let items: Vec<ListItem> = targets
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let check = if t.selected { "[✓]" } else { "[ ]" };
                let is_curr = i == sel_idx;
                let bg = if is_curr {
                    Color::Rgb(42, 54, 72)
                } else {
                    Color::Rgb(18, 22, 30)
                };
                let line = Line::from(vec![
                    Span::styled(
                        format!(" {} ", check),
                        Style::default()
                            .fg(if t.selected {
                                Color::LightGreen
                            } else {
                                Color::DarkGray
                            })
                            .bg(bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{:<36}", t.display_name),
                        Style::default()
                            .fg(Color::White)
                            .bg(bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" ~{:>4.2} W ", t.estimated_watts),
                        Style::default().fg(Color::LightYellow).bg(bg),
                    ),
                    Span::styled(
                        if t.memory_mb > 0.0 {
                            format!(" {:>5.0} MB  ({:>3} procs) ", t.memory_mb, t.pids_count)
                        } else {
                            " System Power Tunable ".to_string()
                        },
                        Style::default().fg(Color::Cyan).bg(bg),
                    ),
                    Span::styled(
                        format!("— {}", t.reason),
                        Style::default().fg(Color::Gray).bg(bg),
                    ),
                ]);
                ListItem::new(line)
            })
            .collect();

        app.optimizer_list_state
            .select(Some(sel_idx.min(items.len() - 1)));
        f.render_stateful_widget(List::new(items), chunks[1], &mut app.optimizer_list_state);
    }

    let run_prefix = " Enter / o";
    let run_suffix = ": Optimize Selected Now   ";
    let toggle_part = "Space: Toggle Item   a: Select/Deselect All   ";
    let cancel_prefix = "Esc";
    let cancel_suffix = ": Cancel";
    let run_w = (run_prefix.len() + run_suffix.trim_end().len()) as u16;
    let cancel_x = chunks[2]
        .x
        .saturating_add((run_prefix.len() + run_suffix.len() + toggle_part.len()) as u16);
    let cancel_w = (cancel_prefix.len() + cancel_suffix.len()) as u16;
    let right_edge = chunks[2].x.saturating_add(chunks[2].width);
    app.optimizer_run_area = Rect::new(
        chunks[2].x,
        chunks[2].y,
        run_w.min(chunks[2].width),
        1,
    );
    app.optimizer_cancel_area = Rect::new(
        cancel_x.min(right_edge),
        chunks[2].y,
        cancel_w.min(right_edge.saturating_sub(cancel_x)),
        1,
    );

    let help_line = Line::from(vec![
        Span::styled(
            run_prefix,
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(run_suffix, Style::default().fg(Color::White)),
        Span::styled("Space", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::styled(": Toggle Item   ", Style::default().fg(Color::Gray)),
        Span::styled("a", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::styled(": Select/Deselect All   ", Style::default().fg(Color::Gray)),
        Span::styled(
            cancel_prefix,
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ),
        Span::styled(cancel_suffix, Style::default().fg(Color::Gray)),
    ]);
    f.render_widget(Paragraph::new(help_line), chunks[2]);
}

pub(super) fn draw_autopilot_modal(f: &mut Frame, app: &mut AppUi, area: Rect) {
    let Some(sel_idx) = app.autopilot_modal else {
        return;
    };

    let popup_width = area.width.saturating_sub(6).min(96);
    let popup_height = area.height.saturating_sub(4).min(27);
    let popup_area = Rect {
        x: (area.width.saturating_sub(popup_width)) / 2,
        y: (area.height.saturating_sub(popup_height)) / 2,
        width: popup_width,
        height: popup_height,
    };
    app.modal_area = popup_area;

    f.render_widget(Clear, popup_area);

    let cfg = &app.autopilot_config;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        )
        .style(Style::default().bg(Color::Rgb(16, 22, 28)))
        .title(Span::styled(
            " 🤖 Smart Battery Saver — Configurable Rules & App Whitelist ",
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ));

    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(12),
            Constraint::Min(5),
            Constraint::Length(1),
        ])
        .split(inner);
    app.modal_list_area = chunks[1];

    let cfg_path_line = Line::from(vec![
        Span::styled(" Config: ", Style::default().fg(Color::Gray)),
        Span::styled(
            config_file_path().display().to_string(),
            Style::default().fg(Color::Cyan),
        ),
    ]);
    f.render_widget(Paragraph::new(cfg_path_line), chunks[0]);

    let rules = [
        (
            "Smart Saver Master Switch",
            if cfg.enabled { "ENABLED".to_string() } else { "DISABLED".to_string() },
            "Enable/disable automatic power rules in background",
        ),
        (
            "Auto-Switch Power Profile",
            if cfg.auto_switch_power_profile { "ON".to_string() } else { "OFF".to_string() },
            "Switch to power-saver on low battery / balanced on AC",
        ),
        (
            "Auto-Freeze Idle Apps",
            if cfg.auto_freeze_enabled { "ON".to_string() } else { "OFF".to_string() },
            "Freeze unfocused background hogs (cgroup v2 / SIGSTOP)",
        ),
        (
            "Idle Freeze Timeout",
            format!("{} min", cfg.idle_freeze_mins),
            "Minutes unfocused before auto-freezing an app",
        ),
        (
            "Idle Power Threshold",
            format!("{:.1} W", cfg.idle_power_threshold_w),
            "Minimum background power draw to trigger auto-freeze",
        ),
        (
            "Low Battery Threshold",
            format!("{:.0}%", cfg.low_battery_pct),
            "Trigger power-saver profile & dim keyboard",
        ),
        (
            "Critical Battery Threshold",
            format!("{:.0}%", cfg.critical_battery_pct),
            "Auto-stop unused background services on critical charge",
        ),
        (
            "Dim Keyboard on Low Battery",
            if cfg.dim_kbd_on_low_battery { "ON".to_string() } else { "OFF".to_string() },
            "Turn off keyboard backlight below Low Battery %",
        ),
        (
            "s2idle Lid-Close Saver",
            if cfg.s2idle_sleep_saver { "ON".to_string() } else { "OFF".to_string() },
            "Block Bluetooth & enforce power-saver on lid close",
        ),
        (
            "Alert Notifications",
            if cfg.notifications_enabled { "ON".to_string() } else { "OFF".to_string() },
            "Enable/disable desktop alerts (low battery, high drain, autopilot)",
        ),
    ];

    let rule_items: Vec<ListItem> = rules
        .iter()
        .enumerate()
        .map(|(i, (label, val, desc))| {
            let is_sel = i == sel_idx;
            let bg = if is_sel { Color::Rgb(32, 48, 56) } else { Color::Reset };
            let prefix = if is_sel { " ▶ " } else { "   " };
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{prefix}{:<28}", label),
                    Style::default()
                        .fg(if is_sel { Color::LightYellow } else { Color::White })
                        .bg(bg)
                        .add_modifier(if is_sel { Modifier::BOLD } else { Modifier::empty() }),
                ),
                Span::styled(
                    format!("[{:^10}]", val),
                    Style::default()
                        .fg(Color::LightGreen)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  {desc}"),
                    Style::default().fg(Color::Gray).bg(bg),
                ),
            ]))
        })
        .collect();
    app.autopilot_modal_list_state
        .select(Some(sel_idx.min(rules.len() - 1)));
    f.render_stateful_widget(
        List::new(rule_items),
        chunks[1],
        &mut app.autopilot_modal_list_state,
    );

    let bottom_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(chunks[2]);

    let whitelist_text = if cfg.whitelist.is_empty() {
        vec![ListItem::new(Span::styled(
            " (none — press 'w' on any app to protect it)",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        cfg.whitelist
            .iter()
            .map(|app_name| {
                ListItem::new(Span::styled(
                    format!(" 🛡 {app_name}"),
                    Style::default().fg(Color::LightGreen),
                ))
            })
            .collect()
    };
    f.render_widget(
        List::new(whitelist_text).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " 🛡 Protected Whitelist ",
                    Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD),
                )),
        ),
        bottom_cols[0],
    );

    let logs = &app.autopilot_logs;
    let log_items: Vec<ListItem> = if logs.is_empty() {
        vec![ListItem::new(Span::styled(
            " No Smart Saver actions recorded yet.",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        logs.iter()
            .take(8)
            .map(|entry| {
                ListItem::new(Span::styled(
                    format!(" • {entry}"),
                    Style::default().fg(Color::Gray),
                ))
            })
            .collect()
    };
    f.render_widget(
        List::new(log_items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " 📜 Recent Smart Saver Log ",
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                )),
        ),
        bottom_cols[1],
    );

    let help_line = Line::from(vec![
        Span::styled(" ↑/↓", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::styled(": Select Rule   ", Style::default().fg(Color::Gray)),
        Span::styled("←/→/Space/Click", Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD)),
        Span::styled(": Adjust / Toggle (auto-saved)   ", Style::default().fg(Color::Gray)),
        Span::styled("Esc/A", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::styled(": Close", Style::default().fg(Color::Gray)),
    ]);
    f.render_widget(Paragraph::new(help_line), chunks[3]);
}

pub(super) fn draw_confirm_stop_modal(f: &mut Frame, app: &mut AppUi, area: Rect) {
    let Some(target_app) = app.confirm_stop_app.clone() else {
        return;
    };
    let popup_width = area.width.saturating_sub(8).min(64);
    let popup_height = 7u16.min(area.height.saturating_sub(2));
    let popup_area = Rect {
        x: (area.width.saturating_sub(popup_width)) / 2,
        y: (area.height.saturating_sub(popup_height)) / 2,
        width: popup_width,
        height: popup_height,
    };
    app.modal_area = popup_area;
    f.render_widget(Clear, popup_area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::LightRed).add_modifier(Modifier::BOLD))
        .style(Style::default().bg(Color::Rgb(24, 18, 22)))
        .title(Span::styled(
            " ⚠ Confirm Stop Application ",
            Style::default().fg(Color::LightRed).add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);

    let yes_prefix = " [y / Enter]";
    let yes_suffix = ": Confirm Stop    ";
    let no_prefix = "[n / Esc]";
    let no_suffix = ": Cancel";
    if inner.height > 3 {
        let btn_y = inner.y.saturating_add(3);
        let right_edge = inner.x.saturating_add(inner.width);
        let yes_w = (yes_prefix.len() + yes_suffix.trim_end().len()) as u16;
        let no_x = inner.x.saturating_add((yes_prefix.len() + yes_suffix.len()) as u16);
        let no_w = (no_prefix.len() + no_suffix.len()) as u16;
        app.confirm_yes_area = Rect::new(inner.x, btn_y, yes_w.min(inner.width), 1);
        app.confirm_no_area = Rect::new(
            no_x.min(right_edge),
            btn_y,
            no_w.min(right_edge.saturating_sub(no_x)),
            1,
        );
    }

    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled(" Stop ", Style::default().fg(Color::White)),
            Span::styled(
                target_app,
                Style::default().fg(Color::LightYellow).add_modifier(Modifier::BOLD),
            ),
            Span::styled("? Unsaved work may be lost.", Style::default().fg(Color::White)),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(yes_prefix, Style::default().fg(Color::LightRed).add_modifier(Modifier::BOLD)),
            Span::styled(yes_suffix, Style::default().fg(Color::Gray)),
            Span::styled(no_prefix, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(no_suffix, Style::default().fg(Color::Gray)),
        ]),
    ];
    f.render_widget(Paragraph::new(lines), inner);
}
