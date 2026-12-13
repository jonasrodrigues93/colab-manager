use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};

use crate::error::{CmError, Result};
use crate::models::{SessionRecord, SpendingLimits, Template};

/// Compute forecast hours remaining at the given hourly burn rate.
pub fn forecast_hours(balance_cu: f64, live_rate_cu_h: f64) -> Option<f64> {
    if live_rate_cu_h > 0.0 && balance_cu > 0.0 {
        Some(balance_cu / live_rate_cu_h)
    } else if live_rate_cu_h > 0.0 {
        Some(0.0)
    } else {
        None
    }
}

/// A rate with its unit, or a note that it has not been measured yet.
pub fn rate_text(rate: Option<f64>, unit: &str) -> String {
    match rate {
        Some(r) => format!("{} {unit}", format_rate(r)),
        None => "cost not measured yet".to_owned(),
    }
}

/// Format a credit rate concisely like `"1.8"` or `"< 0.1"`.
pub fn format_rate(rate: f64) -> String {
    if rate < 0.1 {
        "< 0.1".to_owned()
    } else {
        let rounded = (rate * 10.0).round() / 10.0;
        if (rounded.fract()).abs() < 1e-6 {
            format!("{rounded:.0}")
        } else {
            format!("{rounded:.1}")
        }
    }
}

/// Format duration in seconds into `"1 h 16 min"`, `"48 min"`, or `"12 s"`.
pub fn format_duration_secs(secs: i64) -> String {
    let s = secs.max(0);
    let h = s / 3600;
    let m = (s % 3600) / 60;
    if h > 0 {
        format!("{h} h {m} min")
    } else if m > 0 {
        format!("{m} min")
    } else {
        format!("{s} s")
    }
}

/// Compute `[start, end)` UTC billing month window anchored at `start_day` (clamped to `1..=28`).
pub fn current_month_window(now: DateTime<Utc>, start_day: u8) -> (DateTime<Utc>, DateTime<Utc>) {
    let day = u32::from(start_day.clamp(1, 28));
    let date = now.date_naive();
    let (start_year, start_month) = if date.day() >= day {
        (date.year(), date.month())
    } else if date.month() == 1 {
        (date.year() - 1, 12)
    } else {
        (date.year(), date.month() - 1)
    };
    let (end_year, end_month) = if start_month == 12 {
        (start_year + 1, 1)
    } else {
        (start_year, start_month + 1)
    };
    let start_naive = NaiveDate::from_ymd_opt(start_year, start_month, day)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    let end_naive = NaiveDate::from_ymd_opt(end_year, end_month, day)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    (
        Utc.from_utc_datetime(&start_naive),
        Utc.from_utc_datetime(&end_naive),
    )
}

/// The billing-cycle window immediately before `[start, end)`: same length,
/// ending where the current cycle begins. Used for period-over-period deltas.
pub fn prev_month_window(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let len = end - start;
    (start - len, start)
}

/// Check whether starting a new VM is allowed by global credit limits.
pub fn check_start_allowed(
    balance_cu: Option<f64>,
    today_spent_cu: f64,
    month_spent_cu: f64,
    limits: SpendingLimits,
) -> Result<()> {
    if let Some(balance) = balance_cu
        && balance < limits.min_balance_cu
    {
        return Err(CmError::BudgetBlocked(format!(
            "balance {:.1} CU is below minimum reserve {:.1} CU",
            balance, limits.min_balance_cu
        )));
    }
    if today_spent_cu >= limits.daily_limit_cu {
        return Err(CmError::BudgetBlocked(format!(
            "daily spend {:.1} CU reached daily limit {:.1} CU",
            today_spent_cu, limits.daily_limit_cu
        )));
    }
    if let Some(monthly_limit) = limits.monthly_limit_cu
        && month_spent_cu >= monthly_limit
    {
        return Err(CmError::BudgetBlocked(format!(
            "monthly spend {month_spent_cu:.1} CU reached monthly limit {monthly_limit:.1} CU"
        )));
    }
    Ok(())
}

/// Session cost over `elapsed_secs` at `rate_cu_h`.
pub fn accrue_cost(rate_cu_h: f64, elapsed_secs: f64) -> f64 {
    if elapsed_secs <= 0.0 || rate_cu_h <= 0.0 {
        return 0.0;
    }
    rate_cu_h * (elapsed_secs / 3600.0)
}

