use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{Duration, Utc};
use cm_core::budget::{format_duration_secs, format_rate, rate_text};
use cm_core::{EventKind, Template};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::{href, page};
use topcoat::runtime::{shard, signal};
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
    let avg_startup = mgr.db.average_startup_secs().unwrap_or(None);

    let chart_mode = signal(cx, || "daily".to_owned());
    let ev_filter = signal(cx, || "all".to_owned());
    let show_all_events = signal(cx, || false);

    let month_name = Utc::now().format("%B").to_string();
    let max_template_spend = hist
        .template_summaries
        .iter()
        .map(|s| s.spent_cu)
        .fold(0.0_f64, f64::max)
        .max(1.0);

    let active_filter = ev_filter.get();
    let filtered_events: Vec<cm_core::EventRecord> = hist
        .events
        .iter()
        .filter(|ev| match active_filter.as_str() {
            "auto" => ev.kind == EventKind::Auto,
            "err" => ev.kind == EventKind::Err,
            _ => true,
        })
        .cloned()
        .collect();

    let events_limit = if show_all_events.get() {
        filtered_events.len()
    } else {
        filtered_events.len().min(10)
    };
    let today_date = Utc::now().date_naive();
    let yesterday_date = (Utc::now() - Duration::days(1)).date_naive();
    let mut grouped_events: Vec<(String, Vec<cm_core::EventRecord>)> = Vec::new();
    for ev in filtered_events.iter().take(events_limit) {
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

    let total_sessions: u64 = hist
        .template_summaries
        .iter()
        .map(|s| s.sessions_count)
        .sum();
    let cur_mode = chart_mode.get();

    Ok(view! {
        <section aria-label="History">
            <div class="ph"><div><h1>"History"</h1><p>"What you spent and what happened, across every pod, the dashboard, the CLI and your agents."</p></div></div>
            <div class="h-top">
                <div class="card h-stat">
                    <span class="eyebrow">(month_name) " so far"</span>
                    <b>
                        <em>(format!("{:.1}", hist.month_spent_cu))</em>
                        " credits"
                    </b>
                    <small>
                        if let Some(m_lim) = hist.limits.monthly_limit_cu {
                            "of " (format!("{m_lim:.0}")) " monthly limit · " (total_sessions) " sessions"
                        } else {
                            (total_sessions) " sessions · no monthly cap"
                        }
                    </small>
                </div>
                <div class="card h-stat">
                    <span class="eyebrow">"Today's usage"</span>
                    <b>(format!("{:.1}", snap.today_spent_cu)) " credits"</b>
                    <small>"Daily limit: " (format!("{:.0}", hist.limits.daily_limit_cu)) " credits"</small>
                </div>
                <div class="card h-stat">
                    <span class="eyebrow">"Average startup"</span>
                    <b>
                        if let Some(secs) = avg_startup {
                            (format_duration_secs(secs as i64))
                        } else {
                            "—"
                        }
                    </b>
                    <small>"From start to ready across templates"</small>
                </div>
                <div class="card h-stat">
                    <span class="eyebrow">"Billing cycle"</span>
                    <b>"Day " (hist.limits.month_start_day)</b>
                    <small>
                        if let Some(bal) = snap.balance_cu {
                            "Balance: " (format!("{bal:.1}")) " credits"
                        } else {
                            "Resets monthly on day " (hist.limits.month_start_day)
                        }
                    </small>
                </div>
            </div>

            <div class="h-grid">
                <div class="col">
                    <div class="card chart-card">
                        <div class="side-head">
                            <h3>"Last 30 days & forecast"</h3>
                            <div class="seg" role="group" aria-label="History chart">
                                <button
                                    type="button"
                                    aria-pressed=(if cur_mode == "daily" { "true" } else { "false" })
                                    @click=$(|_e| chart_mode.set("daily".to_owned()))
                                >
                                    "Per day"
                                </button>
                                <button
                                    type="button"
                                    aria-pressed=(if cur_mode == "balance" { "true" } else { "false" })
                                    @click=$(|_e| chart_mode.set("balance".to_owned()))
                                >
                                    "Balance ahead"
                                </button>
                            </div>
                        </div>
                        spend_chart(
                            mode: $(chart_mode.get()),
                            days_window: 30,
                            is_mini: false,
                            balance_cu: snap.balance_cu,
                            live_rate: snap.live_rate_cu_h,
                        )
                    </div>

                    <div>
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
                                                (rate_text(row.rate_cu_h, "credits/h"))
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
                        <div class="tipbox">
                            <span>
                                "Spending more than you'd like? "
                                <b>"Tighten the caps in Settings."</b>
                            </span>
                            <a class="btn soft small" href=(href!(crate::settings::page))>"Open Settings"</a>
                        </div>
                    </div>
                </div>

                <div class="col">
                    <div>
                        <div class="sec">
                            <h2>"What happened"</h2>
                            <div class="filters" role="group" aria-label="Event filters">
                                <button
                                    type="button"
                                    aria-pressed=(if active_filter == "all" { "true" } else { "false" })
                                    @click=$(|_e| ev_filter.set("all".to_owned()))
                                >
                                    "All"
                                </button>
                                <button
                                    type="button"
                                    aria-pressed=(if active_filter == "auto" { "true" } else { "false" })
                                    @click=$(|_e| ev_filter.set("auto".to_owned()))
                                >
                                    "Automatic"
                                </button>
                                <button
                                    type="button"
                                    aria-pressed=(if active_filter == "err" { "true" } else { "false" })
                                    @click=$(|_e| ev_filter.set("err".to_owned()))
                                >
                                    "Problems"
                                </button>
                            </div>
                        </div>
                        <div class="card events">
                            if grouped_events.is_empty() {
                                <div class="empty">"No matching events recorded yet."</div>
                            } else {
                                for (day_label, day_events) in &grouped_events {
                                    <div class="ev-day">(day_label.clone())</div>
                                    #[key(ev.id)]
                                    for ev in day_events {
                                        let time_str = ev.ts.format("%H:%M").to_string();
                                        let (badge, badge_cls) = event_badge(ev.kind, &ev.title);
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
                                if filtered_events.len() > 10 {
                                    <div style="padding:10px 0 4px">
                                        <button
                                            type="button"
                                            class="link"
                                            @click=$(|_e| show_all_events.toggle())
                                        >
                                            if show_all_events.get() { "Show less" } else { "Show everything" }
                                        </button>
                                    </div>
                                }
                            }
                        </div>
                    </div>
                </div>
            </div>
        </section>
    })
}

pub fn event_badge(kind: EventKind, title: &str) -> (&'static str, &'static str) {
    match kind {
        EventKind::Auto => ("Automatic", "tag-mini auto"),
        EventKind::Err if title.contains("was ended by Colab") => {
            ("Ended by Colab", "tag-mini err")
        }
        EventKind::Err => ("Problem", "tag-mini err"),
        EventKind::Agent => ("Agent", "tag-mini"),
        _ => ("", "tag-mini"),
    }
}

#[shard]
pub async fn spend_chart(
    cx: &Cx,
    mode: String,
    days_window: usize,
    is_mini: bool,
    balance_cu: Option<f64>,
    live_rate: f64,
) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let hist = mgr.history_snapshot()?;
    let templates: Vec<Template> = mgr.list_templates()?;

    let now = Utc::now().date_naive();
    let window = days_window.clamp(7, 30);
    let mut day_totals: BTreeMap<String, Vec<(String, f64)>> = BTreeMap::new();
    for offset in (0..window).rev() {
        let day_key = (now - Duration::days(offset as i64))
            .format("%Y-%m-%d")
            .to_string();
        day_totals.insert(day_key, Vec::new());
    }
    for row in &hist.daily_by_template {
        if let Some(entry) = day_totals.get_mut(&row.day) {
            entry.push((row.template_id.clone(), row.spent_cu));
        }
    }

    let max_day_spend = day_totals
        .values()
        .map(|v| v.iter().map(|(_, s)| *s).sum::<f64>())
        .fold(0.0_f64, f64::max)
        .max(1.0);
    let avg_daily = (day_totals
        .values()
        .map(|v| v.iter().map(|(_, s)| *s).sum::<f64>())
        .sum::<f64>()
        / (window as f64))
        .max(0.0);

    let (w, svg_h, h, gap) = if is_mini {
        (460.0_f64, 155_u32, 128.0_f64, 7.0_f64)
    } else {
        (800.0_f64, 230_u32, 195.0_f64, 8.0_f64)
    };
    let n = window as f64;
    let slot = w / n;
    let bw = (slot - gap).max(2.0);

    let mut rects: Vec<BarRect> = Vec::new();
    for (idx, (_day, parts)) in day_totals.iter().enumerate() {
        let x = (idx as f64) * slot + gap / 2.0;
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
                y: format!("{:.1}", h - 3.0),
                w: format!("{bw:.1}"),
                h: "3".to_owned(),
                rx: "1.5",
                fill: "var(--line-2)",
            });
        }
    }

    let first_day_label = (now - Duration::days((window - 1) as i64))
        .format("%b %-d")
        .to_string();
    let mid_day_label = (now - Duration::days((window / 2) as i64))
        .format("%b %-d")
        .to_string();
    let ahead_label = (now + Duration::days(window as i64))
        .format("%b %-d")
        .to_string();

    let bal_val = balance_cu.unwrap_or(0.0);
    let max_bal = bal_val.max(100.0);
    let today_x = w * 0.5;
    let today_y = h - (bal_val / max_bal).clamp(0.0, 1.0) * h;
    let end_bal = (bal_val - avg_daily * (window as f64)).max(0.0);
    let end_y = h - (end_bal / max_bal).clamp(0.0, 1.0) * h;

    let burn_end_x = if live_rate > 0.0 && bal_val > 0.0 {
        let days_left = bal_val / (live_rate * 24.0);
        (today_x + (days_left / (window as f64)) * (w - today_x)).min(w)
    } else {
        w
    };

    let svg_cls = if is_mini { "mini-chart" } else { "chart" };
    let view_box = format!("0 0 {} {}", w as u32, svg_h);
    let axis_y = format!("{h:.0}");
    let label_y = format!("{:.0}", h + 18.0);
    let mid_x = format!("{:.0}", w * 0.5);
    let end_x = format!("{:.0}", w);

    Ok(view! {
        <div>
            if mode == "daily" {
                <svg class=(svg_cls) viewBox=(view_box) preserveAspectRatio="none" role="img" aria-label="Credits used per day">
                    <line x1="0" x2=(end_x.clone()) y1=(axis_y.clone()) y2=(axis_y.clone()) stroke="var(--line-2)"></line>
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
                    <text x="4" y=(label_y.clone())>(first_day_label.clone())</text>
                    if !is_mini {
                        <text x=(mid_x.clone()) y=(label_y.clone()) text-anchor="middle">(mid_day_label)</text>
                    }
                    <text x=(end_x) y=(label_y) text-anchor="end">"Today"</text>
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
                    "Average over the last "
                    (window)
                    " days: "
                    (format!("{avg_daily:.1}"))
                    " credits per day."
                </p>
            } else {
                let hist_path = format!("M0,{today_y:.1} L{today_x:.1},{today_y:.1}");
                let area_path = format!("M0,{today_y:.1} L{today_x:.1},{today_y:.1} L{today_x:.1},{h:.1} L0,{h:.1} Z");
                let ahead_path = format!("M{today_x:.1},{today_y:.1} L{w:.1},{end_y:.1}");
                let burn_path = format!("M{today_x:.1},{today_y:.1} L{burn_end_x:.1},{h:.1}");
                <svg class=(svg_cls) viewBox=(view_box) preserveAspectRatio="none" role="img" aria-label="Balance trajectory">
                    <path d=(area_path) fill="var(--warm-bg)" opacity=".7"></path>
                    <path d=(hist_path) fill="none" stroke="var(--warm)" stroke-width="2.5"></path>
                    <path d=(ahead_path) fill="none" stroke="var(--faint)" stroke-width="2" stroke-dasharray="2 6"></path>
                    if live_rate > 0.0 {
                        <path d=(burn_path) fill="none" stroke="var(--red)" stroke-width="2" stroke-dasharray="5 4" opacity=".7"></path>
                    }
                    <circle cx=(format!("{today_x:.1}")) cy=(format!("{today_y:.1}")) r="4.5" fill="#fff" stroke="var(--warm)" stroke-width="2.5"></circle>
                    <line x1="0" x2=(end_x.clone()) y1=(axis_y.clone()) y2=(axis_y) stroke="var(--line-2)"></line>
                    <text x="0" y=(label_y.clone())>(first_day_label)</text>
                    <text x=(mid_x) y=(label_y.clone()) text-anchor="middle">"Today"</text>
                    <text x=(end_x) y=(label_y) text-anchor="end">(ahead_label)</text>
                </svg>
                <div class="legend">
                    <span><i style="background:var(--warm)"></i>"Balance"</span>
                    <span><i style="background:var(--faint)"></i>"Usual pace"</span>
                    if live_rate > 0.0 {
                        <span><i style="background:var(--red);opacity:.7"></i>"Current burn"</span>
                    }
                </div>
                <p class="chart-read">
                    if let Some(bal) = balance_cu {
                        if live_rate > 0.0 {
                            "At your current live rate ("
                            (format_rate(live_rate))
                            " cr/h), remaining balance lasts about "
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

pub fn tint_css_var(tint: &str) -> &'static str {
    match tint {
        "warm" => "var(--warm)",
        "blue" => "var(--blue)",
        _ => "var(--sage)",
    }
}
