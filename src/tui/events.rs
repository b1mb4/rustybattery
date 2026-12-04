use super::render::{draw_ui, should_show_charts, should_show_details_panel};
use super::state::{
    move_list_selection, move_table_selection, ActiveView, AppUi, TimeWindow,
};
use crate::autopilot::{
    config_file_path, load_autopilot_config, save_autopilot_config, set_autopilot_enabled,
};
use crate::db::Database;
use crate::optimize::{
    execute_optimizations, scan_optimization_targets, stop_or_kill_app, OptimizationTarget,
};
use crate::service::{
    install_signal_handlers, install_systemd_service, is_service_file_installed, is_stop_requested,
};
use crate::statusbar::send_status_notification;
use anyhow::Result;
use crossterm::{
    event::{
        self, DisableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, layout::Rect, Terminal};
use std::io;
use std::time::{Duration, Instant};

/// X11 normal click/scroll tracking (`?1000h`) + RXVT (`?1015h`) + SGR extended coordinates (`?1006h`).
/// Deliberately omits button-motion (`?1002h`) and any-event motion (`?1003h`) so moving the cursor
/// does not flood stdin or trigger redraws. Importantly, we emit this directly instead of calling
/// `EnableMouseCapture` followed by `?1003l?1002l`, because `?1000/?1002/?1003` are mutually
/// exclusive in xterm-compatible terminals (VTE, Ghostty, Kitty, Alacritty, Foot, Konsole, tmux):
/// disabling `?1003l` after `EnableMouseCapture` resets mouse tracking to OFF completely.
pub(super) const ENABLE_CLICK_SCROLL_MOUSE_SEQ: &[u8] = b"\x1b[?1000h\x1b[?1015h\x1b[?1006h";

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
            DisableMouseCapture,
            LeaveAlternateScreen,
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
            DisableMouseCapture,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = disable_raw_mode();
        cleanup_terminal_input();
        orig_hook(panic_info);
    }));

    enable_raw_mode()?;
    let _term_guard = TerminalGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    io::Write::write_all(&mut stdout, ENABLE_CLICK_SCROLL_MOUSE_SEQ)?;
    io::Write::flush(&mut stdout)?;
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
            let term_size = terminal.size().unwrap_or_default();
            let term_rect = Rect::new(0, 0, term_size.width, term_size.height);
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if handle_key_event(app, key, term_rect)? {
                        return Ok(());
                    }
                }
                Event::Mouse(mouse) => {
                    handle_mouse_event(app, mouse, term_rect)?;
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

pub(super) fn point_in_rect(r: Rect, col: u16, row: u16) -> bool {
    (r.x..r.x.saturating_add(r.width)).contains(&col)
        && (r.y..r.y.saturating_add(r.height)).contains(&row)
}

/// Maps a terminal row `y` inside a bordered 1-row-header `Table` to its data index.
pub(super) fn table_row_at_y(area: Rect, offset: usize, row: u16, len: usize) -> Option<usize> {
    let header_end = area.y.saturating_add(2);
    let bottom_edge = area.y.saturating_add(area.height.saturating_sub(1));
    if (header_end..bottom_edge).contains(&row) {
        let idx = offset + row.saturating_sub(header_end) as usize;
        (idx < len).then_some(idx)
    } else {
        None
    }
}

/// Maps a terminal row `y` inside a bordered `List` (no header) to its item index.
fn bordered_list_item_at_y(area: Rect, offset: usize, row: u16, len: usize) -> Option<usize> {
    let top = area.y.saturating_add(1);
    let bottom = area.y.saturating_add(area.height.saturating_sub(1));
    if (top..bottom).contains(&row) {
        let idx = offset + row.saturating_sub(top) as usize;
        (idx < len).then_some(idx)
    } else {
        None
    }
}

/// Maps a terminal row `y` inside a borderless `List` (e.g. inside a modal) to its item index.
fn plain_list_item_at_y(area: Rect, offset: usize, row: u16, len: usize) -> Option<usize> {
    let bottom = area.y.saturating_add(area.height);
    if (area.y..bottom).contains(&row) {
        let idx = offset + row.saturating_sub(area.y) as usize;
        (idx < len).then_some(idx)
    } else {
        None
    }
}

fn start_stop_app(app: &mut AppUi, target_app: String) {
    app.confirm_stop_app = None;
    if app.pending_stop.is_some() {
        app.status_message = Some((
            "⏳ Another stop request is already in progress...".to_string(),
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
            let res = stop_or_kill_app(&target_app).map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
    }
}

fn start_optimizer(app: &mut AppUi, chosen: Vec<OptimizationTarget>) {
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

fn adjust_autopilot_rule(app: &mut AppUi, idx: usize, inc: bool) {
    let cfg = &mut app.autopilot_config;
    let mut already_saved = false;
    match idx {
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
                cfg.low_battery_pct =
                    (cfg.low_battery_pct - 5.0).max(cfg.critical_battery_pct + 5.0);
            }
        }
        6 => {
            if inc {
                cfg.critical_battery_pct =
                    (cfg.critical_battery_pct + 5.0).min(cfg.low_battery_pct - 5.0);
            } else {
                cfg.critical_battery_pct = (cfg.critical_battery_pct - 5.0).max(5.0);
            }
        }
        7 => cfg.dim_kbd_on_low_battery = !cfg.dim_kbd_on_low_battery,
        8 => cfg.s2idle_sleep_saver = !cfg.s2idle_sleep_saver,
        9 => cfg.notifications_enabled = !cfg.notifications_enabled,
        _ => return,
    }
    if !already_saved {
        let _ = save_autopilot_config(cfg);
    }
    app.status_message = Some((
        format!("Saved Smart Saver rules to {}", config_file_path().display()),
        Instant::now(),
    ));
}

pub(super) fn handle_key_event(app: &mut AppUi, key: KeyEvent, term_rect: Rect) -> Result<bool> {
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('c' | 'C'))
    {
        return Ok(true);
    }

    if let Some(target_app) = app.confirm_stop_app.clone() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                start_stop_app(app, target_app);
            }
            _ => {
                app.confirm_stop_app = None;
                app.status_message = Some((
                    format!("Cancelled stopping {target_app}"),
                    Instant::now(),
                ));
            }
        }
        return Ok(false);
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
                start_optimizer(app, chosen);
            }
            _ => {}
        }
        return Ok(false);
    }

    if let Some(sel_idx) = app.autopilot_modal {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('A') => {
                app.autopilot_modal = None;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.autopilot_modal = Some((sel_idx + 1).min(9));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.autopilot_modal = Some(sel_idx.saturating_sub(1));
            }
            KeyCode::Left
            | KeyCode::Char('h')
            | KeyCode::Right
            | KeyCode::Char('l')
            | KeyCode::Char(' ')
            | KeyCode::Enter => {
                let inc = !matches!(key.code, KeyCode::Left | KeyCode::Char('h'));
                adjust_autopilot_rule(app, sel_idx, inc);
            }
            _ => {}
        }
        return Ok(false);
    }

    if app.details_modal_open {
        match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('d') | KeyCode::Char('q') => {
                app.details_modal_open = false;
            }
            KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
            KeyCode::Char(c @ ('z' | 'x' | 'w')) => {
                app.handle_selected_app_action(c)?;
            }
            _ => {}
        }
        return Ok(false);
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
        return Ok(false);
    }

    match key.code {
        KeyCode::Char('q') => return Ok(true),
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
                return Ok(true);
            }
        }
        KeyCode::Char('/') if app.active_view == ActiveView::Apps => {
            app.search_active = true;
        }
        KeyCode::Down | KeyCode::Char('j') => app.move_active_view_selection(1),
        KeyCode::Up | KeyCode::Char('k') => app.move_active_view_selection(-1),
        KeyCode::PageDown => app.move_active_view_selection(8),
        KeyCode::PageUp => app.move_active_view_selection(-8),
        KeyCode::Tab => {
            app.window = app.window.next();
            app.refresh_data(false)?;
        }
        KeyCode::BackTab => {
            app.window = app.window.prev();
            app.refresh_data(false)?;
        }
        KeyCode::Right | KeyCode::Char('l') => match app.active_view {
            ActiveView::Sleep => app.sleep_focus_wakeups = true,
            ActiveView::Autopilot => app.autopilot_focus_logs = true,
            ActiveView::Apps | ActiveView::Health => {
                app.window = app.window.next();
                app.refresh_data(false)?;
            }
        },
        KeyCode::Left | KeyCode::Char('h') => match app.active_view {
            ActiveView::Sleep => app.sleep_focus_wakeups = false,
            ActiveView::Autopilot => app.autopilot_focus_logs = false,
            ActiveView::Apps | ActiveView::Health => {
                app.window = app.window.prev();
                app.refresh_data(false)?;
            }
        },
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
        KeyCode::Char('s') if app.active_view == ActiveView::Apps => {
            app.sort_by = app.sort_by.next();
            app.apply_filter_and_sort();
        }
        KeyCode::Char('f') if app.active_view == ActiveView::Apps => {
            app.filter = app.filter.next();
            app.apply_filter_and_sort();
        }
        KeyCode::Char('c') if app.active_view == ActiveView::Apps => {
            let currently_shown = should_show_charts(app, term_rect);
            app.charts_mode = app.charts_mode.toggle(currently_shown);
        }
        KeyCode::Enter if app.active_view == ActiveView::Apps => {
            if !should_show_details_panel(app, term_rect) {
                app.details_modal_open = !app.details_modal_open;
            }
        }
        KeyCode::Char('d') if app.active_view == ActiveView::Apps => {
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
                    "⏳ Optimization is already running in background...".to_string(),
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
        KeyCode::Char('i') => match install_systemd_service(5) {
            Ok(msg) => {
                let first_line = msg.lines().next().unwrap_or("Service installed").to_string();
                app.status_message = Some((first_line, Instant::now()));
                app.service_installed = is_service_file_installed();
            }
            Err(e) => {
                app.status_message = Some((format!("Service error: {e}"), Instant::now()));
            }
        },
        _ => {}
    }

    Ok(false)
}

