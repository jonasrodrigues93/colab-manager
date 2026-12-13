use std::sync::Arc;

use chrono::{Datelike, Utc};
use cm_core::{MAX_ALLOC_TIMEOUT_SECS, MIN_ALLOC_TIMEOUT_SECS, SpendingLimits};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::page;
use topcoat::runtime::{Event, Signal, procedure, record, shard, signal};
use topcoat::view::{View, view};

use crate::manager::ManagerState;
use crate::ui_home::logout_proc;

#[record]
#[derive(Clone, PartialEq)]
struct LimitsDraft {
    min_str: String,
    day_str: String,
    month_on: bool,
    month_str: String,
    cycle_str: String,
}

impl LimitsDraft {
    fn from_limits(l: SpendingLimits) -> Self {
        Self {
            min_str: format!("{:.0}", l.min_balance_cu),
            day_str: format!("{:.0}", l.daily_limit_cu),
            month_on: l.monthly_limit_cu.is_some(),
            month_str: l
                .monthly_limit_cu
                .map(|m| format!("{m:.0}"))
                .unwrap_or_else(|| "120".to_owned()),
            cycle_str: l.month_start_day.to_string(),
        }
    }
}

fn step_f64(raw: &str, delta: f64, min: f64, max: Option<f64>) -> String {
    let cur = raw.trim().parse::<f64>().unwrap_or(min);
    let mut next = (cur + delta).max(min);
    if let Some(hi) = max {
        next = next.min(hi);
    }
    format!("{next:.0}")
}

