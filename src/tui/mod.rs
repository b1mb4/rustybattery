mod events;
mod modals;
mod render;
mod state;
mod views;

pub use events::run_tui;
pub use state::*;

#[cfg(test)]
mod tests {
    use super::events::{
        handle_key_event, handle_mouse_event, ENABLE_CLICK_SCROLL_MOUSE_SEQ,
    };
    use super::render::{build_watt_chart_points, draw_ui};
    use super::*;
    use crate::apps::{AppEnergyTracker, Confidence};
    use crate::autopilot::{AppAutopilotExplanation, AutopilotConfig, SmartAutopilot};
    use crate::battery::{BatterySnapshot, BatteryStatus, HardwareTelemetry};
    use crate::db::{
        AppSummaryRow, BatteryHealthPoint, BatteryHistoryPoint, Database, PeriodDrainStats,
        SleepSession,
    };
    use crate::optimize::{OptimizationTarget, TargetKind};
    use crate::report::{set_temp_charge_limit_meta, WakeupSourceEntry};
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{
        backend::TestBackend,
        layout::Rect,
        widgets::{ListState, TableState},
        Terminal,
    };
    use std::collections::{HashMap, HashSet};

    fn sample_battery() -> BatterySnapshot {
        BatterySnapshot {
            timestamp: 1_760_000_000,
            device_name: "BAT0".to_string(),
            manufacturer: "ASUS".to_string(),
            model_name: "TestBat".to_string(),
            technology: "Li-ion".to_string(),
            capacity_pct: 78.0,
            capacity_int: 78,
            status: BatteryStatus::Discharging,
            power_w: 11.4,
            energy_now_wh: 47.0,
            energy_full_wh: 60.5,
            energy_design_wh: 67.3,
            health_pct: 89.9,
            voltage_v: 12.1,
            cycle_count: 140,
            ac_online: false,
            time_remaining_mins: Some(247),
            screen_on: true,
            boot_id: "test-boot".to_string(),
            suspended_total_secs: 0.0,
            charge_limit_pct: Some(80),
            hardware: HardwareTelemetry::default(),
        }
    }

    fn make_app_row(
        name: &str,
        category: &str,
        battery_pct: f64,
        live_power_w: f64,
        live_cpu_pct: f64,
        is_focused: bool,
        is_frozen: bool,
    ) -> AppSummaryRow {
        AppSummaryRow {
            app_name: name.to_string(),
            category: category.to_string(),
            unit_hint: format!("{name}.scope"),
            battery_pct,
            focused_battery_pct: if is_focused { battery_pct } else { 0.0 },
            focused_secs: if is_focused { 600.0 } else { 0.0 },
            share_of_drain_pct: battery_pct * 2.0,
            energy_wh: battery_pct * 0.6,
            cpu_secs: 120.0,
            active_secs: 600.0,
            peak_power_w: live_power_w.max(2.0),
            live_power_w,
            live_cpu_pct,
            live_gpu_pct: 0.0,
            io_mb_per_s: 0.0,
            memory_mb: 320.0,
            pids_count: 8,
            is_frozen,
            is_focused,
            confidence: Confidence::MeasuredTotalModelledSplit,
        }
    }

