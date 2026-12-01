use crate::apps::{AppDeltaUsage, AppEnergyTracker, ChildProcessInfo};
use crate::autopilot::{
    explain_all_apps, get_autopilot_log, is_autopilot_enabled, last_config_error,
    load_autopilot_config, toggle_app_whitelist, AppAutopilotExplanation, AutopilotConfig,
    SmartAutopilot,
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
    compute_battery_wear_projection, read_wakeup_sources, BatteryWearProjection, WakeupSourceEntry,
};
use crate::service::{is_daemon_active, is_service_file_installed};
use crate::statusbar::read_cached_status;
use anyhow::Result;
use ratatui::{layout::Rect, widgets::TableState};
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

    pub fn next(&self) -> Self {
        let all = Self::all();
        all[(self.index() + 1) % all.len()]
    }
}

pub struct AppUi {
    pub db: Database,
    pub tracker: AppEnergyTracker,
    pub autopilot: SmartAutopilot,
    pub battery: BatterySnapshot,
    pub history: Vec<BatteryHistoryPoint>,
    pub raw_apps: Vec<AppSummaryRow>,
    pub apps: Vec<AppSummaryRow>,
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
    pub autopilot_explanations: Vec<AppAutopilotExplanation>,
    pub window: TimeWindow,
    pub sort_by: SortColumn,
    pub filter: CategoryFilter,
    pub charts_mode: PanelVisibility,
    pub details_mode: PanelVisibility,
    pub details_modal_open: bool,
    pub search_query: String,
    pub search_active: bool,
    pub tabs_area: Rect,
    pub filter_area: Rect,
    pub table_area: Rect,
    pub table_state: TableState,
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
            autopilot_explanations: Vec::new(),
            window: TimeWindow::SinceCharge,
            sort_by: SortColumn::BatteryPct,
            filter: CategoryFilter::All,
            charts_mode: PanelVisibility::Auto,
            details_mode: PanelVisibility::Auto,
            details_modal_open: false,
            search_query: String::new(),
            search_active: false,
            tabs_area: Rect::default(),
            filter_area: Rect::default(),
            table_area: Rect::default(),
            table_state: TableState::default(),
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
            }
            ActiveView::Health => {
                self.health_history = self.db.get_health_history(90);
                self.wear_projection = compute_battery_wear_projection(&self.health_history);
            }
            ActiveView::Autopilot => {
                self.autopilot_explanations =
                    explain_all_apps(&self.autopilot_config, &self.live_deltas);
                self.autopilot_logs = get_autopilot_log(&self.db);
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
        let current = self.table_state.selected().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, (self.apps.len() as isize) - 1) as usize;
        self.table_state.select(Some(next));
        self.update_selected_app_buckets();
    }
}


impl AppUi {
    pub(super) fn handle_selected_app_action(&mut self, action: char) -> Result<()> {
        let Some(idx) = self.table_state.selected() else {
            return Ok(());
        };
        let Some(sel) = self.apps.get(idx).cloned() else {
            return Ok(());
        };
        match action {
            'z' => match set_app_frozen(&sel.app_name, !sel.is_frozen) {
                Ok(msg) => {
                    self.refresh_data(true)?;
                    self.status_message = Some((msg, Instant::now()));
                }
                Err(e) => {
                    self.status_message = Some((format!("Freeze error: {e}"), Instant::now()));
                }
            },
            'x' => {
                self.confirm_stop_app = Some(sel.app_name);
            }
            'w' => {
                if let Ok(added) = toggle_app_whitelist(&sel.app_name) {
                    if added && sel.is_frozen {
                        let _ = set_app_frozen(&sel.app_name, false);
                    }
                    self.refresh_data(true)?;
                    let msg = if added {
                        format!(
                            "🛡 Whitelisted {} (protected from Smart Saver)",
                            sel.app_name
                        )
                    } else {
                        format!("Removed {} from Smart Saver whitelist", sel.app_name)
                    };
                    self.status_message = Some((msg, Instant::now()));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