fn next_cycle_label(cycle_day: u8) -> String {
    let now = Utc::now().date_naive();
    let d = cycle_day.clamp(1, 28) as u32;
    let target = if now.day() < d {
        now.with_day(d).unwrap_or(now)
    } else {
        let (y, m) = if now.month() == 12 {
            (now.year() + 1, 1)
        } else {
            (now.year(), now.month() + 1)
        };
        chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap_or(now)
    };
    target.format("%b %-d").to_string()
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let snap = mgr.snapshot()?;
    let saved_init = LimitsDraft::from_limits(snap.limits);
    let alloc_init = (mgr.alloc_timeout_secs()? / 60).to_string();
    let alloc_draft = signal(cx, || alloc_init.clone());
    let alloc_saved = signal(cx, || alloc_init.clone());

    let draft = signal(cx, || saved_init.clone());
    let saved = signal(cx, || saved_init.clone());
    let toast = signal(cx, || None::<String>);

    let cur_toast = toast.get();

    Ok(view! {
        <section aria-label="Settings">
            <div class="ph"><div><h1>"Settings"</h1><p>"How colab-manager behaves for you — and for every agent acting on your behalf."</p></div></div>

            <div class="set-layout">
                <nav class="set-nav" aria-label="Settings sections">
                    <a href="#set-spending">"Spending limits"</a>
                    <a href="#set-start">"Starting pods"</a>
                    <a href="#set-hardware">"Hardware"</a>
                    <a href="#set-account">"Account"</a>
                    <a href="#set-safety">"Safety net"</a>
                    <a href="#set-appearance">"Appearance"</a>
                </nav>
                <div class="set-col">
                limits_card(
                    draft_val: $(draft.get()),
                    saved_val: $(saved.get()),
                    balance_cu: snap.balance_cu,
                    today_spent_cu: snap.today_spent_cu,
                    month_spent_cu: snap.month_spent_cu,
                    draft: draft.clone(),
                    saved: saved.clone(),
                    toast: toast.clone(),
                )

                start_card(
                    draft_val: $(alloc_draft.get()),
                    saved_val: $(alloc_saved.get()),
                    draft: alloc_draft.clone(),
                    saved: alloc_saved.clone(),
                    toast: toast.clone(),
                )

                crate::calibration::calibration_card()

                    <section class="card side-card panel set-section" id="set-account">
                        <div class="card-head"><h2>"Account"</h2></div>
                        <div class="acct-row">
                            <span>"Signed in as"</span>
                            <b>
                                if snap.auth_authenticated {
                                    (snap.auth_email.clone().unwrap_or_else(|| "Google Colab".to_owned()))
                                } else {
                                    "Not signed in"
                                }
                            </b>
                        </div>
                        <div class="acct-row">
                            <span>"Balance"</span>
                            <b id="acct-bal">
                                if let Some(bal) = snap.balance_cu {
                                    (format!("{bal:.1} credits"))
                                } else {
                                    "Unavailable"
                                }
                            </b>
                        </div>
                        <div class="acct-row">
                            <span class="muted">"Used by the dashboard"</span>
                            if snap.auth_authenticated {
                                <button
                                    type="button"
                                    class="btn quiet-danger"
                                    @click=$(async |_e| {
                                        let msg = logout_proc().await;
                                        toast.set(Some(msg));
                                    })
                                >
                                    "Sign out"
                                </button>
                            } else {
                                <a class="btn small" href="/auth/login">"Sign in"</a>
                            }
                        </div>
                    </section>

                    <section class="card side-card set-section" id="set-safety">
                        <div class="card-head"><h2>"Safety net"</h2><span
                            class=(if snap.watchdog.connected { "status on" } else { "status err" })
                        >
                            <i></i>
                            if snap.watchdog.connected { "Active" } else { "Alert" }
                        </span></div>
                        <p style="font-size:14px;color:var(--ink-2)">
                            "If this computer goes quiet for "
                            <b>"5 minutes"</b>
                            " (asleep, offline, closed), every running pod turns itself off and saves its files first."
                        </p>
                    </section>

                    <section class="card side-card set-section" id="set-appearance">
                        <div class="card-head"><h2>"Appearance"</h2></div>
                        <div style="padding:0 20px 18px;display:grid;gap:10px">
                            <p>"Choose how colab-manager looks. " <b style="color:var(--ink)">"System"</b> " follows your operating system setting."</p>
                            <div class="seg lg" role="group" aria-label="Theme" style="justify-self:start">
                                <button type="button" data-theme-set="light" aria-pressed="false">"Light"</button>
                                <button type="button" data-theme-set="dark" aria-pressed="false">"Dark"</button>
                                <button type="button" data-theme-set="system" aria-pressed="true">"System"</button>
                            </div>
                            <p class="hint" id="theme-now" style="margin:0"></p>
                        </div>
                    </section>
                </div>
            </div>
        </section>

        if let Some(msg) = cur_toast {
            <div class="toast" role="status" aria-live="polite">
                (msg)
                " "
                <button
                    type="button"
                    class="link"
                    style="color:#fff;margin-left:10px;font-size:13px"
                    @click=$(|_e| toast.set(None))
                >
                    "Dismiss"
                </button>
            </div>
        }
    })
}

