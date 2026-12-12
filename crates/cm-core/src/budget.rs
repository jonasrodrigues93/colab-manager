use crate::error::{CmError, Result};
use crate::models::{GpuTier, SessionRecord, SpendingLimits, Template};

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

/// Check whether starting a new VM is allowed by global credit limits.
pub fn check_start_allowed(
    balance_cu: Option<f64>,
    today_spent_cu: f64,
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
    Ok(())
}

/// Estimate session cost delta over `elapsed_secs` at `gpu` rate.
pub fn accrue_cost(gpu: GpuTier, elapsed_secs: f64) -> f64 {
    if elapsed_secs <= 0.0 {
        return 0.0;
    }
    gpu.rate_cu_per_hour() * (elapsed_secs / 3600.0)
}

/// Check if an active session exceeded its per-session cap or global daily cap.
pub fn session_budget_exceeded(
    session: &SessionRecord,
    template: &Template,
    today_spent_cu: f64,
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
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_guard_blocks_low_balance_and_daily_limit() {
        let limits = SpendingLimits {
            min_balance_cu: 20.0,
            daily_limit_cu: 15.0,
        };
        assert!(check_start_allowed(Some(19.9), 0.0, limits).is_err());
        assert!(check_start_allowed(Some(50.0), 15.0, limits).is_err());
        assert!(check_start_allowed(Some(50.0), 7.3, limits).is_ok());
        assert!(check_start_allowed(None, 7.3, limits).is_ok());
    }

    #[test]
    fn forecast_handles_zero_rate() {
        assert_eq!(forecast_hours(200.0, 0.0), None);
        assert_eq!(forecast_hours(100.0, 4.0), Some(25.0));
    }
}