/// Check if an active session exceeded its per-session cap, daily cap, or monthly cap.
pub fn session_budget_exceeded(
    session: &SessionRecord,
    template: &Template,
    today_spent_cu: f64,
    month_spent_cu: f64,
    limits: SpendingLimits,
) -> Option<String> {
    if session.spent_cu >= template.budget_per_session {
        return Some(format!(
            "Reached its {:.0}-credit session limit",
            template.budget_per_session
        ));
    }
    if today_spent_cu >= limits.daily_limit_cu {
        return Some(format!(
            "Reached your {:.0}-credit daily limit",
            limits.daily_limit_cu
        ));
    }
    if let Some(monthly_limit) = limits.monthly_limit_cu
        && month_spent_cu >= monthly_limit
    {
        return Some(format!(
            "Reached your {monthly_limit:.0}-credit monthly limit"
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{GpuTier, ServiceContract, ServiceKind, SessionState};

    #[test]
    fn budget_guard_blocks_low_balance_daily_and_monthly_limit() {
        let limits = SpendingLimits {
            min_balance_cu: 20.0,
            daily_limit_cu: 15.0,
            monthly_limit_cu: Some(100.0),
            month_start_day: 1,
        };
        assert!(check_start_allowed(Some(19.9), 0.0, 0.0, limits).is_err());
        assert!(check_start_allowed(Some(50.0), 15.0, 0.0, limits).is_err());
        let m_err = check_start_allowed(Some(50.0), 5.0, 100.0, limits).unwrap_err();
        assert!(m_err.to_string().contains("monthly limit"));
        assert!(check_start_allowed(Some(50.0), 7.3, 40.0, limits).is_ok());
        assert!(check_start_allowed(None, 7.3, 40.0, limits).is_ok());
    }

    #[test]
    fn session_budget_checks_monthly_limit() {
        let tpl = Template {
            id: "t".to_owned(),
            name: "T".to_owned(),
            description: "".to_owned(),
            icon: "term".to_owned(),
            tint: "sage".to_owned(),
            hardware: vec![GpuTier::Cpu],
            high_mem: false,
            user_folders: Vec::new(),
            secrets: Vec::new(),
            contract: ServiceContract {
                service: ServiceKind::Shell,
                local_port: None,
                vm_port: None,
                health: None,
            },
            idle_minutes: 10,
            budget_per_session: 50.0,
            install_timeout_secs: 1800,
            health_timeout_secs: 600,
            on_lost: crate::models::OnLost::Notify,
            typical_phases_secs: [10, 60, 0, 10],
        };
        let sess = SessionRecord {
            id: "s1".to_owned(),
            pod_id: "t".to_owned(),
            template_id: "t".to_owned(),
            colab_session_name: "cm-t".to_owned(),
            endpoint: None,
            gpu: GpuTier::Cpu,
            state: SessionState::Ready,
            current_phase: None,
            phase_started_at: None,
            started_at: Utc::now(),
            ready_at: None,
            stopped_at: None,
            last_use_at: Utc::now(),
            extended_until: None,
            spent_cu: 5.0,
            stop_reason: None,
            error_message: None,
            initiator: "cli".to_owned(),
        };
        let limits = SpendingLimits {
            min_balance_cu: 10.0,
            daily_limit_cu: 50.0,
            monthly_limit_cu: Some(100.0),
            month_start_day: 1,
        };
        assert_eq!(
            session_budget_exceeded(&sess, &tpl, 5.0, 100.0, limits).as_deref(),
            Some("Reached your 100-credit monthly limit")
        );
        assert_eq!(
            session_budget_exceeded(&sess, &tpl, 5.0, 99.9, limits),
            None
        );
    }

    #[test]
    fn month_window_handles_day_boundaries_and_december_rollover() {
        // Day before start_day -> previous month
        let now = Utc.with_ymd_and_hms(2026, 12, 12, 14, 0, 0).unwrap();
        let (s, e) = current_month_window(now, 15);
        assert_eq!(s, Utc.with_ymd_and_hms(2026, 11, 15, 0, 0, 0).unwrap());
        assert_eq!(e, Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap());

        // On start_day in December -> Dec to Jan rollover
        let now = Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap();
        let (s, e) = current_month_window(now, 15);
        assert_eq!(s, Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap());
        assert_eq!(e, Utc.with_ymd_and_hms(2027, 1, 15, 0, 0, 0).unwrap());

        // Day after start_day
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 8, 30, 0).unwrap();
        let (s, e) = current_month_window(now, 15);
        assert_eq!(s, Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap());
        assert_eq!(e, Utc.with_ymd_and_hms(2027, 1, 15, 0, 0, 0).unwrap());

        // January before start_day -> December previous year
        let now = Utc.with_ymd_and_hms(2027, 1, 5, 0, 0, 0).unwrap();
        let (s, e) = current_month_window(now, 15);
        assert_eq!(s, Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap());
        assert_eq!(e, Utc.with_ymd_and_hms(2027, 1, 15, 0, 0, 0).unwrap());
    }

    #[test]
    fn forecast_handles_zero_rate() {
        assert_eq!(forecast_hours(200.0, 0.0), None);
        assert_eq!(forecast_hours(100.0, 4.0), Some(25.0));
    }
}