#[shard]
async fn start_card(
    cx: &Cx,
    draft_val: String,
    saved_val: String,
    draft: Signal<String>,
    saved: Signal<String>,
    toast: Signal<Option<String>>,
) -> Result<impl View> {
    let min_m = (MIN_ALLOC_TIMEOUT_SECS / 60) as f64;
    let max_m = (MAX_ALLOC_TIMEOUT_SECS / 60) as f64;
    let dec = step_f64(&draft_val, -1.0, min_m, Some(max_m));
    let inc = step_f64(&draft_val, 1.0, min_m, Some(max_m));
    let dirty = draft_val.trim() != saved_val.trim();

    Ok(view! {
        <section class="card limits set-section" id="set-start">
            <div class="card-head" style="padding:0 0 16px">
                <h2>"Starting pods"</h2>
                <span class="muted" style="font-size:13px">"Applies to the next start"</span>
            </div>

            <div class="lim-grid">
                <div class="lim-tile">
                    <div class="lim-top">
                        <span class="lim-name">"Allocation timeout"</span>
                    </div>
                    <p class="lim-desc">"How long to wait for Colab to hand over a VM before the start fails. Busy GPUs (A100, G4) can take several minutes."</p>
                    <div class="stepper">
                        <button
                            type="button"
                            aria-label="Shorter allocation timeout"
                            @click=$(|_e| draft.set(dec.clone()))
                        >
                            "−"
                        </button>
                        <span class="stepper-val">
                            <input
                                type="number"
                                id="alloc-timeout"
                                min=(min_m.to_string())
                                max=(max_m.to_string())
                                step="1"
                                aria-label="Allocation timeout in minutes"
                                :value=$(draft.read().to_owned())
                                @input=$(|e: Event| draft.set(e.target.value))
                            >
                            <span class="unit">"minutes"</span>
                        </span>
                        <button
                            type="button"
                            aria-label="Longer allocation timeout"
                            @click=$(|_e| draft.set(inc.clone()))
                        >
                            "+"
                        </button>
                    </div>
                    <div class="lim-now">
                        <span>(format!("Between {min_m:.0} and {max_m:.0} minutes."))</span>
                    </div>
                </div>
            </div>

            <div class="save">
                <button
                    type="button"
                    class="btn"
                    id="save-alloc"
                    disabled=(!dirty)
                    @click=$(async |_e| {
                        let d = draft.get();
                        let res = save_alloc_timeout_proc(d.clone()).await;
                        if res.is_ok() {
                            saved.set(d);
                            toast.set(Some(res.unwrap()));
                        } else {
                            toast.set(Some(res.unwrap_err()));
                        }
                    })
                >
                    "Save"
                </button>
                if dirty {
                    <button
                        type="button"
                        class="btn soft"
                        @click=$(|_e| draft.set(saved.get()))
                    >
                        "Discard"
                    </button>
                }
                <span class="state">
                    if dirty { "Unsaved changes" } else { "Saved" }
                </span>
            </div>
        </section>
    })
}

