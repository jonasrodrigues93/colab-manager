use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{Duration, Utc};
use cm_core::budget::format_rate;
use cm_core::{EventKind, SpendingLimits};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::page;
use topcoat::runtime::{Event, procedure, shard, signal};
use topcoat::view::{View, view};

use crate::manager::ManagerState;
use crate::ui_icons::template_icon;

struct BarRect {
    x: String,
    y: String,
    w: String,
    h: String,
    rx: &'static str,
    fill: &'static str,
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let hist = mgr.history_snapshot()?;
    let snap = mgr.snapshot()?;

    let chart_mode = signal(cx, || "daily".to_owned());
    let show_all_events = signal(cx, || false);
    let min_bal_str = signal(cx, || format!("{:.0}", hist.limits.min_balance_cu));
    let day_lim_str = signal(cx, || format!("{:.0}", hist.limits.daily_limit_cu));
    let month_lim_str = signal(cx, || {
        hist.limits
            .monthly_limit_cu
            .map(|m| format!("{m:.0}"))
            .unwrap_or_default()
    });
    let month_day_str = signal(cx, || hist.limits.month_start_day.to_string());
    let sec_name_str = signal(cx, String::new);
    let sec_val_str = signal(cx, String::new);
    let secrets_list = mgr.list_secrets().unwrap_or_default();
    let toast = signal(cx, || None::<String>);

    let month_name = Utc::now().format("%B").to_string();
    let max_template_spend = hist
        .template_summaries
        .iter()
        .map(|s| s.spent_cu)
        .fold(0.0_f64, f64::max)
        .max(1.0);

    let events_limit = if show_all_events.get() {
        hist.events.len()
    } else {
        hist.events.len().min(6)
    };
    let cur_toast = toast.get();
    let today_date = Utc::now().date_naive();
    let yesterday_date = (Utc::now() - Duration::days(1)).date_naive();
    let mut grouped_events: Vec<(String, Vec<cm_core::EventRecord>)> = Vec::new();
    for ev in hist.events.iter().take(events_limit) {
        let d = ev.ts.date_naive();
        let label = if d == today_date {
            "Today".to_owned()
        } else if d == yesterday_date {
            "Yesterday".to_owned()
        } else {
            ev.ts.format("%b %-d").to_string()
        };
        if let Some((last_day, list)) = grouped_events.last_mut()
            && *last_day == label
        {
            list.push(ev.clone());
        } else {
            grouped_events.push((label, vec![ev.clone()]));
        }
    }

