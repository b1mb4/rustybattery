use crate::apps::{AppDeltaUsage, AppEnergyTracker, ChildProcessInfo};
use crate::autopilot::{
    explain_all_apps, get_autopilot_log, is_app_whitelisted, is_autopilot_enabled,
    last_config_error, load_autopilot_config, toggle_app_whitelist, AppAutopilotExplanation,
    AutopilotConfig, SmartAutopilot,
};
use crate::battery::{read_battery_snapshot, BatterySnapshot};
use crate::db::{
    AppSummaryRow, BatteryHealthPoint, BatteryHistoryPoint, Database, PeriodDrainStats,
    SleepSession,
};
use crate::optimize::{
    inspect_s2idle_status, set_app_frozen, OptimizationReport, OptimizationTarget, S2IdleStatus,
};
use crate::report::{
    compute_battery_wear_projection, get_active_temp_charge_limit, read_wakeup_sources,
    BatteryWearProjection, TempChargeLimitState, WakeupSourceEntry,
};
use crate::service::{is_daemon_active, is_service_file_installed};
use crate::statusbar::{is_runaway_background_spike, read_cached_status};
use anyhow::Result;
use ratatui::{
    layout::Rect,
    widgets::{ListState, TableState},
};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeWindow {
    SinceCharge,
    Last6Hours,
    Last24Hours,
    Last7Days,
}