    fn make_test_ui() -> AppUi {
        let db = Database::open_in_memory().expect("in-memory sqlite db");
        let apps = vec![
            make_app_row("Firefox", "Browser", 14.2, 4.8, 35.0, false, false),
            make_app_row("Code", "Development", 9.5, 2.2, 12.0, true, false),
            make_app_row("Spotify", "Audio & Media", 4.1, 0.8, 4.0, false, false),
            make_app_row("systemd", "System", 2.0, 5.2, 45.0, false, false),
            make_app_row("FrozenApp", "Productivity", 1.5, 5.0, 40.0, false, true),
        ];
        let mut table_state = TableState::default();
        table_state.select(Some(0));

        AppUi {
            db,
            tracker: AppEnergyTracker::new(),
            autopilot: SmartAutopilot::new(),
            battery: sample_battery(),
            history: Vec::new(),
            raw_apps: apps.clone(),
            apps,
            spiking_apps: HashSet::new(),
            spike_streak: HashMap::new(),
            live_deltas: Vec::new(),
            selected_app_buckets: Vec::new(),
            selected_app_procs: Vec::new(),
            selected_app_freeze_status: None,
            active_view: ActiveView::Apps,
            sleep_sessions: (0..6)
                .map(|i| SleepSession {
                    start_ts: 1_760_000_000 + i * 7200,
                    end_ts: 1_760_003_600 + i * 7200,
                    start_pct: 80.0,
                    end_pct: 79.0,
                    start_wh: 48.0,
                    end_wh: 47.4,
                    on_battery: true,
                })
                .collect(),
            wakeup_sources: (0..6)
                .map(|i| WakeupSourceEntry {
                    name: format!("wakeup-{i}"),
                    active_count: 1,
                    event_count: 10 + i as u64,
                    wakeup_count: 2,
                    total_time_ms: 1500 * (i as u64 + 1),
                })
                .collect(),
            s2idle_status: None,
            health_history: (0..6)
                .map(|i| BatteryHealthPoint {
                    day_ts: 1_760_000_000 + i * 86_400,
                    energy_full_wh: 60.5 - (i as f64) * 0.05,
                    energy_design_wh: 67.3,
                    health_pct: 89.9 - (i as f64) * 0.1,
                    cycle_count: 140 + i as u32,
                })
                .collect(),
            wear_projection: None,
            temp_charge_limit: None,
            autopilot_explanations: (0..5)
                .map(|i| AppAutopilotExplanation {
                    app_name: format!("BgApp-{i}"),
                    category: "Browser".to_string(),
                    live_power_w: 1.2 + i as f64 * 0.2,
                    live_cpu_pct: 5.0 + i as f64,
                    is_focused: false,
                    is_frozen: false,
                    status: "Eligible for freeze".to_string(),
                })
                .collect(),
            window: TimeWindow::SinceCharge,
            sort_by: SortColumn::BatteryPct,
            filter: CategoryFilter::All,
            charts_mode: PanelVisibility::Auto,
            details_mode: PanelVisibility::Auto,
            details_modal_open: false,
            search_query: String::new(),
            search_active: false,
            view_bar_area: Rect::default(),
            view_tab_rects: Vec::new(),
            tabs_area: Rect::default(),
            time_tab_rects: Vec::new(),
            filter_area: Rect::default(),
            table_area: Rect::default(),
            table_state,
            sleep_sessions_area: Rect::default(),
            wakeup_sources_area: Rect::default(),
            sleep_sessions_state: TableState::default(),
            wakeup_sources_state: TableState::default(),
            sleep_focus_wakeups: false,
            health_table_area: Rect::default(),
            health_table_state: TableState::default(),
            autopilot_table_area: Rect::default(),
            autopilot_log_area: Rect::default(),
            autopilot_table_state: TableState::default(),
            autopilot_log_state: ListState::default(),
            autopilot_focus_logs: false,
            modal_area: Rect::default(),
            modal_list_area: Rect::default(),
            optimizer_list_state: ListState::default(),
            optimizer_run_area: Rect::default(),
            optimizer_cancel_area: Rect::default(),
            autopilot_modal_list_state: ListState::default(),
            confirm_yes_area: Rect::default(),
            confirm_no_area: Rect::default(),
            details_action_rects: Vec::new(),
            daemon_running: false,
            service_installed: false,
            autopilot_enabled: true,
            autopilot_config: AutopilotConfig::default(),
            autopilot_logs: (0..5).map(|i| format!("12:0{i} Froze BgApp-{i}")).collect(),
            drain_stats: PeriodDrainStats::default(),
            status_message: None,
            since_ts: 0,
            last_full_charge_ts: 1_759_900_000,
            optimizer_modal: None,
            autopilot_modal: None,
            confirm_stop_app: None,
            pending_optimization: None,
            pending_stop: None,
        }
    }

