use std::sync::Arc;

use cm_core::SpendingLimits;
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::page;
use topcoat::runtime::{Event, procedure, signal};
use topcoat::view::{View, view};

use crate::manager::ManagerState;

fn format_secrets_rows(mgr: &ManagerState) -> Vec<(String, String)> {
    mgr.list_secrets()
        .unwrap_or_default()
        .into_iter()
        .map(|sec| {
            let used_label = if sec.used_by.is_empty() {
                "Not assigned to any template".to_owned()
            } else {
                format!("Used by {}", sec.used_by.join(", "))
            };
            (sec.name, used_label)
        })
        .collect()
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let limits = mgr.db.spending_limits()?;

    let min_bal_str = signal(cx, || format!("{:.0}", limits.min_balance_cu));
    let day_lim_str = signal(cx, || format!("{:.0}", limits.daily_limit_cu));
    let month_lim_str = signal(cx, || {
        limits
            .monthly_limit_cu
            .map(|m| format!("{m:.0}"))
            .unwrap_or_default()
    });
    let month_day_str = signal(cx, || limits.month_start_day.to_string());

    let secrets_rows = signal(cx, || format_secrets_rows(mgr));
    let sec_name_str = signal(cx, String::new);
    let sec_val_str = signal(cx, String::new);
    let toast = signal(cx, || None::<String>);

    let current_secrets = secrets_rows.get();
    let cur_toast = toast.get();

    Ok(view! {
        <section aria-label="Settings">
            <div class="prof-head">
                <div>
                    <h1>"Settings"</h1>
                    <p>"Spending guardrails and OS keyring secrets shared by the dashboard and CLI."</p>
                </div>
            </div>

            <div class="h-grid">
                <div>
                    <div class="sec"><h2>"Spending limits"</h2></div>
                    <div class="card limits">
                        <p class="sec-sub">"Guardrails applied globally before starting or continuing any Colab runtime."</p>
                        <label class="lim">
                            "Don't start anything when fewer than "
                            <input
                                class="input short"
                                type="number"
                                min="0"
                                :value=$(min_bal_str.get())
                                @input=$(|e: Event| min_bal_str.set(e.target.value))
                            >
                            " credits are left"
                        </label>
                        <label class="lim">
                            "Turn everything off after "
                            <input
                                class="input short"
                                type="number"
                                min="1"
                                :value=$(day_lim_str.get())
                                @input=$(|e: Event| day_lim_str.set(e.target.value))
                            >
                            " credits in one day"
                        </label>
                        <label class="lim">
                            "Turn everything off after "
                            <input
                                class="input short"
                                type="number"
                                min="1"
                                placeholder="off"
                                :value=$(month_lim_str.get())
                                @input=$(|e: Event| month_lim_str.set(e.target.value))
                            >
                            " credits in one month (empty = no limit)"
                        </label>
                        <label class="lim">
                            "Monthly billing cycle starts on day "
                            <input
                                class="input short"
                                type="number"
                                min="1"
                                max="28"
                                :value=$(month_day_str.get())
                                @input=$(|e: Event| month_day_str.set(e.target.value))
                            >
                            " of the month (1..28)"
                        </label>
                        <div class="save">
                            <button
                                type="button"
                                class="btn"
                                @click=$(async |_e| {
                                    let res = save_limits_proc(
                                        min_bal_str.get(),
                                        day_lim_str.get(),
                                        month_lim_str.get(),
                                        month_day_str.get(),
                                    ).await;
                                    if res.is_ok() {
                                        toast.set(Some(res.unwrap()));
                                    } else {
                                        toast.set(Some(res.unwrap_err()));
                                    }
                                })
                            >
                                "Save limits"
                            </button>
                            <span class="state">"Applies immediately."</span>
                        </div>
                    </div>
                </div>

                <div>
                    <div class="sec"><h2>"Secrets"</h2></div>
                    <div class="card limits">
                        <p class="sec-sub">
                            "Stored in your OS keyring, injected via /content/cm/secrets.env (mode 0600), and redacted from logs."
                        </p>
                        if current_secrets.is_empty() {
                            <div class="empty" style="padding:14px 0 18px">"No secrets stored in the OS keyring yet."</div>
                        } else {
                            <div class="secrets-list">
                                #[key(sec.0)]
                                for sec in &current_secrets {
                                    let sname = sec.0.clone();
                                    let used_label = sec.1.clone();
                                    <div class="secret-row">
                                        <div class="secret-meta">
                                            <span class="secret-key">(sname.clone())</span>
                                            <small class="muted">(used_label)</small>
                                        </div>
                                        <button
                                            type="button"
                                            class="btn quiet-danger small"
                                            @click=$(async |_e| {
                                                let res = delete_secret_proc(sname.clone()).await;
                                                if res.is_ok() {
                                                    secrets_rows.set(res.unwrap());
                                                    toast.set(Some("Secret deleted.".to_owned()));
                                                } else {
                                                    toast.set(Some(res.unwrap_err()));
                                                }
                                            })
                                        >
                                            "Remove"
                                        </button>
                                    </div>
                                }
                            </div>
                        }

                        <div class="group" style="margin-top:8px">
                            <h3>"Add or update secret"</h3>
                            <p>"Uppercase letters, digits, and underscores (e.g. HF_TOKEN)."</p>
                            <div class="row">
                                <div class="f">
                                    <label for="sec-name">"Secret name"</label>
                                    <input
                                        class="input"
                                        id="sec-name"
                                        placeholder="HF_TOKEN"
                                        :value=$(sec_name_str.get())
                                        @input=$(|e: Event| sec_name_str.set(e.target.value))
                                    >
                                </div>
                                <div class="f">
                                    <label for="sec-val">"Value"</label>
                                    <input
                                        class="input"
                                        id="sec-val"
                                        type="password"
                                        placeholder="Paste secret value"
                                        :value=$(sec_val_str.get())
                                        @input=$(|e: Event| sec_val_str.set(e.target.value))
                                    >
                                </div>
                            </div>
                        </div>
                        <div class="save" style="margin-top:4px">
                            <button
                                type="button"
                                class="btn"
                                @click=$(async |_e| {
                                    let res = save_secret_proc(sec_name_str.get(), sec_val_str.get()).await;
                                    if res.is_ok() {
                                        secrets_rows.set(res.unwrap());
                                        sec_name_str.set("".to_owned());
                                        sec_val_str.set("".to_owned());
                                        toast.set(Some("Secret saved in OS keyring.".to_owned()));
                                    } else {
                                        toast.set(Some(res.unwrap_err()));
                                    }
                                })
                            >
                                "Save secret"
                            </button>
                            <span class="state">"Select per template in Templates."</span>
                        </div>
                    </div>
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
                    "Monthly limit must be greater than 0 (or empty/off).".to_owned(),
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
            "Limits saved. They apply to you and to every agent.".to_owned(),
        )),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn save_secret_proc(
    cx: &Cx,
    name: String,
    value: String,
) -> Result<Result<Vec<(String, String)>, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.set_secret(name.trim(), &value) {
        Ok(()) => Ok(Ok(format_secrets_rows(mgr))),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn delete_secret_proc(
    cx: &Cx,
    name: String,
) -> Result<Result<Vec<(String, String)>, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.delete_secret(&name) {
        Ok(()) => Ok(Ok(format_secrets_rows(mgr))),
        Err(e) => Ok(Err(e.to_string())),
    }
}