pub(super) fn handle_mouse_event(
    app: &mut AppUi,
    mouse: MouseEvent,
    term_rect: Rect,
) -> Result<()> {
    if matches!(
        mouse.kind,
        MouseEventKind::Moved | MouseEventKind::Drag(_) | MouseEventKind::Up(_)
    ) {
        return Ok(());
    }
    let col = mouse.column;
    let row = mouse.row;
    let in_rect = |r: Rect| point_in_rect(r, col, row);

    // 1. Confirm Stop modal (highest z-order)
    if let Some(target_app) = app.confirm_stop_app.clone() {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if in_rect(app.confirm_yes_area) {
                    start_stop_app(app, target_app);
                } else if in_rect(app.confirm_no_area) || !in_rect(app.modal_area) {
                    app.confirm_stop_app = None;
                    app.status_message = Some((
                        format!("Cancelled stopping {target_app}"),
                        Instant::now(),
                    ));
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                app.confirm_stop_app = None;
                app.status_message = Some((
                    format!("Cancelled stopping {target_app}"),
                    Instant::now(),
                ));
            }
            _ => {}
        }
        return Ok(());
    }

    // 2. Autopilot Rules modal
    if let Some(sel_idx) = app.autopilot_modal {
        match mouse.kind {
            MouseEventKind::ScrollDown => {
                app.autopilot_modal = Some((sel_idx + 1).min(9));
            }
            MouseEventKind::ScrollUp => {
                app.autopilot_modal = Some(sel_idx.saturating_sub(1));
            }
            MouseEventKind::Down(MouseButton::Right) => {
                app.autopilot_modal = None;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if !in_rect(app.modal_area) {
                    app.autopilot_modal = None;
                } else if in_rect(app.modal_list_area) {
                    let offset = app.autopilot_modal_list_state.offset();
                    if let Some(clicked) =
                        plain_list_item_at_y(app.modal_list_area, offset, row, 10)
                    {
                        app.autopilot_modal = Some(clicked);
                        adjust_autopilot_rule(app, clicked, true);
                    }
                }
            }
            _ => {}
        }
        return Ok(());
    }

    // 3. Optimizer modal
    if app.optimizer_modal.is_some() {
        let mut run_chosen: Option<Vec<OptimizationTarget>> = None;
        let mut close_modal = false;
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
                    close_modal = true;
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    if !in_rect(app.modal_area) || in_rect(app.optimizer_cancel_area) {
                        close_modal = true;
                    } else if in_rect(app.optimizer_run_area) {
                        run_chosen = Some(targets.clone());
                    } else if in_rect(app.modal_list_area) {
                        let offset = app.optimizer_list_state.offset();
                        if let Some(clicked) =
                            plain_list_item_at_y(app.modal_list_area, offset, row, targets.len())
                        {
                            *sel_idx = clicked;
                            if let Some(t) = targets.get_mut(clicked) {
                                t.selected = !t.selected;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(chosen) = run_chosen {
            start_optimizer(app, chosen);
        } else if close_modal {
            app.optimizer_modal = None;
        }
        return Ok(());
    }

    // 4. App Details modal
    if app.details_modal_open {
        match mouse.kind {
            MouseEventKind::ScrollDown => app.move_selection(1),
            MouseEventKind::ScrollUp => app.move_selection(-1),
            MouseEventKind::Down(MouseButton::Right) => {
                app.details_modal_open = false;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if !in_rect(app.modal_area) {
                    app.details_modal_open = false;
                } else if let Some(&(_, action)) =
                    app.details_action_rects.iter().find(|(r, _)| in_rect(*r))
                {
                    app.handle_selected_app_action(action)?;
                }
            }
            _ => {}
        }
        return Ok(());
    }

    // 5. Global clickable View Switcher Bar (works on all views)
    if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
        if let Some(&(_, view)) = app.view_tab_rects.iter().find(|(r, _)| in_rect(*r)) {
            if app.active_view != view {
                app.set_view(view);
            }
            return Ok(());
        }
    }

    // 6. Active-view interactions
    match app.active_view {
        ActiveView::Apps => match mouse.kind {
            MouseEventKind::ScrollDown => app.move_selection(1),
            MouseEventKind::ScrollUp => app.move_selection(-1),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(&(_, win)) = app.time_tab_rects.iter().find(|(r, _)| in_rect(*r)) {
                    app.window = win;
                    app.refresh_data(false)?;
                } else if in_rect(app.filter_area) {
                    app.filter = app.filter.next();
                    app.apply_filter_and_sort();
                } else if in_rect(app.table_area) {
                    if let Some(clicked) = table_row_at_y(
                        app.table_area,
                        app.table_state.offset(),
                        row,
                        app.apps.len(),
                    ) {
                        app.table_state.select(Some(clicked));
                        app.update_selected_app_buckets();
                    }
                } else if let Some(&(_, action)) =
                    app.details_action_rects.iter().find(|(r, _)| in_rect(*r))
                {
                    app.handle_selected_app_action(action)?;
                }
            }
            MouseEventKind::Down(MouseButton::Right) if in_rect(app.table_area) => {
                if let Some(clicked) = table_row_at_y(
                    app.table_area,
                    app.table_state.offset(),
                    row,
                    app.apps.len(),
                ) {
                    app.table_state.select(Some(clicked));
                    app.update_selected_app_buckets();
                    if term_rect.width < 120 {
                        app.details_modal_open = !app.details_modal_open;
                    } else {
                        let currently_shown = should_show_details_panel(app, term_rect);
                        app.details_mode = app.details_mode.toggle(currently_shown);
                    }
                }
            }
            _ => {}
        },
        ActiveView::Sleep => match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta = if matches!(mouse.kind, MouseEventKind::ScrollDown) {
                    1
                } else {
                    -1
                };
                if in_rect(app.wakeup_sources_area) {
                    app.sleep_focus_wakeups = true;
                    move_table_selection(
                        &mut app.wakeup_sources_state,
                        app.wakeup_sources.len(),
                        delta,
                    );
                } else if in_rect(app.sleep_sessions_area) {
                    app.sleep_focus_wakeups = false;
                    move_table_selection(
                        &mut app.sleep_sessions_state,
                        app.sleep_sessions.len(),
                        delta,
                    );
                } else {
                    app.move_active_view_selection(delta);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if in_rect(app.sleep_sessions_area) {
                    app.sleep_focus_wakeups = false;
                    if let Some(clicked) = table_row_at_y(
                        app.sleep_sessions_area,
                        app.sleep_sessions_state.offset(),
                        row,
                        app.sleep_sessions.len(),
                    ) {
                        app.sleep_sessions_state.select(Some(clicked));
                    }
                } else if in_rect(app.wakeup_sources_area) {
                    app.sleep_focus_wakeups = true;
                    if let Some(clicked) = table_row_at_y(
                        app.wakeup_sources_area,
                        app.wakeup_sources_state.offset(),
                        row,
                        app.wakeup_sources.len(),
                    ) {
                        app.wakeup_sources_state.select(Some(clicked));
                    }
                }
            }
            _ => {}
        },
        ActiveView::Health => match mouse.kind {
            MouseEventKind::ScrollDown => app.move_active_view_selection(1),
            MouseEventKind::ScrollUp => app.move_active_view_selection(-1),
            MouseEventKind::Down(MouseButton::Left) if in_rect(app.health_table_area) => {
                if let Some(clicked) = table_row_at_y(
                    app.health_table_area,
                    app.health_table_state.offset(),
                    row,
                    app.health_history.len(),
                ) {
                    app.health_table_state.select(Some(clicked));
                }
            }
            _ => {}
        },
        ActiveView::Autopilot => match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta = if matches!(mouse.kind, MouseEventKind::ScrollDown) {
                    1
                } else {
                    -1
                };
                if in_rect(app.autopilot_log_area) {
                    app.autopilot_focus_logs = true;
                    move_list_selection(
                        &mut app.autopilot_log_state,
                        app.autopilot_logs.len(),
                        delta,
                    );
                } else if in_rect(app.autopilot_table_area) {
                    app.autopilot_focus_logs = false;
                    move_table_selection(
                        &mut app.autopilot_table_state,
                        app.autopilot_explanations.len(),
                        delta,
                    );
                } else {
                    app.move_active_view_selection(delta);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if in_rect(app.autopilot_table_area) {
                    app.autopilot_focus_logs = false;
                    if let Some(clicked) = table_row_at_y(
                        app.autopilot_table_area,
                        app.autopilot_table_state.offset(),
                        row,
                        app.autopilot_explanations.len(),
                    ) {
                        app.autopilot_table_state.select(Some(clicked));
                    }
                } else if in_rect(app.autopilot_log_area) {
                    app.autopilot_focus_logs = true;
                    if let Some(clicked) = bordered_list_item_at_y(
                        app.autopilot_log_area,
                        app.autopilot_log_state.offset(),
                        row,
                        app.autopilot_logs.len(),
                    ) {
                        app.autopilot_log_state.select(Some(clicked));
                    }
                }
            }
            _ => {}
        },
    }

    Ok(())
}

