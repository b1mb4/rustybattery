mod events;
mod modals;
mod render;
mod state;
mod views;

pub use events::run_tui;
pub use state::*;

#[cfg(test)]
mod tests {
    use super::*;
    use super::render::build_watt_chart_points;
    use crate::db::BatteryHistoryPoint;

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
        assert!(pts[2].1 > 0.5 && pts[2].1 < 1.0, "sleep draw should be ~0.76 W, got {}", pts[2].1);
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
}
