use super::render::{draw_ui, should_show_charts, should_show_details_panel};
use super::state::{ActiveView, AppUi, TimeWindow};
use crate::autopilot::{
    config_file_path, load_autopilot_config, save_autopilot_config, set_autopilot_enabled,
};
use crate::db::Database;
use crate::optimize::{execute_optimizations, scan_optimization_targets, stop_or_kill_app};
use crate::service::{
    install_signal_handlers, install_systemd_service, is_service_file_installed, is_stop_requested,
};
use crate::statusbar::send_status_notification;
use anyhow::Result;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        MouseButton, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, layout::Rect, Terminal};
use std::io;
use std::time::{Duration, Instant};

fn cleanup_terminal_input() {
    while event::poll(Duration::ZERO).unwrap_or(false) {
        let _ = event::read();
    }
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            LeaveAlternateScreen,
            DisableMouseCapture,
            crossterm::cursor::Show
        );
        let _ = disable_raw_mode();
        cleanup_terminal_input();
    }
}

pub fn run_tui(db: Database) -> Result<()> {
    install_signal_handlers();
    let orig_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let _ = execute!(
            io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            crossterm::cursor::Show
        );
        let _ = disable_raw_mode();
        cleanup_terminal_input();
        orig_hook(panic_info);
    }));

    enable_raw_mode()?;
    let _term_guard = TerminalGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    // Disable Any-Event (?1003) and Button-Motion (?1002) tracking while keeping clicks & scroll (?1000+?1006).
    let _ = io::Write::write_all(&mut stdout, b"\x1b[?1003l\x1b[?1002l");
    let _ = io::Write::flush(&mut stdout);
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = AppUi::new(db)?;
    let res = run_tui_loop(&mut terminal, &mut app);
    if !app.daemon_running {
        app.autopilot.thaw_all(&app.db);
    }

    drop(terminal);
    drop(_term_guard);

    res
}