#[procedure]
pub async fn save_alloc_timeout_proc(cx: &Cx, minutes: String) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let min_m = MIN_ALLOC_TIMEOUT_SECS / 60;
    let max_m = MAX_ALLOC_TIMEOUT_SECS / 60;
    let mins = match minutes.trim().parse::<u64>() {
        Ok(m) if (min_m..=max_m).contains(&m) => m,
        _ => {
            return Ok(Err(format!(
                "Allocation timeout must be between {min_m} and {max_m} minutes."
            )));
        }
    };
    match mgr.set_alloc_timeout_secs(mins * 60) {
        Ok(_) => Ok(Ok(format!("Allocation timeout set to {mins} min."))),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[allow(clippy::too_many_arguments)]
#[shard]
async fn limits_card(
    cx: &Cx,
    draft_val: LimitsDraft,
    saved_val: LimitsDraft,
    balance_cu: Option<f64>,
    today_spent_cu: f64,
    month_spent_cu: f64,
    draft: Signal<LimitsDraft>,
    saved: Signal<LimitsDraft>,
    toast: Signal<Option<String>>,
) -> Result<impl View> {
    let min_num = draft_val
        .min_str
        .trim()
        .parse::<f64>()
        .unwrap_or(0.0)
        .max(0.0);
    let day_num = draft_val
        .day_str
        .trim()
        .parse::<f64>()
        .unwrap_or(1.0)
        .max(1.0);
    let mo_num = draft_val
        .month_str
        .trim()
        .parse::<f64>()
        .unwrap_or(120.0)
        .max(1.0);
    let cycle_num = draft_val
        .cycle_str
        .trim()
        .parse::<u8>()
        .unwrap_or(1)
        .clamp(1, 28);

    let min_dec = step_f64(&draft_val.min_str, -5.0, 0.0, None);
    let min_inc = step_f64(&draft_val.min_str, 5.0, 0.0, None);
    let day_dec = step_f64(&draft_val.day_str, -1.0, 1.0, None);
    let day_inc = step_f64(&draft_val.day_str, 1.0, 1.0, None);
    let mo_dec = step_f64(&draft_val.month_str, -10.0, 1.0, None);
    let mo_inc = step_f64(&draft_val.month_str, 10.0, 1.0, None);
    let cycle_dec = step_f64(&draft_val.cycle_str, -1.0, 1.0, Some(28.0));
    let cycle_inc = step_f64(&draft_val.cycle_str, 1.0, 1.0, Some(28.0));

    let day_pct = ((today_spent_cu / day_num) * 100.0).clamp(0.0, 100.0);
    let mo_pct = ((month_spent_cu / mo_num) * 100.0).clamp(0.0, 100.0);
    let next_reset = next_cycle_label(cycle_num);
    let dirty = draft_val != saved_val;
    let mo_stepper_cls = if draft_val.month_on {
        "stepper"
    } else {
        "stepper disabled"
    };

    Ok(view! {
        <section class="card limits set-section" id="set-spending">
            <div class="card-head" style="padding:0 0 16px">
                <h2>"Spending limits"</h2>
                <span class="muted" style="font-size:13px">"Checked before every start and while pods run"</span>
            </div>

            <div class="lim-grid">
                <div class="lim-tile">
                    <div class="lim-top">
                        <span class="lim-name">"Minimum balance"</span>
                        <span class="tag-mini">"Blocks new starts"</span>
                    </div>
                    <p class="lim-desc">"Don't start any pod when fewer credits than this are left."</p>
                    <div class="stepper">
                        <button
                            type="button"
                            aria-label="Decrease minimum balance"
                            @click=$(|_e| {
                                let d = draft.get();
                                draft.set(LimitsDraft {
                                    min_str: min_dec.clone(),
                                    day_str: d.day_str,
                                    month_on: d.month_on,
                                    month_str: d.month_str,
                                    cycle_str: d.cycle_str,
                                });
                            })
                        >
                            "−"
                        </button>
                        <span class="stepper-val">
                            <input
                                type="number"
                                id="lim-min"
                                min="0"
                                step="5"
                                aria-label="Minimum balance"
                                :value=$(draft.read().min_str.to_owned())
                                @input=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(LimitsDraft {
                                        min_str: e.target.value,
                                        day_str: d.day_str,
                                        month_on: d.month_on,
                                        month_str: d.month_str,
                                        cycle_str: d.cycle_str,
                                    });
                                })
                            >
                            <span class="unit">"credits"</span>
                        </span>
                        <button
                            type="button"
                            aria-label="Increase minimum balance"
                            @click=$(|_e| {
                                let d = draft.get();
                                draft.set(LimitsDraft {
                                    min_str: min_inc.clone(),
                                    day_str: d.day_str,
                                    month_on: d.month_on,
                                    month_str: d.month_str,
                                    cycle_str: d.cycle_str,
                                });
                            })
                        >
                            "+"
                        </button>
                    </div>
                    <div class="lim-now" id="lim-min-now">
                        if let Some(bal) = balance_cu {
                            let head = bal - min_num;
                            <span>
                                "Balance now "
                                <b>(format!("{bal:.1}"))</b>
                                " · "
                                if head >= 0.0 {
                                    (head.floor() as i64) " credits of headroom"
                                } else {
                                    <span style="color:var(--red)">"below the minimum"</span>
                                }
                            </span>
                        } else {
                            <span>"Sign in to compare against live balance."</span>
                        }
                    </div>
                </div>

                <div class="lim-tile">
                    <div class="lim-top">
                        <span class="lim-name">"Daily cap"</span>
                        <span class="tag-mini auto">"Turns everything off"</span>
                    </div>
                    <p class="lim-desc">"Once today's spending reaches this, every running pod stops."</p>
                    <div class="stepper">
                        <button
                            type="button"
                            aria-label="Decrease daily cap"
                            @click=$(|_e| {
                                let d = draft.get();
                                draft.set(LimitsDraft {
                                    min_str: d.min_str,
                                    day_str: day_dec.clone(),
                                    month_on: d.month_on,
                                    month_str: d.month_str,
                                    cycle_str: d.cycle_str,
                                });
                            })
                        >
                            "−"
                        </button>
                        <span class="stepper-val">
                            <input
                                type="number"
                                id="lim-day"
                                min="1"
                                step="1"
                                aria-label="Daily cap"
                                :value=$(draft.read().day_str.to_owned())
                                @input=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(LimitsDraft {
                                        min_str: d.min_str,
                                        day_str: e.target.value,
                                        month_on: d.month_on,
                                        month_str: d.month_str,
                                        cycle_str: d.cycle_str,
                                    });
                                })
                            >
                            <span class="unit">"credits / day"</span>
                        </span>
                        <button
                            type="button"
                            aria-label="Increase daily cap"
                            @click=$(|_e| {
                                let d = draft.get();
                                draft.set(LimitsDraft {
                                    min_str: d.min_str,
                                    day_str: day_inc.clone(),
                                    month_on: d.month_on,
                                    month_str: d.month_str,
                                    cycle_str: d.cycle_str,
                                });
                            })
                        >
                            "+"
                        </button>
                    </div>
                    <div class="lim-now" id="lim-day-now">
                        <span>"Today " <b>(format!("{today_spent_cu:.1}"))</b> " of " (format!("{day_num:.0}"))</span>
                        <div class="track">
                            <span style=(format!("width:{day_pct:.1}%;background:var(--warm)"))></span>
                        </div>
                    </div>
                </div>

                <div class="lim-tile">
                    <div class="lim-top">
                        <span class="lim-name">"Monthly cap"</span>
                        <label class="switch">
                            <input
                                type="checkbox"
                                id="lim-mo-on"
                                checked=(draft_val.month_on)
                                @change=$(|_e| {
                                    let d = draft.get();
                                    draft.set(LimitsDraft {
                                        min_str: d.min_str,
                                        day_str: d.day_str,
                                        month_on: !d.month_on,
                                        month_str: d.month_str,
                                        cycle_str: d.cycle_str,
                                    });
                                })
                            >
                            <i></i>
                            <span>if draft_val.month_on { "On" } else { "Off" }</span>
                        </label>
                    </div>
                    <p class="lim-desc">"Same as the daily cap, counted over the billing cycle."</p>
                    <div class=(mo_stepper_cls)>
                        <button
                            type="button"
                            aria-label="Decrease monthly cap"
                            @click=$(|_e| {
                                let d = draft.get();
                                draft.set(LimitsDraft {
                                    min_str: d.min_str,
                                    day_str: d.day_str,
                                    month_on: d.month_on,
                                    month_str: mo_dec.clone(),
                                    cycle_str: d.cycle_str,
                                });
                            })
                        >
                            "−"
                        </button>
                        <span class="stepper-val">
                            <input
                                type="number"
                                id="lim-mo"
                                min="1"
                                step="10"
                                aria-label="Monthly cap"
                                :value=$(draft.read().month_str.to_owned())
                                @input=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(LimitsDraft {
                                        min_str: d.min_str,
                                        day_str: d.day_str,
                                        month_on: d.month_on,
                                        month_str: e.target.value,
                                        cycle_str: d.cycle_str,
                                    });
                                })
                            >
                            <span class="unit">"credits / mo"</span>
                        </span>
                        <button
                            type="button"
                            aria-label="Increase monthly cap"
                            @click=$(|_e| {
                                let d = draft.get();
                                draft.set(LimitsDraft {
                                    min_str: d.min_str,
                                    day_str: d.day_str,
                                    month_on: d.month_on,
                                    month_str: mo_inc.clone(),
                                    cycle_str: d.cycle_str,
                                });
                            })
                        >
                            "+"
                        </button>
                    </div>
                    <div class="lim-now" id="lim-mo-now">
                        if draft_val.month_on {
                            <span>"This cycle " <b>(format!("{month_spent_cu:.1}"))</b> " of " (format!("{mo_num:.0}"))</span>
                            <div class="track">
                                <span style=(format!("width:{mo_pct:.1}%;background:var(--ink)"))></span>
                            </div>
                        } else {
                            <span>"No monthly cap. Only the daily cap applies."</span>
                        }
                    </div>
                </div>

                <div class="lim-tile">
                    <div class="lim-top">
                        <span class="lim-name">"Billing cycle"</span>
                    </div>
                    <p class="lim-desc">"The day your Colab credits renew. The monthly cap resets then."</p>
                    <div class="stepper">
                        <button
                            type="button"
                            aria-label="Earlier billing day"
                            @click=$(|_e| {
                                let d = draft.get();
                                draft.set(LimitsDraft {
                                    min_str: d.min_str,
                                    day_str: d.day_str,
                                    month_on: d.month_on,
                                    month_str: d.month_str,
                                    cycle_str: cycle_dec.clone(),
                                });
                            })
                        >
                            "−"
                        </button>
                        <span class="stepper-val">
                            <span class="unit pre">"Day"</span>
                            <input
                                type="number"
                                id="lim-cycle"
                                min="1"
                                max="28"
                                step="1"
                                aria-label="Billing cycle start day"
                                :value=$(draft.read().cycle_str.to_owned())
                                @input=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(LimitsDraft {
                                        min_str: d.min_str,
                                        day_str: d.day_str,
                                        month_on: d.month_on,
                                        month_str: d.month_str,
                                        cycle_str: e.target.value,
                                    });
                                })
                            >
                            <span class="unit">"of month"</span>
                        </span>
                        <button
                            type="button"
                            aria-label="Later billing day"
                            @click=$(|_e| {
                                let d = draft.get();
                                draft.set(LimitsDraft {
                                    min_str: d.min_str,
                                    day_str: d.day_str,
                                    month_on: d.month_on,
                                    month_str: d.month_str,
                                    cycle_str: cycle_inc.clone(),
                                });
                            })
                        >
                            "+"
                        </button>
                    </div>
                    <div class="lim-now" id="lim-cycle-now">
                        <span>"Next reset " <b>(next_reset)</b> " · days 29–31 are not allowed"</span>
                    </div>
                </div>
            </div>

            <div class="save">
                <button
                    type="button"
                    class="btn"
                    id="save-limits"
                    disabled=(!dirty)
                    @click=$(async |_e| {
                        let d = draft.get();
                        let mo_arg = if d.month_on { d.month_str.clone() } else { "".to_owned() };
                        let res = save_limits_proc(
                            d.min_str.clone(),
                            d.day_str.clone(),
                            mo_arg,
                            d.cycle_str.clone(),
                        ).await;
                        if res.is_ok() {
                            saved.set(d);
                            toast.set(Some(res.unwrap()));
                        } else {
                            toast.set(Some(res.unwrap_err()));
                        }
                    })
                >
                    "Save limits"
                </button>
                if dirty {
                    <button
                        type="button"
                        class="btn soft"
                        id="reset-limits"
                        @click=$(|_e| draft.set(saved.get()))
                    >
                        "Discard"
                    </button>
                }
                <span class="state" id="lim-state">
                    if dirty {
                        "Unsaved changes"
                    } else {
                        "Saved · applies to you and every agent right away"
                    }
                </span>
            </div>
        </section>
    })
}