impl TimeWindow {
    pub fn all() -> &'static [TimeWindow] {
        &[
            TimeWindow::SinceCharge,
            TimeWindow::Last6Hours,
            TimeWindow::Last24Hours,
            TimeWindow::Last7Days,
        ]
    }

    pub fn title(&self) -> &'static str {
        match self {
            TimeWindow::SinceCharge => "1: Since Full Charge",
            TimeWindow::Last6Hours => "2: Last 6 Hours",
            TimeWindow::Last24Hours => "3: Last 24 Hours",
            TimeWindow::Last7Days => "4: Last 7 Days",
        }
    }

    pub fn short_title(&self) -> &'static str {
        match self {
            TimeWindow::SinceCharge => "1:Charge",
            TimeWindow::Last6Hours => "2:6h",
            TimeWindow::Last24Hours => "3:24h",
            TimeWindow::Last7Days => "4:7d",
        }
    }

    pub fn next(&self) -> Self {
        match self {
            TimeWindow::SinceCharge => TimeWindow::Last6Hours,
            TimeWindow::Last6Hours => TimeWindow::Last24Hours,
            TimeWindow::Last24Hours => TimeWindow::Last7Days,
            TimeWindow::Last7Days => TimeWindow::SinceCharge,
        }
    }

    pub fn prev(&self) -> Self {
        match self {
            TimeWindow::SinceCharge => TimeWindow::Last7Days,
            TimeWindow::Last6Hours => TimeWindow::SinceCharge,
            TimeWindow::Last24Hours => TimeWindow::Last6Hours,
            TimeWindow::Last7Days => TimeWindow::Last24Hours,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    BatteryPct,
    FocusedPct,
    EnergyWh,
    LivePowerW,
    LiveCpuPct,
    MemoryMb,
}

impl SortColumn {
    pub fn next(&self) -> Self {
        match self {
            SortColumn::BatteryPct => SortColumn::FocusedPct,
            SortColumn::FocusedPct => SortColumn::EnergyWh,
            SortColumn::EnergyWh => SortColumn::LivePowerW,
            SortColumn::LivePowerW => SortColumn::LiveCpuPct,
            SortColumn::LiveCpuPct => SortColumn::MemoryMb,
            SortColumn::MemoryMb => SortColumn::BatteryPct,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            SortColumn::BatteryPct => "Battery %",
            SortColumn::FocusedPct => "Focused %",
            SortColumn::EnergyWh => "Energy (Wh)",
            SortColumn::LivePowerW => "Live Power (W)",
            SortColumn::LiveCpuPct => "Live CPU %",
            SortColumn::MemoryMb => "Memory (MB)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CategoryFilter {
    All,
    UserAppsOnly,
    SystemAndDesktop,
}

impl CategoryFilter {
    pub fn next(&self) -> Self {
        match self {
            CategoryFilter::All => CategoryFilter::UserAppsOnly,
            CategoryFilter::UserAppsOnly => CategoryFilter::SystemAndDesktop,
            CategoryFilter::SystemAndDesktop => CategoryFilter::All,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            CategoryFilter::All => "All Apps & Services",
            CategoryFilter::UserAppsOnly => "User Apps Only",
            CategoryFilter::SystemAndDesktop => "Desktop & System",
        }
    }

    pub fn short_label(&self) -> &'static str {
        match self {
            CategoryFilter::All => "All",
            CategoryFilter::UserAppsOnly => "User Apps",
            CategoryFilter::SystemAndDesktop => "System",
        }
    }

    pub fn matches(&self, category: &str) -> bool {
        match self {
            CategoryFilter::All => true,
            CategoryFilter::UserAppsOnly => matches!(
                category,
                "Browser"
                    | "Development"
                    | "Productivity"
                    | "Terminal"
                    | "Audio & Media"
                    | "Social & Chat"
                    | "Gaming"
                    | "App"
            ),
            CategoryFilter::SystemAndDesktop => {
                !CategoryFilter::UserAppsOnly.matches(category)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelVisibility {
    Auto,
    ForceShow,
    ForceHide,
}

impl PanelVisibility {
    pub fn toggle(&self, currently_visible: bool) -> Self {
        if currently_visible {
            PanelVisibility::ForceHide
        } else {
            PanelVisibility::ForceShow
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Apps,
    Sleep,
    Health,
    Autopilot,
}

impl ActiveView {
    pub fn all() -> &'static [ActiveView] {
        &[
            ActiveView::Apps,
            ActiveView::Sleep,
            ActiveView::Health,
            ActiveView::Autopilot,
        ]
    }

    pub fn index(&self) -> usize {
        match self {
            ActiveView::Apps => 0,
            ActiveView::Sleep => 1,
            ActiveView::Health => 2,
            ActiveView::Autopilot => 3,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            ActiveView::Apps => "F1 Apps & Power",
            ActiveView::Sleep => "F2 Sleep & Wakeups",
            ActiveView::Health => "F3 Battery Health",
            ActiveView::Autopilot => "F4 Autopilot & Guards",
        }
    }

    pub fn short_label(&self) -> &'static str {
        match self {
            ActiveView::Apps => "F1 Apps",
            ActiveView::Sleep => "F2 Sleep",
            ActiveView::Health => "F3 Health",
            ActiveView::Autopilot => "F4 Autopilot",
        }
    }

    pub fn next(&self) -> Self {
        let all = Self::all();
        all[(self.index() + 1) % all.len()]
    }
}

/// Returns `true` when an unfocused, non-frozen, non-System app row is currently spiking
/// (matching the daemon's `is_runaway_background_spike` anomaly detector).
pub fn is_app_row_spiking(row: &AppSummaryRow, hist_avg_w: Option<f64>) -> bool {
    if row.is_focused || row.is_frozen || row.category == "System" {
        return false;
    }
    is_runaway_background_spike(
        row.live_power_w,
        row.live_cpu_pct,
        row.live_gpu_pct,
        hist_avg_w,
    )
}

pub(super) fn clamp_table_selection(state: &mut TableState, len: usize) {
    if len == 0 {
        state.select(None);
    } else {
        let idx = state.selected().unwrap_or(0).min(len - 1);
        state.select(Some(idx));
    }
}

pub(super) fn clamp_list_selection(state: &mut ListState, len: usize) {
    if len == 0 {
        state.select(None);
    } else {
        let idx = state.selected().unwrap_or(0).min(len - 1);
        state.select(Some(idx));
    }
}

pub(super) fn move_table_selection(state: &mut TableState, len: usize, delta: isize) {
    if len == 0 {
        state.select(None);
        return;
    }
    let current = state.selected().unwrap_or(0) as isize;
    let next = (current + delta).clamp(0, (len as isize) - 1) as usize;
    state.select(Some(next));
}

pub(super) fn move_list_selection(state: &mut ListState, len: usize, delta: isize) {
    if len == 0 {
        state.select(None);
        return;
    }
    let current = state.selected().unwrap_or(0) as isize;
    let next = (current + delta).clamp(0, (len as isize) - 1) as usize;
    state.select(Some(next));
}

pub struct AppUi {
    pub db: Database,
    pub tracker: AppEnergyTracker,
    pub autopilot: SmartAutopilot,
    pub battery: BatterySnapshot,
    pub history: Vec<BatteryHistoryPoint>,
    pub raw_apps: Vec<AppSummaryRow>,
    pub apps: Vec<AppSummaryRow>,
    pub spiking_apps: HashSet<String>,
    pub spike_streak: HashMap<String, u8>,
    pub live_deltas: Vec<AppDeltaUsage>,
    pub selected_app_buckets: Vec<(i64, f64, f64)>,
    pub selected_app_procs: Vec<ChildProcessInfo>,
    pub selected_app_freeze_status: Option<String>,
    pub active_view: ActiveView,
    pub sleep_sessions: Vec<SleepSession>,
    pub wakeup_sources: Vec<WakeupSourceEntry>,
    pub s2idle_status: Option<S2IdleStatus>,
    pub health_history: Vec<BatteryHealthPoint>,
    pub wear_projection: Option<BatteryWearProjection>,
    pub temp_charge_limit: Option<TempChargeLimitState>,
    pub autopilot_explanations: Vec<AppAutopilotExplanation>,
    pub window: TimeWindow,
    pub sort_by: SortColumn,
    pub filter: CategoryFilter,
    pub charts_mode: PanelVisibility,
    pub details_mode: PanelVisibility,
    pub details_modal_open: bool,
    pub search_query: String,
    pub search_active: bool,
    pub view_bar_area: Rect,
    pub view_tab_rects: Vec<(Rect, ActiveView)>,
    pub tabs_area: Rect,
    pub time_tab_rects: Vec<(Rect, TimeWindow)>,
    pub filter_area: Rect,
    pub table_area: Rect,
    pub table_state: TableState,
    pub sleep_sessions_area: Rect,
    pub wakeup_sources_area: Rect,
    pub sleep_sessions_state: TableState,
    pub wakeup_sources_state: TableState,
    pub sleep_focus_wakeups: bool,
    pub health_table_area: Rect,
    pub health_table_state: TableState,
    pub autopilot_table_area: Rect,
    pub autopilot_log_area: Rect,
    pub autopilot_table_state: TableState,
    pub autopilot_log_state: ListState,
    pub autopilot_focus_logs: bool,
    pub modal_area: Rect,
    pub modal_list_area: Rect,
    pub optimizer_list_state: ListState,
    pub optimizer_run_area: Rect,
    pub optimizer_cancel_area: Rect,
    pub autopilot_modal_list_state: ListState,
    pub confirm_yes_area: Rect,
    pub confirm_no_area: Rect,
    pub details_action_rects: Vec<(Rect, char)>,
    pub daemon_running: bool,
    pub service_installed: bool,
    pub autopilot_enabled: bool,
    pub autopilot_config: AutopilotConfig,
    pub autopilot_logs: Vec<String>,
    pub drain_stats: PeriodDrainStats,
    pub status_message: Option<(String, Instant)>,
    pub since_ts: i64,
    pub last_full_charge_ts: i64,
    pub optimizer_modal: Option<(Vec<OptimizationTarget>, usize)>,
    pub autopilot_modal: Option<usize>,
    pub confirm_stop_app: Option<String>,
    pub pending_optimization: Option<std::sync::mpsc::Receiver<OptimizationReport>>,
    pub pending_stop: Option<std::sync::mpsc::Receiver<std::result::Result<String, String>>>,
}

impl AppUi {
    pub fn new(db: Database) -> Result<Self> {
        let battery = read_battery_snapshot()?;
        let daemon_running = is_daemon_active(&db);
        if !daemon_running {
            db.ensure_initial_seed(&battery)?;
            db.record_battery_snapshot(&battery)?;
            let _ = crate::autopilot::thaw_persisted_frozen_apps(&db);
        }

        let autopilot_enabled = is_autopilot_enabled(&db);
        let autopilot_config = load_autopilot_config();
        let autopilot_logs = get_autopilot_log(&db);
        let last_full_charge_ts = db.get_last_full_charge_ts();
        let tracker = AppEnergyTracker::new();
        let mut ui = Self {
            db,
            tracker,
            autopilot: SmartAutopilot::new(),
            battery,
            history: Vec::new(),
            raw_apps: Vec::new(),
            apps: Vec::new(),
            spiking_apps: HashSet::new(),
            spike_streak: HashMap::new(),
            live_deltas: Vec::new(),
            selected_app_buckets: Vec::new(),
            selected_app_procs: Vec::new(),
            selected_app_freeze_status: None,
            active_view: ActiveView::Apps,
            sleep_sessions: Vec::new(),
            wakeup_sources: Vec::new(),
            s2idle_status: None,
            health_history: Vec::new(),
            wear_projection: None,
            temp_charge_limit: None,
            autopilot_explanations: Vec::new(),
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
            table_state: TableState::default(),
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
            daemon_running,
            service_installed: is_service_file_installed(),
            autopilot_enabled,
            autopilot_config,
            autopilot_logs,
            drain_stats: PeriodDrainStats::default(),
            status_message: None,
            since_ts: 0,
            last_full_charge_ts,
            optimizer_modal: None,
            autopilot_modal: None,
            confirm_stop_app: None,
            pending_optimization: None,
            pending_stop: None,
        };
        ui.table_state.select(Some(0));
        ui.refresh_data(false)?;
        Ok(ui)
    }

    /// Clears all frame-local hit-test rectangles before each render pass so clicks never
    /// match stale regions from a previous view or closed modal.
    pub fn reset_hit_areas(&mut self) {
        self.view_bar_area = Rect::default();
        self.view_tab_rects.clear();
        self.tabs_area = Rect::default();
        self.time_tab_rects.clear();
        self.filter_area = Rect::default();
        self.table_area = Rect::default();
        self.sleep_sessions_area = Rect::default();
        self.wakeup_sources_area = Rect::default();
        self.health_table_area = Rect::default();
        self.autopilot_table_area = Rect::default();
        self.autopilot_log_area = Rect::default();
        self.modal_area = Rect::default();
        self.modal_list_area = Rect::default();
        self.optimizer_run_area = Rect::default();
        self.optimizer_cancel_area = Rect::default();
        self.confirm_yes_area = Rect::default();
        self.confirm_no_area = Rect::default();
        self.details_action_rects.clear();
    }

    /// Updates the 2-tick spike hysteresis tracker and active `spiking_apps` set.
    /// Excludes focused, frozen, System, and whitelisted apps; requires 2 consecutive live
    /// ticks (`advance_streak == true`) above spike thresholds so single-tick blips do not flash.
    pub fn refresh_spiking_apps(&mut self, advance_streak: bool) {
        let since_7d = chrono::Utc::now().timestamp() - 7 * 86_400;
        let mut active_candidates = HashSet::new();
        for row in &self.raw_apps {
            if row.is_focused
                || row.is_frozen
                || row.category == "System"
                || is_app_whitelisted(&self.autopilot_config, &row.app_name)
            {
                continue;
            }
            if row.live_power_w >= 3.0 && (row.live_cpu_pct >= 25.0 || row.live_gpu_pct >= 40.0) {
                let hist_avg = self.db.get_app_avg_active_power_w(&row.app_name, since_7d);
                if is_app_row_spiking(row, hist_avg) {
                    active_candidates.insert(row.app_name.clone());
                }
            }
        }

        self.spike_streak
            .retain(|name, _| active_candidates.contains(name));
        if advance_streak {
            for name in active_candidates {
                let entry = self.spike_streak.entry(name).or_insert(0);
                *entry = entry.saturating_add(1);
            }
        }

        self.spiking_apps = self
            .spike_streak
            .iter()
            .filter(|(_, &count)| count >= 2)
            .map(|(name, _)| name.clone())
            .collect();
    }

    pub fn is_app_spiking(&self, row: &AppSummaryRow) -> bool {
        !row.is_focused
            && !row.is_frozen
            && row.category != "System"
            && !is_app_whitelisted(&self.autopilot_config, &row.app_name)
            && self.spiking_apps.contains(&row.app_name)
    }

    pub fn compute_since_ts(&self) -> i64 {
        let now = chrono::Utc::now().timestamp();
        match self.window {
            TimeWindow::SinceCharge => self.last_full_charge_ts,
            TimeWindow::Last6Hours => now - 6 * 3600,
            TimeWindow::Last24Hours => now - 24 * 3600,
            TimeWindow::Last7Days => now - 7 * 86400,
        }
    }

    pub fn refresh_data(&mut self, sample_live_tick: bool) -> Result<()> {
        if let Ok(snap) = read_battery_snapshot() {
            self.battery = snap;
        }

        self.daemon_running = is_daemon_active(&self.db);
        self.service_installed = is_service_file_installed();
        self.autopilot_enabled = is_autopilot_enabled(&self.db);
        self.autopilot_config = load_autopilot_config();
        if self
            .status_message
            .as_ref()
            .is_some_and(|(_, ts)| ts.elapsed() >= Duration::from_secs(6))
        {
            self.status_message = None;
        }
        if let Some(cfg_err) = last_config_error().filter(|_| self.status_message.is_none()) {
            self.status_message = Some((
                format!("⚠ config.toml error (safe mode): {cfg_err}"),
                Instant::now(),
            ));
        }
        if let Some(rules_err) =
            crate::apps::last_apps_rules_error().filter(|_| self.status_message.is_none())
        {
            self.status_message = Some((
                format!("⚠ apps.toml error (using last good rules): {rules_err}"),
                Instant::now(),
            ));
        }

        if sample_live_tick {
            if self.daemon_running {
                if let Some((_cached_bat, cached_deltas)) = read_cached_status(25) {
                    self.live_deltas = cached_deltas;
                } else {
                    let (deltas, _) = self.tracker.sample_delta(
                        self.battery.power_w,
                        self.battery.energy_full_wh,
                        self.battery.status.is_discharging(),
                    );
                    self.live_deltas = deltas;
                }
            } else {
                let (deltas, _) = self.tracker.sample_delta(
                    self.battery.power_w,
                    self.battery.energy_full_wh,
                    self.battery.status.is_discharging(),
                );
                let _ = self.db.record_battery_snapshot(&self.battery);
                let _ = self.db.record_app_deltas(&deltas);
                self.autopilot.evaluate(&self.db, &self.battery, &deltas);
                self.live_deltas = deltas;
            }
        }

        self.last_full_charge_ts = self.db.get_last_full_charge_ts();
        self.since_ts = self.compute_since_ts();
        self.history = self.db.get_battery_history(self.since_ts).unwrap_or_default();
        self.drain_stats = self.db.get_period_drain_stats(self.since_ts).unwrap_or_default();
        self.autopilot_logs = get_autopilot_log(&self.db);

        self.raw_apps = self
            .db
            .get_app_breakdown(self.since_ts, &self.live_deltas)
            .unwrap_or_default();
        self.refresh_spiking_apps(sample_live_tick);
        self.apply_filter_and_sort();
        self.refresh_active_view_data();
        Ok(())
    }

    pub fn set_view(&mut self, view: ActiveView) {
        self.active_view = view;
        self.refresh_active_view_data();
    }

    pub fn cycle_view(&mut self) {
        self.set_view(self.active_view.next());
    }

    pub fn refresh_active_view_data(&mut self) {
        match self.active_view {
            ActiveView::Apps => {}
            ActiveView::Sleep => {
                self.sleep_sessions = self.db.get_sleep_sessions(30);
                self.wakeup_sources = read_wakeup_sources()
                    .map(|(_, entries)| entries)
                    .unwrap_or_default();
                self.s2idle_status = Some(inspect_s2idle_status());
                clamp_table_selection(&mut self.sleep_sessions_state, self.sleep_sessions.len());
                clamp_table_selection(&mut self.wakeup_sources_state, self.wakeup_sources.len());
            }
            ActiveView::Health => {
                self.health_history = self.db.get_health_history(90);
                self.wear_projection = compute_battery_wear_projection(&self.health_history);
                self.temp_charge_limit = get_active_temp_charge_limit(&self.db);
                clamp_table_selection(&mut self.health_table_state, self.health_history.len());
            }
            ActiveView::Autopilot => {
                self.autopilot_explanations =
                    explain_all_apps(&self.autopilot_config, &self.live_deltas)
                        .into_iter()
                        .filter(|r| {
                            r.is_frozen
                                || r.live_power_w >= 0.05
                                || r.live_cpu_pct >= 0.1
                                || !matches!(
                                    r.category.as_str(),
                                    "System" | "Background" | "Desktop UI"
                                )
                        })
                        .collect();
                self.autopilot_logs = get_autopilot_log(&self.db);
                clamp_table_selection(
                    &mut self.autopilot_table_state,
                    self.autopilot_explanations.len(),
                );
                clamp_list_selection(&mut self.autopilot_log_state, self.autopilot_logs.len());
            }
        }
    }

    /// Re-filters and re-sorts `self.raw_apps` in memory without querying SQLite or sysfs.
    pub fn apply_filter_and_sort(&mut self) {
        let mut all_apps: Vec<AppSummaryRow> = self
            .raw_apps
            .iter()
            .filter(|r| {
                self.filter.matches(&r.category)
                    && (r.battery_pct >= 0.005 || r.live_cpu_pct >= 0.1 || r.memory_mb >= 15.0)
            })
            .cloned()
            .collect();

        // Recompute share_of_drain_pct within category-filtered view (before search query filter)
        let total_drain: f64 = all_apps.iter().map(|a| a.battery_pct).sum();
        if total_drain > 0.0 {
            for a in &mut all_apps {
                a.share_of_drain_pct = (a.battery_pct / total_drain) * 100.0;
            }
        }

        let query = self.search_query.trim().to_lowercase();
        if !query.is_empty() {
            all_apps.retain(|r| {
                r.app_name.to_lowercase().contains(&query)
                    || r.category.to_lowercase().contains(&query)
            });
        }

        all_apps.sort_by(|a, b| {
            let cmp = match self.sort_by {
                SortColumn::BatteryPct => b.battery_pct.partial_cmp(&a.battery_pct),
                SortColumn::FocusedPct => b.focused_battery_pct.partial_cmp(&a.focused_battery_pct),
                SortColumn::EnergyWh => b.energy_wh.partial_cmp(&a.energy_wh),
                SortColumn::LivePowerW => b.live_power_w.partial_cmp(&a.live_power_w),
                SortColumn::LiveCpuPct => b.live_cpu_pct.partial_cmp(&a.live_cpu_pct),
                SortColumn::MemoryMb => b.memory_mb.partial_cmp(&a.memory_mb),
            };
            cmp.unwrap_or(std::cmp::Ordering::Equal)
        });

        self.apps = all_apps;

        if self.apps.is_empty() {
            self.table_state.select(None);
            self.selected_app_buckets.clear();
            self.selected_app_procs.clear();
            self.selected_app_freeze_status = None;
        } else {
            let idx = self
                .table_state
                .selected()
                .unwrap_or(0)
                .min(self.apps.len() - 1);
            self.table_state.select(Some(idx));
            self.update_selected_app_buckets();
        }
    }

    pub fn update_selected_app_buckets(&mut self) {
        if let Some(idx) = self.table_state.selected() {
            if let Some(app) = self.apps.get(idx) {
                self.selected_app_buckets =
                    self.db.get_app_buckets(&app.app_name, self.since_ts);
                self.selected_app_procs = if app.pids_count > 0 {
                    crate::apps::read_app_child_processes(&app.app_name, 5)
                } else {
                    Vec::new()
                };
                self.selected_app_freeze_status = Some(
                    crate::autopilot::explain_app_summary_row(&self.autopilot_config, app),
                );
                return;
            }
        }
        self.selected_app_buckets.clear();
        self.selected_app_procs.clear();
        self.selected_app_freeze_status = None;
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.apps.is_empty() {
            return;
        }
        move_table_selection(&mut self.table_state, self.apps.len(), delta);
        self.update_selected_app_buckets();
    }

    pub fn move_active_view_selection(&mut self, delta: isize) {
        match self.active_view {
            ActiveView::Apps => self.move_selection(delta),
            ActiveView::Sleep => {
                if self.sleep_focus_wakeups {
                    move_table_selection(
                        &mut self.wakeup_sources_state,
                        self.wakeup_sources.len(),
                        delta,
                    );
                } else {
                    move_table_selection(
                        &mut self.sleep_sessions_state,
                        self.sleep_sessions.len(),
                        delta,
                    );
                }
            }
            ActiveView::Health => {
                move_table_selection(
                    &mut self.health_table_state,
                    self.health_history.len(),
                    delta,
                );
            }
            ActiveView::Autopilot => {
                if self.autopilot_focus_logs {
                    move_list_selection(
                        &mut self.autopilot_log_state,
                        self.autopilot_logs.len(),
                        delta,
                    );
                } else {
                    move_table_selection(
                        &mut self.autopilot_table_state,
                        self.autopilot_explanations.len(),
                        delta,
                    );
                }
            }
        }
    }
}

impl AppUi {
    fn selected_action_target(&self) -> Option<(String, bool)> {
        match self.active_view {
            ActiveView::Apps => {
                let idx = self.table_state.selected()?;
                let sel = self.apps.get(idx)?;
                Some((sel.app_name.clone(), sel.is_frozen))
            }
            ActiveView::Autopilot => {
                let idx = self.autopilot_table_state.selected()?;
                let sel = self.autopilot_explanations.get(idx)?;
                Some((sel.app_name.clone(), sel.is_frozen))
            }
            ActiveView::Sleep | ActiveView::Health => None,
        }
    }

    pub(super) fn handle_selected_app_action(&mut self, action: char) -> Result<()> {
        let Some((app_name, is_frozen)) = self.selected_action_target() else {
            return Ok(());
        };
        match action {
            'z' => match set_app_frozen(&app_name, !is_frozen) {
                Ok(msg) => {
                    self.refresh_data(true)?;
                    self.status_message = Some((msg, Instant::now()));
                }
                Err(e) => {
                    self.status_message = Some((format!("Freeze error: {e}"), Instant::now()));
                }
            },
            'x' => {
                self.confirm_stop_app = Some(app_name);
            }
            'w' => {
                if let Ok(added) = toggle_app_whitelist(&app_name) {
                    if added && is_frozen {
                        let _ = set_app_frozen(&app_name, false);
                    }
                    self.refresh_data(true)?;
                    let msg = if added {
                        format!(
                            "🛡 Whitelisted {} (protected from Smart Saver)",
                            app_name
                        )
                    } else {
                        format!("Removed {} from Smart Saver whitelist", app_name)
                    };
                    self.status_message = Some((msg, Instant::now()));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