fn run_tui_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppUi,
) -> Result<()> {
    let tick_rate = Duration::from_millis(2000);
    let mut last_tick = Instant::now();

    loop {
        if is_stop_requested() {
            return Ok(());
        }

        if let Some(rx) = &app.pending_optimization {
            match rx.try_recv() {
                Ok(report) => {
                    app.pending_optimization = None;
                    app.refresh_data(true)?;
                    if !report.actions_taken.is_empty() {
                        app.status_message = Some((
                            format!(
                                "⚡ Optimized {} target(s): freed {:.0} MB RAM, stopped {} threads (~{:.1} W saved)",
                                report.actions_taken.len(),
                                report.freed_memory_mb,
                                report.stopped_pids,
                                report.estimated_watts_saved
                            ),
                            Instant::now(),
                        ));
                    } else if let Some(err) = report.failed_actions.first() {
                        app.status_message = Some((err.clone(), Instant::now()));
                    } else {
                        app.status_message = Some((
                            "No optimization targets were selected.".to_string(),
                            Instant::now(),
                        ));
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    app.pending_optimization = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        if let Some(rx) = &app.pending_stop {
            match rx.try_recv() {
                Ok(Ok(msg)) => {
                    app.pending_stop = None;
                    app.refresh_data(true)?;
                    app.status_message = Some((msg, Instant::now()));
                }
                Ok(Err(err)) => {
                    app.pending_stop = None;
                    app.status_message = Some((format!("Stop error: {err}"), Instant::now()));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    app.pending_stop = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        terminal.draw(|f| draw_ui(f, app))?;

        let timeout = if app.pending_optimization.is_some() || app.pending_stop.is_some() {
            Duration::from_millis(150)
        } else {
            tick_rate
                .checked_sub(last_tick.elapsed())
                .unwrap_or(Duration::ZERO)
        };

        let mut drained = 0usize;
        while drained < 64
            && event::poll(if drained == 0 {
                timeout
            } else {
                Duration::ZERO
            })?
        {
            drained += 1;
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(key.code, KeyCode::Char('c' | 'C'))
                    {
                        return Ok(());
                    }
                    if let Some(target_app) = app.confirm_stop_app.clone() {
                        match key.code {
                            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                                app.confirm_stop_app = None;
                                if app.pending_stop.is_some() {
                                    app.status_message = Some((
                                        "⏳ Another stop request is already in progress..."
                                            .to_string(),
                                        Instant::now(),
                                    ));
                                } else {
                                    let (tx, rx) = std::sync::mpsc::channel();
                                    app.pending_stop = Some(rx);
                                    app.status_message = Some((
                                        format!("⏳ Stopping {target_app} gracefully..."),
                                        Instant::now(),
                                    ));
                                    std::thread::spawn(move || {
                                        let res =
                                            stop_or_kill_app(&target_app).map_err(|e| e.to_string());
                                        let _ = tx.send(res);
                                    });
                                }
                            }
                            _ => {
                                app.confirm_stop_app = None;
                                app.status_message = Some((
                                    format!("Cancelled stopping {target_app}"),
                                    Instant::now(),
                                ));
                            }
                        }
                        continue;
                    }

                    if let Some((targets, sel_idx)) = &mut app.optimizer_modal {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('q') => {
                                app.optimizer_modal = None;
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                if !targets.is_empty() {
                                    *sel_idx = (*sel_idx + 1).min(targets.len() - 1);
                                }
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                *sel_idx = sel_idx.saturating_sub(1);
                            }
                            KeyCode::Char(' ') => {
                                if let Some(t) = targets.get_mut(*sel_idx) {
                                    t.selected = !t.selected;
                                }
                            }
                            KeyCode::Char('a') => {
                                let all_selected = targets.iter().all(|t| t.selected);
                                for t in targets.iter_mut() {
                                    t.selected = !all_selected;
                                }
                            }
                            KeyCode::Enter | KeyCode::Char('o') => {
                                let chosen = targets.clone();
                                app.optimizer_modal = None;
                                let (tx, rx) = std::sync::mpsc::channel();
                                app.pending_optimization = Some(rx);
                                app.status_message = Some((
                                    "⏳ Optimizing selected targets in background...".to_string(),
                                    Instant::now(),
                                ));
                                std::thread::spawn(move || {
                                    let report = execute_optimizations(&chosen);
                                    let _ = tx.send(report);
                                });
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if let Some(sel_idx) = &mut app.autopilot_modal {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('A') => {
                                app.autopilot_modal = None;
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                *sel_idx = (*sel_idx + 1).min(9);
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                *sel_idx = sel_idx.saturating_sub(1);
                            }
                            KeyCode::Left
                            | KeyCode::Char('h')
                            | KeyCode::Right
                            | KeyCode::Char('l')
                            | KeyCode::Char(' ')
                            | KeyCode::Enter => {
                                let inc = !matches!(key.code, KeyCode::Left | KeyCode::Char('h'));
                                let cfg = &mut app.autopilot_config;
                                let mut already_saved = false;
                                match *sel_idx {
                                    0 => {
                                        cfg.enabled = !cfg.enabled;
                                        app.autopilot_enabled = cfg.enabled;
                                        let _ = set_autopilot_enabled(&app.db, cfg.enabled);
                                        already_saved = true;
                                    }
                                    1 => cfg.auto_switch_power_profile = !cfg.auto_switch_power_profile,
                                    2 => cfg.auto_freeze_enabled = !cfg.auto_freeze_enabled,
                                    3 => {
                                        if inc {
                                            cfg.idle_freeze_mins = (cfg.idle_freeze_mins + 5).min(120);
                                        } else {
                                            cfg.idle_freeze_mins = cfg.idle_freeze_mins.saturating_sub(5).max(5);
                                        }
                                    }
                                    4 => {
                                        if inc {
                                            cfg.idle_power_threshold_w =
                                                ((cfg.idle_power_threshold_w + 0.1).min(5.0) * 10.0).round() / 10.0;
                                        } else {
                                            cfg.idle_power_threshold_w =
                                                ((cfg.idle_power_threshold_w - 0.1).max(0.2) * 10.0).round() / 10.0;
                                        }
                                    }
                                    5 => {
                                        if inc {
                                            cfg.low_battery_pct = (cfg.low_battery_pct + 5.0).min(80.0);
                                        } else {
                                            cfg.low_battery_pct = (cfg.low_battery_pct - 5.0)
                                                .max(cfg.critical_battery_pct + 5.0);
                                        }
                                    }
                                    6 => {
                                        if inc {
                                            cfg.critical_battery_pct = (cfg.critical_battery_pct + 5.0)
                                                .min(cfg.low_battery_pct - 5.0);
                                        } else {
                                            cfg.critical_battery_pct =
                                                (cfg.critical_battery_pct - 5.0).max(5.0);
                                        }
                                    }
                                    7 => cfg.dim_kbd_on_low_battery = !cfg.dim_kbd_on_low_battery,
                                    8 => cfg.s2idle_sleep_saver = !cfg.s2idle_sleep_saver,
                                    9 => cfg.notifications_enabled = !cfg.notifications_enabled,
                                    _ => {}
                                }
                                if !already_saved {
                                    let _ = save_autopilot_config(cfg);
                                }
                                app.status_message = Some((
                                    format!("Saved Smart Saver rules to {}", config_file_path().display()),
                                    Instant::now(),
                                ));
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if app.details_modal_open {
                        match key.code {
                            KeyCode::Esc
                            | KeyCode::Enter
                            | KeyCode::Char('d')
                            | KeyCode::Char('q') => {
                                app.details_modal_open = false;
                            }
                            KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                            KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                            KeyCode::Char(c @ ('z' | 'x' | 'w')) => {
                                app.handle_selected_app_action(c)?;
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if app.search_active {
                        match key.code {
                            KeyCode::Esc => {
                                app.search_query.clear();
                                app.search_active = false;
                                app.apply_filter_and_sort();
                            }
                            KeyCode::Enter => {
                                app.search_active = false;
                            }
                            KeyCode::Backspace => {
                                app.search_query.pop();
                                app.apply_filter_and_sort();
                            }
                            KeyCode::Down => app.move_selection(1),
                            KeyCode::Up => app.move_selection(-1),
                            KeyCode::Char(c) => {
                                app.search_query.push(c);
                                app.apply_filter_and_sort();
                            }
                            _ => {}
                        }
                        continue;
                    }

                    let term_size = terminal.size().unwrap_or_default();
                    let term_rect = Rect::new(0, 0, term_size.width, term_size.height);

                    match key.code {
                        KeyCode::Char('q') => return Ok(()),
                        KeyCode::Char('v') => app.cycle_view(),
                        KeyCode::F(1) => app.set_view(ActiveView::Apps),
                        KeyCode::F(2) => app.set_view(ActiveView::Sleep),
                        KeyCode::F(3) => app.set_view(ActiveView::Health),
                        KeyCode::F(4) => app.set_view(ActiveView::Autopilot),
                        KeyCode::Esc => {
                            if app.active_view != ActiveView::Apps {
                                app.set_view(ActiveView::Apps);
                            } else if !app.search_query.is_empty() {
                                app.search_query.clear();
                                app.apply_filter_and_sort();
                            } else {
                                return Ok(());
                            }
                        }
                        KeyCode::Char('/') => {
                            app.search_active = true;
                        }
                        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                        KeyCode::PageDown => app.move_selection(8),
                        KeyCode::PageUp => app.move_selection(-8),
                        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                            app.window = app.window.next();
                            app.refresh_data(false)?;
                        }
                        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                            app.window = app.window.prev();
                            app.refresh_data(false)?;
                        }
                        KeyCode::Char('1') => {
                            app.window = TimeWindow::SinceCharge;
                            app.refresh_data(false)?;
                        }
                        KeyCode::Char('2') => {
                            app.window = TimeWindow::Last6Hours;
                            app.refresh_data(false)?;
                        }
                        KeyCode::Char('3') => {
                            app.window = TimeWindow::Last24Hours;
                            app.refresh_data(false)?;
                        }
                        KeyCode::Char('4') => {
                            app.window = TimeWindow::Last7Days;
                            app.refresh_data(false)?;
                        }
                        KeyCode::Char('s') => {
                            app.sort_by = app.sort_by.next();
                            app.apply_filter_and_sort();
                        }
                        KeyCode::Char('f') => {
                            app.filter = app.filter.next();
                            app.apply_filter_and_sort();
                        }
                        KeyCode::Char('c') => {
                            let currently_shown = should_show_charts(app, term_rect);
                            app.charts_mode = app.charts_mode.toggle(currently_shown);
                        }
                        KeyCode::Enter => {
                            if !should_show_details_panel(app, term_rect) {
                                app.details_modal_open = !app.details_modal_open;
                            }
                        }
                        KeyCode::Char('d') => {
                            if term_rect.width < 120 {
                                app.details_modal_open = !app.details_modal_open;
                            } else {
                                let currently_shown = should_show_details_panel(app, term_rect);
                                app.details_mode = app.details_mode.toggle(currently_shown);
                            }
                        }
                        KeyCode::Char('o') => {
                            if app.pending_optimization.is_some() {
                                app.status_message = Some((
                                    "⏳ Optimization is already running in background..."
                                        .to_string(),
                                    Instant::now(),
                                ));
                            } else {
                                let targets = scan_optimization_targets(app.battery.power_w);
                                app.optimizer_modal = Some((targets, 0));
                            }
                        }
                        KeyCode::Char(c @ ('z' | 'x' | 'w')) => {
                            app.handle_selected_app_action(c)?;
                        }
                        KeyCode::Char('a') => {
                            let next_state = !app.autopilot_enabled;
                            if let Ok(msg) = set_autopilot_enabled(&app.db, next_state) {
                                app.autopilot_enabled = next_state;
                                app.autopilot_config.enabled = next_state;
                                app.status_message = Some((format!("🤖 {msg}"), Instant::now()));
                            }
                        }
                        KeyCode::Char('A') => {
                            app.autopilot_config = load_autopilot_config();
                            app.autopilot_modal = Some(0);
                        }
                        KeyCode::Char('r') => {
                            app.refresh_data(true)?;
                            app.status_message =
                                Some(("Refreshed live battery & app stats".to_string(), Instant::now()));
                        }
                        KeyCode::Char('n') => {
                            let _ = send_status_notification(&app.battery, &app.apps);
                            app.status_message = Some((
                                "🔔 Sent desktop notification with battery & top apps summary".to_string(),
                                Instant::now(),
                            ));
                        }
                        KeyCode::Char('i') => {
                            match install_systemd_service(5) {
                                Ok(msg) => {
                                    let first_line = msg.lines().next().unwrap_or("Service installed").to_string();
                                    app.status_message = Some((first_line, Instant::now()));
                                    app.service_installed = is_service_file_installed();
                                }
                                Err(e) => {
                                    app.status_message = Some((format!("Service error: {e}"), Instant::now()));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => {
                    if matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Drag(_)) {
                        continue;
                    }
                    let col = mouse.column;
                    let row = mouse.row;
                    let in_rect = |r: Rect| -> bool {
                        col >= r.x
                            && col < r.x.saturating_add(r.width)
                            && row >= r.y
                            && row < r.y.saturating_add(r.height)
                    };

                    if app.optimizer_modal.is_some() {
                        if let Some((targets, sel_idx)) = &mut app.optimizer_modal {
                            match mouse.kind {
                                MouseEventKind::ScrollDown => {
                                    if !targets.is_empty() {
                                        *sel_idx = (*sel_idx + 1).min(targets.len() - 1);
                                    }
                                }
                                MouseEventKind::ScrollUp => {
                                    *sel_idx = sel_idx.saturating_sub(1);
                                }
                                MouseEventKind::Down(MouseButton::Right) => {
                                    app.optimizer_modal = None;
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }

                    if app.autopilot_modal.is_some() {
                        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Right)) {
                            app.autopilot_modal = None;
                        }
                        continue;
                    }

                    if app.details_modal_open {
                        match mouse.kind {
                            MouseEventKind::ScrollDown => app.move_selection(1),
                            MouseEventKind::ScrollUp => app.move_selection(-1),
                            MouseEventKind::Down(MouseButton::Right) => {
                                app.details_modal_open = false;
                            }
                            _ => {}
                        }
                        continue;
                    }

                    match mouse.kind {
                        MouseEventKind::ScrollDown => app.move_selection(1),
                        MouseEventKind::ScrollUp => app.move_selection(-1),
                        MouseEventKind::Down(MouseButton::Left) => {
                            if in_rect(app.tabs_area) && app.tabs_area.width >= 4 {
                                let term_w = terminal.size().map(|s| s.width).unwrap_or(120);
                                let is_compact = term_w < 115;
                                let rel_x = col.saturating_sub(app.tabs_area.x.saturating_add(1)) as usize;
                                let mut cursor_x = 0usize;
                                let mut hit = None;
                                for &win in TimeWindow::all() {
                                    let label = if is_compact {
                                        win.short_title()
                                    } else {
                                        win.title()
                                    };
                                    // Ratatui Tabs renders `" "` + title + `" "` followed by divider `"│"`
                                    let tab_w = label.chars().count() + 2;
                                    if (cursor_x..cursor_x + tab_w).contains(&rel_x) {
                                        hit = Some(win);
                                        break;
                                    }
                                    cursor_x += tab_w + 1;
                                }
                                if let Some(win) = hit {
                                    app.window = win;
                                    app.refresh_data(false)?;
                                }
                            } else if in_rect(app.filter_area) {
                                app.filter = app.filter.next();
                                app.apply_filter_and_sort();
                            } else if in_rect(app.table_area) {
                                let header_end = app.table_area.y.saturating_add(2);
                                let bottom_edge = app
                                    .table_area
                                    .y
                                    .saturating_add(app.table_area.height.saturating_sub(1));
                                if (header_end..bottom_edge).contains(&row) {
                                    let clicked = app.table_state.offset()
                                        + row.saturating_sub(header_end) as usize;
                                    if clicked < app.apps.len() {
                                        app.table_state.select(Some(clicked));
                                        app.update_selected_app_buckets();
                                    }
                                }
                            }
                        }
                        MouseEventKind::Down(MouseButton::Right) if in_rect(app.table_area) => {
                            let header_end = app.table_area.y.saturating_add(2);
                            let bottom_edge = app
                                .table_area
                                .y
                                .saturating_add(app.table_area.height.saturating_sub(1));
                            if (header_end..bottom_edge).contains(&row) {
                                let clicked = app.table_state.offset()
                                    + row.saturating_sub(header_end) as usize;
                                if clicked < app.apps.len() {
                                    app.table_state.select(Some(clicked));
                                    app.update_selected_app_buckets();
                                    let term_size = terminal.size().unwrap_or_default();
                                    let term_rect =
                                        Rect::new(0, 0, term_size.width, term_size.height);
                                    if !should_show_details_panel(app, term_rect) {
                                        app.details_modal_open = true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        if last_tick.elapsed() >= tick_rate {
            app.refresh_data(true)?;
            last_tick = Instant::now();
        }
    }
}