    fn render_frame(app: &mut AppUi, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal.draw(|f| draw_ui(f, app)).expect("draw ui");
        let buf = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..height {
            for x in 0..width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    fn mouse_ev(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn mouse_capture_sequence_enables_click_scroll_without_resetting_mode() {
        let seq = std::str::from_utf8(ENABLE_CLICK_SCROLL_MOUSE_SEQ).expect("valid utf8");
        assert!(seq.contains("\x1b[?1000h"), "must enable normal click/scroll mode");
        assert!(seq.contains("\x1b[?1006h"), "must enable SGR extended coordinates");
        assert!(!seq.contains("\x1b[?1003l"), "must not disable ?1003l after ?1000h");
        assert!(!seq.contains("\x1b[?1002l"), "must not disable ?1002l after ?1000h");
    }

    #[test]
    fn category_filter_matches_expected_groups() {
        assert!(CategoryFilter::All.matches("Browser"));
        assert!(CategoryFilter::All.matches("System"));
        assert!(CategoryFilter::UserAppsOnly.matches("Browser"));
        assert!(CategoryFilter::UserAppsOnly.matches("Development"));
        assert!(!CategoryFilter::UserAppsOnly.matches("System"));
        assert!(CategoryFilter::SystemAndDesktop.matches("System"));
        assert!(CategoryFilter::SystemAndDesktop.matches("Desktop UI"));
        assert!(!CategoryFilter::SystemAndDesktop.matches("Browser"));
    }

    #[test]
    fn watt_chart_drops_to_actual_sleep_power_across_sleep_gaps() {
        let history = vec![
            BatteryHistoryPoint {
                timestamp: 1_700_000_000,
                capacity_pct: 96.5,
                status: "Discharging".to_string(),
                power_w: 8.5,
            },
            BatteryHistoryPoint {
                timestamp: 1_700_000_060,
                capacity_pct: 96.4,
                status: "Discharging".to_string(),
                power_w: 8.1,
            },
            // 11.4 hours later after overnight sleep (-14.2% on 60.7 Wh ≈ 0.76 W)
            BatteryHistoryPoint {
                timestamp: 1_700_041_100,
                capacity_pct: 82.2,
                status: "Discharging".to_string(),
                power_w: 10.2,
            },
        ];
        let pts = build_watt_chart_points(&history, 60.7);
        assert_eq!(pts.len(), 5);
        assert!((pts[1].1 - 8.1).abs() < 1e-6);
        assert!(
            pts[2].1 > 0.5 && pts[2].1 < 1.0,
            "sleep draw should be ~0.76 W, got {}",
            pts[2].1
        );
        assert!((pts[2].1 - pts[3].1).abs() < 1e-6);
        assert!((pts[4].1 - 10.2).abs() < 1e-6);
    }

    #[test]
    fn active_view_cycles_all_four_views() {
        let v = ActiveView::Apps;
        assert_eq!(v.next(), ActiveView::Sleep);
        assert_eq!(v.next().next(), ActiveView::Health);
        assert_eq!(v.next().next().next(), ActiveView::Autopilot);
        assert_eq!(v.next().next().next().next(), ActiveView::Apps);
        assert_eq!(ActiveView::all().len(), 4);
    }

    #[test]
    fn mouse_click_view_bar_switches_across_all_views() {
        let mut app = make_test_ui();
        let term = Rect::new(0, 0, 140, 40);
        render_frame(&mut app, term.width, term.height);
        assert_eq!(app.view_tab_rects.len(), 4);

        for target in [
            ActiveView::Sleep,
            ActiveView::Health,
            ActiveView::Autopilot,
            ActiveView::Apps,
        ] {
            let rect = app
                .view_tab_rects
                .iter()
                .find(|(_, v)| *v == target)
                .map(|(r, _)| *r)
                .expect("view tab rect exists");
            handle_mouse_event(
                &mut app,
                mouse_ev(MouseEventKind::Down(MouseButton::Left), rect.x + 1, rect.y),
                term,
            )
            .unwrap();
            assert_eq!(app.active_view, target);
            render_frame(&mut app, term.width, term.height);
        }
    }

    #[test]
    fn mouse_click_time_tabs_and_filter_badge_work() {
        let mut app = make_test_ui();
        let term = Rect::new(0, 0, 130, 36);
        render_frame(&mut app, term.width, term.height);
        assert_eq!(app.time_tab_rects.len(), 4);

        let tab_24h = app
            .time_tab_rects
            .iter()
            .find(|(_, w)| *w == TimeWindow::Last24Hours)
            .map(|(r, _)| *r)
            .expect("24h tab rect");
        handle_mouse_event(
            &mut app,
            mouse_ev(MouseEventKind::Down(MouseButton::Left), tab_24h.x + 1, tab_24h.y + 1),
            term,
        )
        .unwrap();
        assert_eq!(app.window, TimeWindow::Last24Hours);

        // Re-render and click the Category Filter badge
        render_frame(&mut app, term.width, term.height);
        assert_eq!(app.filter, CategoryFilter::All);
        let filter_rect = app.filter_area;
        handle_mouse_event(
            &mut app,
            mouse_ev(
                MouseEventKind::Down(MouseButton::Left),
                filter_rect.x + 2,
                filter_rect.y + 1,
            ),
            term,
        )
        .unwrap();
        assert_eq!(app.filter, CategoryFilter::UserAppsOnly);
    }

    #[test]
    fn mouse_table_row_click_scroll_and_right_click_details_toggle() {
        let mut app = make_test_ui();
        let narrow = Rect::new(0, 0, 100, 32);
        render_frame(&mut app, narrow.width, narrow.height);
        assert_eq!(app.table_state.selected(), Some(0));

        // Left-click row index 2 (table_area.y + 2 is row 0, so + 4 is row 2)
        let table_rect = app.table_area;
        handle_mouse_event(
            &mut app,
            mouse_ev(
                MouseEventKind::Down(MouseButton::Left),
                table_rect.x + 5,
                table_rect.y + 4,
            ),
            narrow,
        )
        .unwrap();
        assert_eq!(app.table_state.selected(), Some(2));

        // Scroll down & up
        handle_mouse_event(&mut app, mouse_ev(MouseEventKind::ScrollDown, 10, 10), narrow).unwrap();
        assert_eq!(app.table_state.selected(), Some(3));
        handle_mouse_event(&mut app, mouse_ev(MouseEventKind::ScrollUp, 10, 10), narrow).unwrap();
        assert_eq!(app.table_state.selected(), Some(2));

        // Right-click row 1 opens details modal on narrow terminal
        handle_mouse_event(
            &mut app,
            mouse_ev(
                MouseEventKind::Down(MouseButton::Right),
                table_rect.x + 5,
                table_rect.y + 3,
            ),
            narrow,
        )
        .unwrap();
        assert_eq!(app.table_state.selected(), Some(1));
        assert!(app.details_modal_open);

        // Render modal, then left-click outside modal to close
        render_frame(&mut app, narrow.width, narrow.height);
        handle_mouse_event(
            &mut app,
            mouse_ev(MouseEventKind::Down(MouseButton::Left), 0, 0),
            narrow,
        )
        .unwrap();
        assert!(!app.details_modal_open);
    }

    #[test]
    fn modal_mouse_interactions_scroll_toggle_and_close() {
        let mut app = make_test_ui();
        let term = Rect::new(0, 0, 120, 36);

        // 1. Optimizer modal: click item toggles checkbox, scroll moves selection, click outside closes
        app.optimizer_modal = Some((
            vec![
                OptimizationTarget {
                    id: "t1".to_string(),
                    display_name: "Docker".to_string(),
                    reason: "Idle daemon".to_string(),
                    kind: TargetKind::UserUnit,
                    unit_names: Vec::new(),
                    cgroup_paths: Vec::new(),
                    memory_mb: 120.0,
                    pids_count: 3,
                    estimated_watts: 1.5,
                    selected: false,
                },
                OptimizationTarget {
                    id: "t2".to_string(),
                    display_name: "Bluetooth".to_string(),
                    reason: "Unused radio".to_string(),
                    kind: TargetKind::BluetoothRadio,
                    unit_names: Vec::new(),
                    cgroup_paths: Vec::new(),
                    memory_mb: 0.0,
                    pids_count: 0,
                    estimated_watts: 0.6,
                    selected: true,
                },
            ],
            0,
        ));
        render_frame(&mut app, term.width, term.height);

        // Click second target row (index 1) -> selects index 1 and toggles selected from true to false
        let list_area = app.modal_list_area;
        handle_mouse_event(
            &mut app,
            mouse_ev(MouseEventKind::Down(MouseButton::Left), list_area.x + 3, list_area.y + 1),
            term,
        )
        .unwrap();
        let (targets, sel) = app.optimizer_modal.as_ref().expect("modal still open");
        assert_eq!(*sel, 1);
        assert!(!targets[1].selected);

        // Scroll up moves selection back to 0
        handle_mouse_event(&mut app, mouse_ev(MouseEventKind::ScrollUp, list_area.x + 3, list_area.y), term)
            .unwrap();
        assert_eq!(app.optimizer_modal.as_ref().unwrap().1, 0);

        // Right-click closes optimizer modal
        handle_mouse_event(
            &mut app,
            mouse_ev(MouseEventKind::Down(MouseButton::Right), list_area.x + 3, list_area.y),
            term,
        )
        .unwrap();
        assert!(app.optimizer_modal.is_none());

        // 2. Autopilot modal: scroll down moves rule cursor, click outside closes
        app.autopilot_modal = Some(0);
        render_frame(&mut app, term.width, term.height);
        handle_mouse_event(&mut app, mouse_ev(MouseEventKind::ScrollDown, 20, 15), term).unwrap();
        assert_eq!(app.autopilot_modal, Some(1));
        handle_mouse_event(&mut app, mouse_ev(MouseEventKind::Down(MouseButton::Left), 0, 0), term)
            .unwrap();
        assert!(app.autopilot_modal.is_none());

        // 3. Confirm stop modal: click cancel closes and blocks background table clicks
        app.confirm_stop_app = Some("Firefox".to_string());
        render_frame(&mut app, term.width, term.height);
        let cancel = app.confirm_no_area;
        handle_mouse_event(
            &mut app,
            mouse_ev(MouseEventKind::Down(MouseButton::Left), cancel.x + 1, cancel.y),
            term,
        )
        .unwrap();
        assert!(app.confirm_stop_app.is_none());
    }

    #[test]
    fn subviews_support_keyboard_and_mouse_scrolling_and_selection() {
        let mut app = make_test_ui();
        let term = Rect::new(0, 0, 140, 36);

        // F2 Sleep view: sessions + wakeups scrolling and click selection
        app.active_view = ActiveView::Sleep;
        app.sleep_sessions_state.select(Some(0));
        app.wakeup_sources_state.select(Some(0));
        render_frame(&mut app, term.width, term.height);
        assert_eq!(app.table_area, Rect::default(), "stale Apps rect must be cleared");

        handle_key_event(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), term).unwrap();
        assert_eq!(app.sleep_sessions_state.selected(), Some(1));

        // Scroll over wakeups pane focuses wakeups and scrolls it
        let wk = app.wakeup_sources_area;
        handle_mouse_event(&mut app, mouse_ev(MouseEventKind::ScrollDown, wk.x + 2, wk.y + 2), term)
            .unwrap();
        assert!(app.sleep_focus_wakeups);
        assert_eq!(app.wakeup_sources_state.selected(), Some(1));

        // Left-click row 3 in wakeups table
        handle_mouse_event(
            &mut app,
            mouse_ev(MouseEventKind::Down(MouseButton::Left), wk.x + 2, wk.y + 5),
            term,
        )
        .unwrap();
        assert_eq!(app.wakeup_sources_state.selected(), Some(3));

        // F3 Health view: scroll & click in daily health table
        app.active_view = ActiveView::Health;
        app.health_table_state.select(Some(0));
        render_frame(&mut app, term.width, term.height);
        handle_mouse_event(&mut app, mouse_ev(MouseEventKind::ScrollDown, 80, 15), term).unwrap();
        assert_eq!(app.health_table_state.selected(), Some(1));
        let ht = app.health_table_area;
        handle_mouse_event(
            &mut app,
            mouse_ev(MouseEventKind::Down(MouseButton::Left), ht.x + 2, ht.y + 4),
            term,
        )
        .unwrap();
        assert_eq!(app.health_table_state.selected(), Some(2));

        // F4 Autopilot view: click row 2, scroll logs, and press 'x' targets selected autopilot app
        app.active_view = ActiveView::Autopilot;
        app.autopilot_table_state.select(Some(0));
        app.autopilot_log_state.select(Some(0));
        render_frame(&mut app, term.width, term.height);
        let ap = app.autopilot_table_area;
        handle_mouse_event(
            &mut app,
            mouse_ev(MouseEventKind::Down(MouseButton::Left), ap.x + 2, ap.y + 4),
            term,
        )
        .unwrap();
        assert_eq!(app.autopilot_table_state.selected(), Some(2));

        let lg = app.autopilot_log_area;
        handle_mouse_event(&mut app, mouse_ev(MouseEventKind::ScrollDown, lg.x + 2, lg.y + 2), term)
            .unwrap();
        assert!(app.autopilot_focus_logs);
        assert_eq!(app.autopilot_log_state.selected(), Some(1));

        handle_key_event(&mut app, KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), term)
            .unwrap();
        assert_eq!(app.confirm_stop_app.as_deref(), Some("BgApp-2"));
    }

    #[test]
    fn spike_badge_enforces_two_tick_hysteresis_excludes_whitelisted_and_renders() {
        let mut app = make_test_ui();

        // Tick 1: single transient blip must NOT flash 🔥 Spike yet
        app.refresh_spiking_apps(true);
        assert_eq!(app.spike_streak.get("Firefox").copied(), Some(1));
        assert!(!app.is_app_spiking(&app.apps[0]));

        // Non-live refresh (e.g. switching time tabs) must NOT advance streak
        app.refresh_spiking_apps(false);
        assert_eq!(app.spike_streak.get("Firefox").copied(), Some(1));
        assert!(!app.is_app_spiking(&app.apps[0]));

        // Tick 2: sustained 2-tick spike activates 🔥 Spike for Firefox only
        app.refresh_spiking_apps(true);
        assert_eq!(app.spike_streak.get("Firefox").copied(), Some(2));
        assert!(app.is_app_spiking(&app.apps[0]));
        // Code (focused), Spotify (low power), systemd (System), FrozenApp (frozen) -> NOT spiking
        assert!(!app.is_app_spiking(&app.apps[1]));
        assert!(!app.is_app_spiking(&app.apps[2]));
        assert!(!app.is_app_spiking(&app.apps[3]));
        assert!(!app.is_app_spiking(&app.apps[4]));

        // Verify baseline-aware helper directly
        assert!(is_app_row_spiking(&app.apps[0], Some(1.0)));
        assert!(!is_app_row_spiking(&app.apps[0], Some(3.0)));

        // Render wide frame (both App Table and App Inspector visible) with Firefox selected
        app.table_state.select(Some(0));
        let rendered = render_frame(&mut app, 140, 36);
        assert!(rendered.contains("🔥"), "rendered UI should include fire spike badge");
        assert!(rendered.contains("Spike"), "rendered UI should include Spike label");

        // Whitelisting Firefox immediately suppresses the spike badge and clears its streak
        app.autopilot_config.whitelist.push("Firefox".to_string());
        assert!(!app.is_app_spiking(&app.apps[0]));
        app.refresh_spiking_apps(true);
        assert!(!app.spike_streak.contains_key("Firefox"));
        assert!(!app.spiking_apps.contains("Firefox"));
    }

    #[test]
    fn health_view_displays_active_temp_charge_limit_topup() {
        let mut app = make_test_ui();
        app.battery.charge_limit_pct = Some(100);
        set_temp_charge_limit_meta(&app.db, 100, 80).expect("set temp charge limit meta");

        app.set_view(ActiveView::Health);
        let active = app
            .temp_charge_limit
            .as_ref()
            .expect("Health view refresh should load active temp top-up");
        assert_eq!(active.temp_target_pct, 100);
        assert_eq!(active.restore_pct, 80);

        let rendered = render_frame(&mut app, 140, 36);
        assert!(
            rendered.contains("100% (temp top-up -> auto-restore to 80%)"),
            "Health view should display active temporary top-up state, got:\n{rendered}"
        );
    }
}