    Ok(view! {
        <section aria-labelledby="h-head">
            <p class="hello">(month_name)</p>
            <h1 class="headline" id="h-head">
                "You used "
                <em>(format!("{:.1}", hist.month_spent_cu)) " credits"</em>
                " this month."
            </h1>

            <div class="sec" style="margin-top:34px">
                <div class="seg" role="group" aria-label="Chart">
                    <button
                        type="button"
                        aria-pressed=(if chart_mode.get() == "daily" { "true" } else { "false" })
                        @click=$(|_e| chart_mode.set("daily".to_owned()))
                    >
                        "Per day"
                    </button>
                    <button
                        type="button"
                        aria-pressed=(if chart_mode.get() == "balance" { "true" } else { "false" })
                        @click=$(|_e| chart_mode.set("balance".to_owned()))
                    >
                        "Balance ahead"
                    </button>
                </div>
            </div>

            history_chart(
                mode: $(chart_mode.get()),
                balance_cu: snap.balance_cu,
                live_rate: snap.live_rate_cu_h,
            )

            <div class="sec"><h2>"Where it went"</h2></div>
            <div class="card share">
                if hist.template_summaries.is_empty() {
                    <div class="empty">"No templates configured yet."</div>
                } else {
                    #[key(row.template_id)]
                    for row in &hist.template_summaries {
                        let tv_icon = snap
                            .templates
                            .iter()
                            .find(|tv| tv.template.id == row.template_id)
                            .map(|tv| tv.template.icon.clone())
                            .unwrap_or_else(|| "term".to_owned());
                        let fill_color = tint_css_var(&row.tint);
                        let pct = ((row.spent_cu / max_template_spend) * 100.0).clamp(0.0, 100.0);
                        <div class="share-row">
                            template_icon(icon: tv_icon, tint: row.tint.clone())
                            <div>
                                <b>(row.template_name.clone())</b>
                                <small>
                                    (row.sessions_count)
                                    " sessions, "
                                    (format_rate(row.rate_cu_h))
                                    " credits an hour"
                                </small>
                                <div class="share-bar">
                                    <span style=(format!("width:{pct:.1}%;background:{fill_color}"))></span>
                                </div>
                            </div>
                            <div class="val">
                                (format!("{:.1}", row.spent_cu))
                                <small>" credits"</small>
                            </div>
                        </div>
                    }
                }
            </div>

            <div class="sec">
                <h2>"What happened"</h2>
                if hist.events.len() > 6 {
                    <button
                        type="button"
                        class="link"
                        @click=$(|_e| show_all_events.toggle())
                    >
                        if show_all_events.get() { "Show less" } else { "Show everything" }
                    </button>
                }
            </div>
            <div class="card events">
                if grouped_events.is_empty() {
                    <div class="empty">"No events recorded yet. Start a machine to see live activity."</div>
                } else {
                    for (day_label, day_events) in &grouped_events {
                        <div class="ev-day">(day_label.clone())</div>
                        #[key(ev.id)]
                        for ev in day_events {
                            let time_str = ev.ts.format("%H:%M").to_string();
                            let (badge, badge_cls) = match ev.kind {
                                EventKind::Auto => ("Automatic", "who auto"),
                                EventKind::Err if ev.title.contains("was ended by Colab") => {
                                    ("Ended by Colab", "who err")
                                }
                                EventKind::Err => ("Problem", "who err"),
                                _ => ("", "who"),
                            };
                            <div class="ev">
                                <time>(time_str)</time>
                                <p>
                                    (ev.title.clone())
                                    if !badge.is_empty() {
                                        <span class=(badge_cls)>(badge)</span>
                                    }
                                    if !ev.detail.is_empty() {
                                        <small>(ev.detail.clone())</small>
                                    }
                                </p>
                            </div>
                        }
                    }
                }
            </div>

            <div class="sec"><h2>"Spending limits"</h2></div>
            <div class="card limits">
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
                <div style="padding-top:12px">
                    <button
                        type="button"
                        class="btn soft small"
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
                </div>
            </div>

            <div class="sec"><h2>"Secrets"</h2></div>
            <div class="card limits">
                if secrets_list.is_empty() {
                    <p class="muted" style="margin-bottom:12px">"No secrets stored in the OS keyring yet."</p>
                } else {
                    <div style="display:grid;gap:8px;margin-bottom:14px">
                        #[key(sec.name)]
                        for sec in &secrets_list {
                            let used_label = if sec.used_by.is_empty() {
                                "unused".to_owned()
                            } else {
                                format!("used by: {}", sec.used_by.join(", "))
                            };
                            let sname = sec.name.clone();
                            <div style="display:flex;align-items:center;justify-content:space-between;gap:12px">
                                <span>
                                    <code>(sec.name.clone())</code>
                                    " "
                                    <small class="muted">(used_label)</small>
                                </span>
                                <button
                                    type="button"
                                    class="btn quiet-danger small"
                                    @click=$(async |_e| {
                                        let res = delete_secret_proc(sname.clone()).await;
                                        if res.is_ok() {
                                            toast.set(Some(res.unwrap()));
                                        } else {
                                            toast.set(Some(res.unwrap_err()));
                                        }
                                    })
                                >
                                    "Delete"
                                </button>
                            </div>
                        }
                    </div>
                }
                <div class="row" style="align-items:flex-end;gap:10px">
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
                            :value=$(sec_val_str.get())
                            @input=$(|e: Event| sec_val_str.set(e.target.value))
                        >
                    </div>
                    <button
                        type="button"
                        class="btn soft small"
                        @click=$(async |_e| {
                            let res = save_secret_proc(sec_name_str.get(), sec_val_str.get()).await;
                            if res.is_ok() {
                                sec_name_str.set("".to_owned());
                                sec_val_str.set("".to_owned());
                                toast.set(Some(res.unwrap()));
                            } else {
                                toast.set(Some(res.unwrap_err()));
                            }
                        })
                    >
                        "Save secret"
                    </button>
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
async fn history_chart(
    cx: &Cx,
    mode: String,
    balance_cu: Option<f64>,
    live_rate: f64,
) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let hist = mgr.history_snapshot()?;
    let templates = mgr.list_templates()?;
    let now = Utc::now();

    let mut day_totals: BTreeMap<String, Vec<(String, f64)>> = BTreeMap::new();
    for offset in (0..30).rev() {
        let day = (now - Duration::days(offset))
            .format("%Y-%m-%d")
            .to_string();
        day_totals.insert(day, Vec::new());
    }
    for row in &hist.daily_by_template {
        if let Some(vec) = day_totals.get_mut(&row.day) {
            vec.push((row.template_id.clone(), row.spent_cu));
        }
    }

    let days: Vec<(String, Vec<(String, f64)>)> = day_totals.into_iter().collect();
    let max_day_spend = days
        .iter()
        .map(|(_, parts)| parts.iter().map(|(_, v)| *v).sum::<f64>())
        .fold(0.0_f64, f64::max)
        .max(10.0);

    let avg_daily = {
        let sum_30: f64 = days
            .iter()
            .map(|(_, parts)| parts.iter().map(|(_, v)| *v).sum::<f64>())
            .sum();
        let avg = sum_30 / 30.0;
        if avg.abs() < 0.05 { 0.0 } else { avg }
    };

    let w = 800.0_f64;
    let h = 190.0_f64;
    let slot = w / 30.0;
    let bw = slot - 8.0;

    let mut rects: Vec<BarRect> = Vec::new();
    for (i, (_, parts)) in days.iter().enumerate() {
        let x = (i as f64) * slot + 4.0;
        let total: f64 = parts.iter().map(|(_, v)| *v).sum();
        if total > 0.0 {
            let mut acc = 0.0;
            for (tid, val) in parts {
                if *val > 0.0 {
                    let seg_h = (*val / max_day_spend) * h;
                    let y = h - ((acc + *val) / max_day_spend) * h;
                    let tint = templates
                        .iter()
                        .find(|t| t.id == *tid)
                        .map(|t| t.tint.as_str())
                        .unwrap_or("sage");
                    rects.push(BarRect {
                        x: format!("{x:.1}"),
                        y: format!("{y:.1}"),
                        w: format!("{bw:.1}"),
                        h: format!("{seg_h:.1}"),
                        rx: "3",
                        fill: tint_css_var(tint),
                    });
                    acc += *val;
                }
            }
        } else {
            rects.push(BarRect {
                x: format!("{x:.1}"),
                y: "187".to_owned(),
                w: format!("{bw:.1}"),
                h: "3".to_owned(),
                rx: "1.5",
                fill: "var(--line-2)",
            });
        }
    }

    let first_day_label = (now - Duration::days(29)).format("%b %-d").to_string();
    let mid_day_label = (now - Duration::days(15)).format("%b %-d").to_string();
    let ahead_label = (now + Duration::days(30)).format("%b %-d").to_string();

    let bal_val = balance_cu.unwrap_or(0.0);
    let max_bal = bal_val.max(100.0);
    let today_x = w * 0.5;
    let today_y = h - (bal_val / max_bal).clamp(0.0, 1.0) * h;
    let end_bal = (bal_val - avg_daily * 30.0).max(0.0);
    let end_y = h - (end_bal / max_bal).clamp(0.0, 1.0) * h;

    let burn_end_x = if live_rate > 0.0 && bal_val > 0.0 {
        let days_left = bal_val / (live_rate * 24.0);
        (today_x + (days_left / 30.0) * (w - today_x)).min(w)
    } else {
        w
    };

    Ok(view! {
        <div class="card chart-card">
            if mode == "daily" {
                <svg class="chart" viewBox="0 0 800 220" preserveAspectRatio="none" role="img" aria-label="Credits used per day, last 30 days">
                    <line x1="0" x2="800" y1="190" y2="190" stroke="var(--line-2)"></line>
                    for b in &rects {
                        <rect
                            x=(b.x.clone())
                            y=(b.y.clone())
                            width=(b.w.clone())
                            height=(b.h.clone())
                            rx=(b.rx)
                            fill=(b.fill)
                        ></rect>
                    }
                    <text x="4" y="210">(first_day_label.clone())</text>
                    <text x="400" y="210" text-anchor="middle">(mid_day_label)</text>
                    <text x="800" y="210" text-anchor="end">"Today"</text>
                </svg>
                <div class="legend">
                    for t in &templates {
                        <span>
                            <i style=(format!("background:{}", tint_css_var(&t.tint)))></i>
                            (t.name.clone())
                        </span>
                    }
                </div>
                <p class="chart-read">
                    "Average over the last 30 days: "
                    (format!("{avg_daily:.1}"))
                    " credits per day."
                </p>
            } else {
                let hist_path = format!("M0,{today_y:.1} L{today_x:.1},{today_y:.1}");
                let area_path = format!("M0,{today_y:.1} L{today_x:.1},{today_y:.1} L{today_x:.1},{h:.1} L0,{h:.1} Z");
                let ahead_path = format!("M{today_x:.1},{today_y:.1} L{w:.1},{end_y:.1}");
                let burn_path = format!("M{today_x:.1},{today_y:.1} L{burn_end_x:.1},{h:.1}");
                <svg class="chart" viewBox="0 0 800 220" preserveAspectRatio="none" role="img" aria-label="Balance trajectory">
                    <path d=(area_path) fill="var(--warm-bg)" opacity=".7"></path>
                    <path d=(hist_path) fill="none" stroke="var(--warm)" stroke-width="2.5"></path>
                    <path d=(ahead_path) fill="none" stroke="var(--faint)" stroke-width="2" stroke-dasharray="2 6"></path>
                    if live_rate > 0.0 {
                        <path d=(burn_path) fill="none" stroke="var(--red)" stroke-width="2" stroke-dasharray="5 4" opacity=".7"></path>
                    }
                    <circle cx=(format!("{today_x:.1}")) cy=(format!("{today_y:.1}")) r="5" fill="#fff" stroke="var(--warm)" stroke-width="2.5"></circle>
                    <line x1="0" x2="800" y1="190" y2="190" stroke="var(--line-2)"></line>
                    <text x="0" y="210">(first_day_label)</text>
                    <text x="400" y="210" text-anchor="middle">"Today"</text>
                    <text x="800" y="210" text-anchor="end">(ahead_label)</text>
                </svg>
                <div class="legend">
                    <span><i style="background:var(--warm)"></i>"Your balance"</span>
                    <span><i style="background:var(--faint)"></i>"At your usual pace"</span>
                    if live_rate > 0.0 {
                        <span><i style="background:var(--red);opacity:.7"></i>"If what's on now keeps running"</span>
                    }
                </div>
                <p class="chart-read">
                    if let Some(bal) = balance_cu {
                        if live_rate > 0.0 {
                            "At your current live rate ("
                            (format_rate(live_rate))
                            " credits/h), remaining balance lasts about "
                            ((bal / live_rate).round().max(1.0) as i64)
                            " hours."
                        } else {
                            "Current balance: "
                            (format!("{bal:.1}"))
                            " credits. Nothing is burning credits right now."
                        }
                    } else {
                        "Balance unavailable from `colab usage`."
                    }
                </p>
            }
        </div>
    })
}

fn tint_css_var(tint: &str) -> &'static str {
    match tint {
        "warm" => "var(--warm)",
        "blue" => "var(--blue)",
        _ => "var(--sage)",
    }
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
            _ => return Ok(Err("Monthly limit must be greater than 0 (or empty/off).".to_owned())),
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

#[procedure]
pub async fn save_secret_proc(
    cx: &Cx,
    name: String,
    value: String,
) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.set_secret(name.trim(), &value) {
        Ok(()) => Ok(Ok(format!("Secret {} saved. Reload to refresh list.", name.trim()))),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn delete_secret_proc(cx: &Cx, name: String) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.delete_secret(&name) {
        Ok(()) => Ok(Ok(format!("Secret {name} deleted. Reload to refresh list."))),
        Err(e) => Ok(Err(e.to_string())),
    }
}