#[procedure]
pub async fn save_limits_proc(
    cx: &Cx,
    min_balance: String,
    daily_limit: String,
    monthly_limit: String,
    month_start_day: String,
) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let min_balance_cu = match min_balance.trim().parse::<f64>() {
        Ok(v) if v >= 0.0 => v,
        _ => return Ok(Err("Minimum balance must be 0 or greater.".to_owned())),
    };
    let daily_limit_cu = match daily_limit.trim().parse::<f64>() {
        Ok(v) if v >= 1.0 => v,
        _ => return Ok(Err("Daily limit must be at least 1.".to_owned())),
    };
    let trimmed_m = monthly_limit.trim();
    let monthly_limit_cu = if trimmed_m.is_empty() || trimmed_m.eq_ignore_ascii_case("off") {
        None
    } else {
        match trimmed_m.parse::<f64>() {
            Ok(v) if v > 0.0 => Some(v),
            _ => {
                return Ok(Err(
                    "Monthly limit must be greater than 0 (or off).".to_owned()
                ));
            }
        }
    };
    let month_start_day = match month_start_day.trim().parse::<u8>() {
        Ok(d) if (1..=28).contains(&d) => d,
        _ => return Ok(Err("Billing start day must be between 1 and 28.".to_owned())),
    };
    match mgr.set_limits(SpendingLimits {
        min_balance_cu,
        daily_limit_cu,
        monthly_limit_cu,
        month_start_day,
    }) {
        Ok(_) => Ok(Ok(
            "Limits saved. They apply to you and to every agent.".to_owned()
        )),
        Err(e) => Ok(Err(e.to_string())),
    }
}
