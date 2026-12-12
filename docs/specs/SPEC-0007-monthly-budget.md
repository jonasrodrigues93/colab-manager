# SPEC-0007 — Monthly budget limit

- **Status:** Draft
- **Phase:** 7
- **Depends:** SPEC-0001

## Problem

`docs/PROJECT.md` plans limits per session, day and month. Only the per-session
limit, the daily limit and a minimum balance exist. `Db::spend_month_cu` exists
but nothing enforces a monthly limit.

## Goals

- An optional monthly CU limit that blocks new starts and stops running
  sessions when reached.
- The month boundary can follow the Colab billing day.

## Non-goals

- Changing how CU are accrued per session.

## Design

### Model

```rust
pub struct SpendingLimits {
    pub min_balance_cu: f64,
    pub daily_limit_cu: f64,
    pub monthly_limit_cu: Option<f64>,   // None = no monthly limit (default)
    pub month_start_day: u8,             // 1..=28, default 1
}
```

Validation in `set_limits`: `monthly_limit_cu`, when set, must be > 0;
`month_start_day` must be in `1..=28`.

### Database

`settings` table: add columns `monthly_limit_cu REAL NULL` and
`month_start_day INTEGER NOT NULL DEFAULT 1`. In `migrate`, add each with
`ALTER TABLE settings ADD COLUMN ...` only if `PRAGMA table_info(settings)`
does not list it.

### Month window

New function in `budget.rs`:

```rust
pub fn current_month_window(now: DateTime<Utc>, start_day: u8) -> (DateTime<Utc>, DateTime<Utc>)
```

Returns `[start, end)` in UTC: `start` is the most recent date with day =
`start_day` at 00:00 UTC that is ≤ `now`; `end` is the same day one month
later.

Replace `Db::spend_month_cu()` with `Db::spend_between_cu(start, end)`, which
sums `spent_cu` of sessions whose `started_at` is in `[start, end)` (same
attribution rule as the daily sum).

### Enforcement

- `check_start_allowed` gets `month_spent_cu: f64`. When
  `monthly_limit_cu = Some(l)` and `month_spent_cu >= l` →
  `BudgetBlocked("monthly spend X CU reached monthly limit L CU")`.
- `session_budget_exceeded` gets the same input and returns
  `"Reached your L-credit monthly limit"` under the same condition. The
  supervisor tick computes `month_spent` once per tick, like `today_spent`.

### Surfaces

- `cm limits set --monthly <cu|off> --month-start-day <n>`.
- `cm limits show --json` and `GET/PUT /api/v1/limits` include both fields.
- `StatusSnapshot` gets `month_spent_cu: f64` and
  `monthly_limit_cu: Option<f64>`. The UI shows "This month: X / L credits"
  next to the daily figure, and only "This month: X credits" when there is no
  limit.

## Acceptance

1. `cm limits set --monthly 100` with 100 CU spent this window: `cm up` fails
   with a budget exit code and the monthly message.
2. A running session is stopped by the supervisor when the monthly limit is
   crossed, with event text "Reached your 100-credit monthly limit".
3. `--month-start-day 15` on 2026-12-12 gives a window starting 2026-11-15.
4. `cm limits set --monthly off` removes the limit.

## Test plan

- Unit tests for `current_month_window`: day before, on and after
  `start_day`; December → January rollover.
- Unit tests for `check_start_allowed` and `session_budget_exceeded` with the
  monthly limit.
- Migration test: old `settings` table gets the new columns with defaults.

## Risks

- A session is attributed to the window in which it started, as the daily
  limit already does. Accepted.
