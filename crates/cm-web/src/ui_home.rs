use std::sync::Arc;

use chrono::Utc;
use cm_core::budget::{check_start_allowed, format_duration_secs, format_rate};
use cm_core::templates::gpu_is_eligible;
use cm_core::{EventKind, GpuTier, SessionState, SetupPhase, Template, TemplateView};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::href;
use topcoat::runtime::{Event, Signal, connected, procedure, record, shard, signal};
use topcoat::view::{View, component, emit, live, view};

use crate::history::{event_badge, spend_chart, tint_css_var};
use crate::manager::ManagerState;
use crate::templates::backup_now_proc;
use crate::ui_icons::{chevron, template_icon, template_icon_sm};

#[record]
#[derive(Clone)]
struct HomeViewArgs {
    open: String,
    tech: String,
    dialog_open: bool,
    picked: StartPick,
}

/// Template and GPU chosen in the start dialog. Empty strings mean "default".
#[record]
#[derive(Clone)]
struct StartPick {
    template: String,
    gpu: String,
}

#[component]
pub async fn home_page(
    cx: &Cx,
    initial_start_open: bool,
    initial_pick: String,
) -> Result<impl View> {
    let open_card = signal(cx, String::new);
    let tech_card = signal(cx, String::new);
    let dialog_open = signal(cx, || initial_start_open);
    let picked = signal(cx, || StartPick {
        template: initial_pick,
        gpu: String::new(),
    });
    let toast = signal(cx, || None::<String>);

    let cur_toast = toast.get();
    let toast_for_live = toast.clone();

    Ok(view! {
        home_live(
            args: $(HomeViewArgs {
                open: open_card.get(),
                tech: tech_card.get(),
                dialog_open: dialog_open.get(),
                picked: picked.get(),
            }),
            open_card: open_card,
            tech_card: tech_card,
            dialog_open: dialog_open,
            picked: picked,
            toast: toast_for_live,
        )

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
#[allow(clippy::too_many_arguments)]
async fn home_live(
    cx: &Cx,
    args: HomeViewArgs,
    open_card: Signal<String>,
    tech_card: Signal<String>,
    dialog_open: Signal<bool>,
    picked: Signal<StartPick>,
    toast: Signal<Option<String>>,
) -> Result<impl View> {
    let cur_open = args.open;
    let cur_tech = args.tech;
    let is_dialog_open = args.dialog_open;
    let cur_picked = args.picked.template;
    let cur_picked_gpu = args.picked.gpu;
    let mgr = context::<Arc<ManagerState>>(cx).clone();
    let mut rx = mgr.subscribe_ui();

    Ok(live! {
        loop {
            let open_card = open_card.clone();
            let tech_card = tech_card.clone();
            let dialog_open = dialog_open.clone();
            let picked = picked.clone();
            let toast = toast.clone();
            let snap = mgr.snapshot()?;
            let eligible = snap.eligible_gpus.clone();
            let hist = mgr.history_snapshot()?;

            let month_name = Utc::now().format("%B").to_string();
            let day_pct = ((snap.today_spent_cu / snap.limits.daily_limit_cu.max(1.0)) * 100.0)
                .clamp(0.0, 100.0);
            let month_pct = snap
                .monthly_limit_cu
                .map(|m| ((snap.month_spent_cu / m.max(1.0)) * 100.0).clamp(0.0, 100.0))
                .unwrap_or(0.0);
            let has_templates = !snap.templates.is_empty();

            let active_views: Vec<TemplateView> = snap
                .templates
                .iter()
                .filter(|tv| tv.active_session.is_some())
                .cloned()
                .collect();
            let off_views: Vec<TemplateView> = snap
                .templates
                .iter()
                .filter(|tv| tv.active_session.is_none())
                .cloned()
                .collect();

            let running_count = active_views
                .iter()
                .filter(|tv| {
                    tv.active_session
                        .as_ref()
                        .is_some_and(|s| s.state != SessionState::Stopping)
                })
                .count();

            let default_pick = if !cur_picked.is_empty()
                && off_views.iter().any(|tv| tv.template.id == cur_picked)
            {
                cur_picked.clone()
            } else {
                off_views
                    .first()
                    .map(|tv| tv.template.id.clone())
                    .unwrap_or_default()
            };

            let picked_tv = snap
                .templates
                .iter()
                .find(|tv| tv.template.id == default_pick)
                .cloned();
            // GPUs the picked template supports, each with whether this
            // Colab account can get it. Unavailable ones are shown greyed out.
            let gpu_choices: Vec<(GpuTier, bool)> = picked_tv
                .as_ref()
                .map(|tv| gpu_options(&tv.template, eligible.as_deref()))
                .unwrap_or_default();
            let chosen_gpu: Option<GpuTier> = gpu_choices
                .iter()
                .find(|(g, ok)| *ok && g.as_str() == cur_picked_gpu)
                .or_else(|| gpu_choices.iter().find(|(_, ok)| *ok))
                .map(|(g, _)| *g);
            let start_allowed = check_start_allowed(
                snap.balance_cu,
                snap.today_spent_cu,
                snap.month_spent_cu,
                snap.limits,
            );

            let max_share_spend = hist
                .template_summaries
                .iter()
                .map(|s| s.spent_cu)
                .fold(0.0_f64, f64::max)
                .max(1.0);

            let token = emit! {
                <section aria-label="Dashboard">
                    if !snap.auth_authenticated {
                        auth_card(toast: toast.clone())
                    } else if snap.balance_cu.is_none() {
                        <div class="tipbox" style="margin-bottom:18px;margin-top:0">
                            <div>
                                <b>"Could not read credits from Colab. "</b>
                                if let Some(ref err) = snap.usage_error {
                                    (err.clone())
                                }
                            </div>
                            <button
                                type="button"
                                class="btn soft small"
                                @click=$(async |_e| {
                                    let msg = refresh_usage_proc().await;
                                    toast.set(Some(msg));
                                })
                            >
                                "Retry"
                            </button>
                        </div>
                    }

                    <div class="kpi-grid">
                        <div class="card kpi">
                            <div>
                                <div class="kpi-top">
                                    <span class="eyebrow">"Available credits"</span>
                                    <span class="muted" style="font-size:13px">
                                        "Cycle day " (snap.limits.month_start_day)
                                    </span>
                                </div>
                                <div class="kpi-big">
                                    if let Some(bal) = snap.balance_cu {
                                        <em>(format!("{bal:.1}"))</em>
                                        <small>"credits"</small>
                                    } else {
                                        <em>"Unavailable"</em>
                                    }
                                </div>
                                <div class="kpi-sub">
                                    if snap.balance_cu.is_some() {
                                        if let Some(hours) = snap.forecast_hours {
                                            if hours >= 48.0 {
                                                "Lasts about " ((hours / 24.0).round() as i64) " days at current pace"
                                            } else {
                                                "Lasts about " (hours.round().max(1.0) as i64) " hours at current pace"
                                            }
                                        } else {
                                            "Nothing is running, balance untouched"
                                        }
                                    } else {
                                        "Sign in or retry to fetch balance"
                                    }
                                </div>
                            </div>
                            <div class="kpi-bars">
                                <div>
                                    <div class="mini-bar-head">
                                        <span>"Today's limit"</span>
                                        <b>(format!("{:.1}", snap.today_spent_cu)) " / " (format!("{:.0}", snap.limits.daily_limit_cu))</b>
                                    </div>
                                    <div class="track">
                                        <span style=(format!("width:{day_pct:.1}%;background:var(--warm)"))></span>
                                    </div>
                                </div>
                                <div>
                                    <div class="mini-bar-head">
                                        <span>(month_name.clone()) " allowance"</span>
                                        <b>
                                            if let Some(m_lim) = snap.monthly_limit_cu {
                                                (format!("{:.1}", snap.month_spent_cu)) " / " (format!("{m_lim:.0}"))
                                            } else {
                                                (format!("{:.1}", snap.month_spent_cu)) " / off"
                                            }
                                        </b>
                                    </div>
                                    <div class="track">
                                        <span style=(format!("width:{month_pct:.1}%;background:var(--ink)"))></span>
                                    </div>
                                </div>
                            </div>
                        </div>

                        <div class="card kpi">
                            <div>
                                <span class="eyebrow">"Spending right now"</span>
                                <div class="kpi-big">
                                    if snap.live_rate_cu_h > 0.0 {
                                        (format_rate(snap.live_rate_cu_h))
                                    } else {
                                        "0"
                                    }
                                    <small>"credits / h"</small>
                                </div>
                                <div class="kpi-sub">
                                    if running_count > 0 {
                                        "Across " (running_count) " active machine" (if running_count > 1 { "s" } else { "" })
                                    } else {
                                        "All machines off"
                                    }
                                </div>
                            </div>
                            <div class="burn-list">
                                if active_views.is_empty() {
                                    <div class="burn-item">
                                        <span class="muted">"Start a template below when you need a GPU."</span>
                                    </div>
                                } else {
                                    #[key(tv.template.id)]
                                    for tv in &active_views {
                                        if let Some(ref sess) = tv.active_session {
                                            let dot_color = tint_css_var(&tv.template.tint);
                                            <div class="burn-item">
                                                <span class="name">
                                                    <i class="dot" style=(format!("background:{dot_color}"))></i>
                                                    (tv.template.name.clone())
                                                    " "
                                                    <span class="muted">"(" (sess.gpu.display_name()) ")"</span>
                                                </span>
                                                <b>(format_rate(sess.gpu.rate_cu_per_hour())) "/h"</b>
                                            </div>
                                        }
                                    }
                                }
                            </div>
                        </div>

                        <div class="card kpi">
                            <div>
                                <div class="kpi-top">
                                    <span class="eyebrow">"Safety & limits"</span>
                                    <a class="link" href=(href!(crate::settings::page)) style="font-size:13px">"Edit limits →"</a>
                                </div>
                                <div class="kpi-big" style="font-size:24px;margin-top:8px">
                                    if snap.watchdog.connected { "Protected" } else { "Watchdog alert" }
                                </div>
                                <div class="kpi-sub">
                                    if snap.watchdog.connected {
                                        "Auto-shutoff after 5 min if disconnected"
                                    } else {
                                        (snap.watchdog.last_error.clone().unwrap_or_else(|| "Retrying keepalive".into()))
                                    }
                                </div>
                            </div>
                            <div class="guard-list">
                                <div class="guard-row">
                                    <span>"Minimum balance"</span>
                                    <b>(format!("{:.0}", snap.limits.min_balance_cu)) " credits"</b>
                                </div>
                                <div class="guard-row">
                                    <span>"Daily cap"</span>
                                    <b>(format!("{:.0}", snap.limits.daily_limit_cu)) " credits / day"</b>
                                </div>
                                <div class="guard-row">
                                    <span>"Monthly cap"</span>
                                    <b>
                                        if let Some(m_lim) = snap.monthly_limit_cu {
                                            (format!("{m_lim:.0}")) " credits / mo"
                                        } else {
                                            "Off"
                                        }
                                    </b>
                                </div>
                                if snap.auth_authenticated {
                                    <div class="guard-row">
                                        <span class="muted">
                                            (snap.auth_email.clone().unwrap_or_else(|| "Signed in".to_owned()))
                                        </span>
                                        <button
                                            type="button"
                                            class="link"
                                            style="font-size:12.5px"
                                            @click=$(async |_e| {
                                                let msg = logout_proc().await;
                                                toast.set(Some(msg));
                                            })
                                        >
                                            "Sign out"
                                        </button>
                                    </div>
                                }
                            </div>
                        </div>
                    </div>

                    <div class="dash-grid">
                        <div class="col">
                            <div>
                                <div class="sec">
                                    <h2>
                                        "Active machines"
                                        <span class="sub">"(" (active_views.len()) ")"</span>
                                    </h2>
                                    if has_templates {
                                        <button
                                            type="button"
                                            class="btn small"
                                            @click=$(|_e| {
                                                picked.set(StartPick { template: "".to_owned(), gpu: "".to_owned() });
                                                dialog_open.set(true);
                                            })
                                        >
                                            "Start a machine"
                                        </button>
                                    }
                                </div>

                                <div class="list">
                                    if !has_templates {
                                        <div class="card empty">
                                            "No templates registered yet. Create one in "
                                            <a class="link" href=(href!(crate::templates::page))>"Templates"</a>
                                            " or via "
                                            <code>"cm template create"</code>
                                            "."
                                        </div>
                                    } else if active_views.is_empty() {
                                        <div class="card empty">
                                            "No machines are running right now. Pick a template below to start."
                                        </div>
                                    } else {
                                        #[key(tv.template.id)]
                                        for tv in &active_views {
                                            active_machine_card(
                                                tv: tv.clone(),
                                                is_open: cur_open == tv.template.id,
                                                is_tech_open: cur_tech == tv.template.id,
                                                open_card: open_card.clone(),
                                                tech_card: tech_card.clone(),
                                                toast: toast.clone(),
                                            )
                                        }
                                    }
                                </div>
                            </div>

                            <div>
                                <div class="sec">
                                    <h2>
                                        "Ready to start"
                                        <span class="sub">"cost nothing while off"</span>
                                    </h2>
                                </div>
                                <div class="off-grid">
                                    if off_views.is_empty() && has_templates {
                                        <div class="card empty" style="grid-column:1/-1;padding:18px">
                                            "Every template is currently active."
                                        </div>
                                    } else {
                                        #[key(tv.template.id)]
                                        for tv in &off_views {
                                            let tid = tv.template.id.clone();
                                            let opts = gpu_options(&tv.template, eligible.as_deref());
                                            let startable = opts.iter().any(|(_, ok)| *ok);
                                            let gpu_label = opts
                                                .iter()
                                                .map(|(g, _)| g.display_name())
                                                .collect::<Vec<_>>()
                                                .join(" / ");
                                            let rate_label = match opts.as_slice() {
                                                [(g, _)] => format!(" · {} cr/h", format_rate(g.rate_cu_per_hour())),
                                                _ => String::new(),
                                            };
                                            let ready_m = tv.template.typical_ready_minutes();
                                            <div class="card off-card">
                                                <div class="off-card-top">
                                                    template_icon(icon: tv.template.icon.clone(), tint: tv.template.tint.clone())
                                                    <div style="flex:1;min-width:0">
                                                        <b>(tv.template.name.clone())</b>
                                                        <small>(tv.template.description.clone())</small>
                                                    </div>
                                                    <button
                                                        type="button"
                                                        class="btn soft small"
                                                        disabled=(!startable)
                                                        title=(if startable { "" } else { "No supported GPU is available on your Colab account" })
                                                        @click=$(|_e| {
                                                            picked.set(StartPick { template: tid.clone(), gpu: "".to_owned() });
                                                            dialog_open.set(true);
                                                        })
                                                    >
                                                        "Start"
                                                    </button>
                                                </div>
                                                <div class="off-meta">
                                                    <span>
                                                        (gpu_label) (rate_label) " · ~" (ready_m) "m"
                                                    </span>
                                                    if tv.last_outcome == Some(SessionState::Lost) {
                                                        <span class="pill err">"Ended by Colab"</span>
                                                    } else {
                                                        <span>
                                                            (tv.last_used_label.clone().unwrap_or_else(|| "Never used".to_owned()))
                                                        </span>
                                                    }
                                                </div>
                                            </div>
                                        }
                                    }
                                </div>
                            </div>
                        </div>

                        <div class="col">
                            credits_overview_card(
                                month_name: month_name.clone(),
                                month_spent_cu: snap.month_spent_cu,
                                balance_cu: snap.balance_cu,
                                live_rate: snap.live_rate_cu_h,
                            )

                            <div class="card side-card">
                                <div class="side-head">
                                    <h3>"This month by template"</h3>
                                    <span class="muted" style="font-size:13px">
                                        (format!("{:.1}", hist.month_spent_cu)) " total"
                                    </span>
                                </div>
                                <div class="share-compact">
                                    if hist.template_summaries.is_empty() {
                                        <span class="muted" style="font-size:13px">"No templates configured yet."</span>
                                    } else {
                                        #[key(row.template_id)]
                                        for row in &hist.template_summaries {
                                            let pct = ((row.spent_cu / max_share_spend) * 100.0).clamp(0.0, 100.0);
                                            let fill_color = tint_css_var(&row.tint);
                                            <div class="sc-row">
                                                <div class="sc-top">
                                                    <div>
                                                        <b>(row.template_name.clone())</b>
                                                        <span>(row.sessions_count) " sessions"</span>
                                                    </div>
                                                    <b>(format!("{:.1}", row.spent_cu)) " cr"</b>
                                                </div>
                                                <div class="track">
                                                    <span style=(format!("width:{pct:.1}%;background:{fill_color}"))></span>
                                                </div>
                                            </div>
                                        }
                                    }
                                </div>
                            </div>

                            <div class="card side-card">
                                <div class="side-head">
                                    <h3>"Recent activity"</h3>
                                    <a class="link" href=(href!(crate::history::page))>"View all →"</a>
                                </div>
                                <div class="ev-mini">
                                    if hist.events.is_empty() {
                                        <span class="muted" style="font-size:13px">"No events recorded yet."</span>
                                    } else {
                                        #[key(ev.id)]
                                        for ev in hist.events.iter().take(4) {
                                            let (badge, badge_cls) = event_badge(ev.kind, &ev.title);
                                            <div class="ev-mini-row">
                                                <time>(ev.ts.format("%H:%M").to_string())</time>
                                                <div>
                                                    (ev.title.clone())
                                                    if !badge.is_empty() {
                                                        <span class=(badge_cls)>(badge)</span>
                                                    }
                                                    if !ev.detail.is_empty() {
                                                        <small>(ev.detail.clone())</small>
                                                    }
                                                </div>
                                            </div>
                                        }
                                    }
                                </div>
                            </div>
                        </div>
                    </div>

                    if is_dialog_open {
                        <div class="modal-backdrop">
                            <div class="dlg" role="dialog" aria-modal="true" aria-labelledby="dlg-h">
                                <h2 id="dlg-h">"Start a machine"</h2>
                                <div class="choose">
                                    #[key(tv.template.id)]
                                    for tv in &snap.templates {
                                        let busy = tv.active_session.is_some();
                                        let tid = tv.template.id.clone();
                                        let is_selected = default_pick == tid && !busy;
                                        let cls = if busy {
                                            "disabled"
                                        } else if is_selected {
                                            "picked"
                                        } else {
                                            ""
                                        };
                                        <label class=(cls)>
                                            <input
                                                type="radio"
                                                name="pick"
                                                disabled=(busy)
                                                checked=(is_selected)
                                                @change=$(|_e| {
                                                    picked.set(StartPick { template: tid.clone(), gpu: "".to_owned() });
                                                })
                                            >
                                            template_icon_sm(icon: tv.template.icon.clone(), tint: tv.template.tint.clone())
                                            <span class="t">
                                                <b>(tv.template.name.clone())</b>
                                                <small>
                                                    if busy { "Already active" } else { (tv.template.description.clone()) }
                                                </small>
                                            </span>
                                            <small>
                                                (tv.template.hardware.iter().map(|g| g.display_name()).collect::<Vec<_>>().join(" / "))
                                            </small>
                                        </label>
                                    }
                                </div>

                                if !gpu_choices.is_empty() {
                                    <div class="choose-label">"GPU"</div>
                                    <div class="choose gpus">
                                        #[key(g.as_str())]
                                        for (g, ok) in &gpu_choices {
                                            let g = *g;
                                            let ok = *ok;
                                            let is_selected = chosen_gpu == Some(g);
                                            let cls = if !ok {
                                                "disabled"
                                            } else if is_selected {
                                                "picked"
                                            } else {
                                                ""
                                            };
                                            let gid = g.as_str().to_owned();
                                            let pick_tid = default_pick.clone();
                                            <label class=(cls) title=(if ok { "" } else { "Not available on your Colab account" })>
                                                <input
                                                    type="radio"
                                                    name="gpu"
                                                    disabled=(!ok)
                                                    checked=(is_selected)
                                                    @change=$(|_e| picked.set(StartPick { template: pick_tid.clone(), gpu: gid.clone() }))
                                                >
                                                <span class="t">
                                                    <b>(g.display_name())</b>
                                                    <small>
                                                        if ok {
                                                            (format_rate(g.rate_cu_per_hour())) " cr/h"
                                                        } else {
                                                            "Not on your plan"
                                                        }
                                                    </small>
                                                </span>
                                            </label>
                                        }
                                    </div>
                                }

                                match (&picked_tv, &start_allowed) {
                                    (None, _) => {
                                        <div class="estimate">"All templates are already running."</div>
                                    }
                                    (Some(_), Err(err)) => {
                                        <div class="estimate warn">
                                            "Starting is blocked: " (err.to_string()) ". Adjust limits in Settings."
                                        </div>
                                    }
                                    (Some(_), Ok(())) if chosen_gpu.is_none() => {
                                        <div class="estimate warn">
                                            "None of this template's GPUs are available on your Colab account."
                                        </div>
                                    }
                                    (Some(tv), Ok(())) => {
                                        let r = chosen_gpu.map(|g| g.rate_cu_per_hour()).unwrap_or(0.0);
                                        let total_rate = snap.live_rate_cu_h + r;
                                        let ready_min = tv.template.typical_ready_minutes();
                                        <div class="estimate">
                                            "Costs "
                                            <b>(format_rate(r)) " credits/hour"</b>
                                            " and is usually ready in "
                                            <b>"~" (ready_min) " min"</b>
                                            if let Some(bal) = snap.balance_cu {
                                                let hours = if total_rate > 0.0 { bal / total_rate } else { 0.0 };
                                                ". With it on, your credits last "
                                                if hours >= 48.0 {
                                                    <b>"about " ((hours / 24.0).round() as i64) " days"</b>
                                                } else {
                                                    <b>"about " (hours.round().max(1.0) as i64) " hours"</b>
                                                }
                                            }
                                            ". Auto-closes after "
                                            (tv.template.idle_minutes)
                                            " min unused."
                                        </div>
                                    }
                                }

                                <div class="dlg-foot">
                                    <button
                                        type="button"
                                        class="btn soft"
                                        @click=$(|_e| dialog_open.set(false))
                                    >
                                        "Cancel"
                                    </button>
                                    let chosen_id = default_pick.clone();
                                    let chosen_gpu_id = chosen_gpu.map(|g| g.as_str().to_owned()).unwrap_or_default();
                                    let can_start = picked_tv.is_some() && start_allowed.is_ok() && chosen_gpu.is_some();
                                    <button
                                        type="button"
                                        class="btn"
                                        disabled=(!can_start)
                                        @click=$(async |_e| {
                                            dialog_open.set(false);
                                            let res = start_machine_proc(chosen_id.clone(), chosen_gpu_id.clone()).await;
                                            if res.is_ok() {
                                                open_card.set(chosen_id.clone());
                                                toast.set(Some(res.unwrap()));
                                            } else {
                                                toast.set(Some(res.unwrap_err()));
                                            }
                                        })
                                    >
                                        "Start"
                                    </button>
                                </div>
                            </div>
                        </div>
                    }
                </section>
            }?;

            if !connected(cx) {
                break Ok(token);
            }
            let _ = rx.recv().await;
        }
    })
}

#[component]
async fn credits_overview_card(
    cx: &Cx,
    month_name: String,
    month_spent_cu: f64,
    balance_cu: Option<f64>,
    live_rate: f64,
) -> Result<impl View> {
    let mini_chart_mode = signal(cx, || "daily".to_owned());
    let cur_mode = mini_chart_mode.get();

    Ok(view! {
        <div class="card side-card">
            <div class="side-head">
                <h3>"Credits overview"</h3>
                <div class="seg" role="group" aria-label="Dashboard chart">
                    <button
                        type="button"
                        aria-pressed=(if cur_mode == "daily" { "true" } else { "false" })
                        @click=$(|_e| mini_chart_mode.set("daily".to_owned()))
                    >
                        "14 days"
                    </button>
                    <button
                        type="button"
                        aria-pressed=(if cur_mode == "balance" { "true" } else { "false" })
                        @click=$(|_e| mini_chart_mode.set("balance".to_owned()))
                    >
                        "Forecast"
                    </button>
                </div>
            </div>
            spend_chart(
                mode: $(mini_chart_mode.get()),
                days_window: 14,
                is_mini: true,
                balance_cu: balance_cu,
                live_rate: live_rate,
            )
            <div class="side-foot">
                <span>
                    (month_name) ": "
                    <b style="color:var(--ink)">(format!("{month_spent_cu:.1}")) " cr"</b>
                </span>
                <a class="link" href=(href!(crate::history::page))>"Full history →"</a>
            </div>
        </div>
    })
}

#[component]
async fn auth_card(cx: &Cx, toast: Signal<Option<String>>) -> Result<impl View> {
    let json_input = signal(cx, String::new);

    Ok(view! {
        <div class="card" style="margin-bottom:20px;padding:22px 24px">
            <h2 style="font-size:18px;font-weight:600;margin-bottom:6px">
                "Connect your Google Colab account"
            </h2>
            <p class="muted" style="font-size:14px;margin-bottom:16px">
                "Sign in directly in the browser to create a reusable local credential ("
                <code>"~/.config/colab-manager/colab-adc.json"</code>
                ") used by both the dashboard and the CLI."
            </p>
            <div style="display:flex;gap:10px;flex-wrap:wrap;align-items:center">
                <a class="btn" href="/auth/login">
                    "Sign in with Google"
                </a>
                <button
                    type="button"
                    class="btn soft"
                    @click=$(async |_e| {
                        let msg = refresh_usage_proc().await;
                        toast.set(Some(msg));
                    })
                >
                    "Check existing login"
                </button>
            </div>
            <details style="margin-top:14px;font-size:14px;color:var(--ink-2)">
                <summary style="cursor:pointer">"Or paste a Google ADC JSON credential"</summary>
                <div style="display:grid;gap:10px;margin-top:10px">
                    <textarea
                        class="input"
                        rows="4"
                        style="max-width:none;font:12px/1.5 ui-monospace,Menlo,monospace"
                        placeholder="{\"type\": \"authorized_user\", \"client_id\": ..., \"client_secret\": ..., \"refresh_token\": ...}"
                        :value=$(json_input.get())
                        @input=$(|e: Event| json_input.set(e.target.value))
                    ></textarea>
                    <div>
                        <button
                            type="button"
                            class="btn soft small"
                            @click=$(async |_e| {
                                let res = import_credentials_proc(json_input.get()).await;
                                if res.is_ok() {
                                    json_input.set("".to_owned());
                                    toast.set(Some(res.unwrap()));
                                } else {
                                    toast.set(Some(res.unwrap_err()));
                                }
                            })
                        >
                            "Save credential"
                        </button>
                    </div>
                </div>
            </details>
        </div>
    })
}

#[component]
async fn active_machine_card(
    cx: &Cx,
    tv: TemplateView,
    is_open: bool,
    is_tech_open: bool,
    open_card: Signal<String>,
    tech_card: Signal<String>,
    toast: Signal<Option<String>>,
) -> Result<impl View> {
    let sess = tv.active_session.clone().unwrap();
    let tid = tv.template.id.clone();
    let now = Utc::now();
    let up_secs = (now - sess.started_at).num_seconds();
    let card_cls = if is_open {
        "card m-card open"
    } else {
        "card m-card"
    };

    let current_phase = sess.current_phase.unwrap_or(SetupPhase::Allocation);
    let current_step_idx = current_phase.index();
    let phase_elapsed = sess
        .phase_started_at
        .map(|t| (now - t).num_seconds().max(0) as u64)
        .unwrap_or(0);
    let rem_secs: u64 = tv
        .typical_phases_secs
        .iter()
        .skip(current_step_idx)
        .sum::<u64>()
        .saturating_sub(phase_elapsed.min(tv.typical_phases_secs[current_step_idx]));
    let left_mins = (rem_secs + 30) / 60;

    let idle_secs = (now - sess.last_use_at).num_seconds().max(0);
    let idle_left_secs = ((tv.template.idle_minutes as i64) * 60 - idle_secs).max(0);

    let users_label = if tv.leases.is_empty() {
        if sess.state.is_preparing() {
            format!("{} waiting", sess.initiator)
        } else {
            sess.initiator.clone()
        }
    } else {
        tv.leases
            .iter()
            .map(|l| l.owner.clone())
            .collect::<Vec<_>>()
            .join(" + ")
    };

    let rule_label = if let Some(lease) = tv.leases.first() {
        format!("Paused ({} lease)", lease.owner)
    } else if let Some(ext) = sess.extended_until
        && ext > now
    {
        let mins = ((ext - now).num_minutes()).max(1);
        format!("Extended ({mins}m)")
    } else {
        format!("In {} if idle", format_duration_secs(idle_left_secs))
    };

    let cap = tv.template.budget_per_session.max(1.0);
    let cap_pct = ((sess.spent_cu / cap) * 100.0).clamp(0.0, 100.0);
    let rate_cu_h = sess.gpu.rate_cu_per_hour().max(0.01);
    let cap_rem_secs = (((cap - sess.spent_cu).max(0.0) / rate_cu_h) * 3600.0).round() as i64;
    let backup_summary = if tv.template.user_folders.is_empty() {
        "No user folders configured".to_owned()
    } else {
        format!(
            "{} ({})",
            tv.template.user_folders.join(", "),
            format_backup_label(tv.last_backup_at, tv.last_backup_bytes)
        )
    };

    Ok(view! {
        <div class=(card_cls)>
            <div class="m-head">
                template_icon(icon: tv.template.icon.clone(), tint: tv.template.tint.clone())
                <div class="m-title">
                    <div class="m-title-row">
                        <b>(tv.template.name.clone())</b>
                        <span class="pill gpu">(sess.gpu.display_name())</span>
                        match sess.state {
                            SessionState::Ready | SessionState::Idle => {
                                <span class="pill on">
                                    <i></i>
                                    "Running · " (format_duration_secs(up_secs))
                                </span>
                            }
                            SessionState::Creating | SessionState::Setup => {
                                <span class="pill prep">
                                    <i></i>
                                    "Getting ready · "
                                    if left_mins < 1 {
                                        "almost ready"
                                    } else {
                                        "~" (left_mins) " min left"
                                    }
                                </span>
                            }
                            SessionState::Stopping => {
                                <span class="pill stopping">
                                    <i></i>
                                    "Turning off, saving files…"
                                </span>
                            }
                            _ => {}
                        }
                    </div>
                    <div class="m-desc">(tv.template.description.clone())</div>
                </div>
                <div class="m-cost">
                    <b>(format!("{:.1}", sess.spent_cu)) " cr"</b>
                    <small>(format_rate(sess.gpu.rate_cu_per_hour())) " cr/h"</small>
                </div>
            </div>

            match sess.state {
                SessionState::Ready | SessionState::Idle => {
                    <div class="m-strip">
                        <div class="m-kv">
                            <span>"Open at"</span>
                            if let Some(port) = tv.template.contract.local_port {
                                let addr = format!("localhost:{port}");
                                let copied_msg = format!("Copied localhost:{port}");
                                <span class="inline-act">
                                    <button
                                        type="button"
                                        class="mini-copy"
                                        data-copy=(addr)
                                        @click=$(|_e| {
                                            toast.set(Some(copied_msg.clone()));
                                        })
                                    >
                                        "localhost:" (port)
                                    </button>
                                </span>
                            } else {
                                <strong>"cm ssh " (tid.clone())</strong>
                            }
                        </div>
                        <div class="m-kv">
                            <span>"Who's using it"</span>
                            <strong>(users_label.clone())</strong>
                        </div>
                        <div class="m-kv">
                            <span>"Auto turn-off"</span>
                            <strong>(rule_label)</strong>
                        </div>
                    </div>
                    <div class="m-foot">
                        if let Some(port) = tv.template.contract.local_port
                            && tv.template.contract.service.as_str() == "comfyui"
                        {
                            let url = format!("http://localhost:{port}");
                            <a class="btn small" href=(url) target="_blank" rel="noreferrer">
                                "Open ComfyUI"
                            </a>
                        }
                        let tid_ext = tid.clone();
                        <button
                            type="button"
                            class="btn soft small"
                            @click=$(async |_e| {
                                let msg = extend_machine_proc(tid_ext.clone()).await;
                                toast.set(Some(msg));
                            })
                        >
                            "Keep +1h"
                        </button>
                        if !tv.template.user_folders.is_empty() {
                            let tid_bk = tid.clone();
                            <button
                                type="button"
                                class="btn soft small"
                                @click=$(async |_e| {
                                    let res = backup_now_proc(tid_bk.clone()).await;
                                    if res.is_ok() {
                                        toast.set(Some(res.unwrap()));
                                    } else {
                                        toast.set(Some(res.unwrap_err()));
                                    }
                                })
                            >
                                "Back up now"
                            </button>
                        }
                        let tid_stop = tid.clone();
                        <button
                            type="button"
                            class="btn quiet-danger"
                            @click=$(async |_e| {
                                let msg = stop_machine_proc(tid_stop.clone()).await;
                                open_card.set("".to_owned());
                                toast.set(Some(msg));
                            })
                        >
                            "Turn off"
                        </button>
                        let tid_det = tid.clone();
                        <button
                            type="button"
                            class="toggle-det"
                            aria-expanded=(if is_open { "true" } else { "false" })
                            @click=$(|_e| {
                                if is_open {
                                    open_card.set("".to_owned());
                                } else {
                                    open_card.set(tid_det.clone());
                                }
                            })
                        >
                            "Details "
                            chevron()
                        </button>
                    </div>
                }
                SessionState::Creating | SessionState::Setup => {
                    <div class="prep-strip">
                        <div class="prep-top">
                            <span>"Step " (current_step_idx + 1) " of 4: " (current_phase.label())</span>
                            <span>
                                if left_mins < 1 {
                                    "almost ready"
                                } else {
                                    "~" (left_mins) " min left"
                                }
                            </span>
                        </div>
                        <div class="prep-steps">
                            #[key(phase.as_str())]
                            for phase in SetupPhase::ALL {
                                let idx = phase.index();
                                let typ = tv.typical_phases_secs[idx].max(1);
                                let pct = if idx < current_step_idx {
                                    100.0
                                } else if idx == current_step_idx {
                                    ((phase_elapsed as f64 / typ as f64) * 100.0).clamp(5.0, 95.0)
                                } else {
                                    0.0
                                };
                                let cls = if idx < current_step_idx {
                                    "prep-step done"
                                } else if idx == current_step_idx {
                                    "prep-step now"
                                } else {
                                    "prep-step"
                                };
                                <div class=(cls)>
                                    <div class="prep-bar">
                                        <i style=(format!("width:{pct:.0}%"))></i>
                                    </div>
                                    <span>(idx + 1) ". " (phase.label())</span>
                                </div>
                            }
                        </div>
                    </div>
                    <div class="m-foot">
                        if let Some(port) = tv.template.contract.local_port {
                            <span class="muted" style="font-size:13px">
                                "Will be at "
                                <span class="mini-copy">"localhost:" (port)</span>
                            </span>
                        }
                        let tid_cancel = tid.clone();
                        <button
                            type="button"
                            class="btn soft small"
                            @click=$(async |_e| {
                                let msg = stop_machine_proc(tid_cancel.clone()).await;
                                open_card.set("".to_owned());
                                toast.set(Some(msg));
                            })
                        >
                            "Cancel"
                        </button>
                        let tid_det = tid.clone();
                        <button
                            type="button"
                            class="toggle-det"
                            aria-expanded=(if is_open { "true" } else { "false" })
                            @click=$(|_e| {
                                if is_open {
                                    open_card.set("".to_owned());
                                } else {
                                    open_card.set(tid_det.clone());
                                }
                            })
                        >
                            "Details "
                            chevron()
                        </button>
                    </div>
                }
                _ => {}
            }

            <div class="more">
                <div>
                    <div class="det">
                        if sess.state.is_running_or_ready() {
                            <div class="det-grid">
                                <div class="det-box">
                                    <span>
                                        "Session budget (" (format!("{:.1}", sess.spent_cu)) " of " (format!("{:.0}", cap)) " credits)"
                                    </span>
                                    <div class="track" style="margin:6px 0 4px;background:#fff">
                                        <span style=(format!("width:{cap_pct:.1}%;background:var(--warm)"))></span>
                                    </div>
                                    <b>"~" (format_duration_secs(cap_rem_secs)) " remaining before cap"</b>
                                </div>
                                <div class="det-box">
                                    <span>"User folder backup"</span>
                                    <b>(backup_summary)</b>
                                </div>
                            </div>
                            <div style="display:flex;justify-content:space-between;align-items:center;gap:10px;flex-wrap:wrap">
                                <span>
                                    "Machine: "
                                    <b>(sess.gpu.friendly_label()) " (" (sess.gpu.display_name()) ")"</b>
                                </span>
                                let tid_tech = tid.clone();
                                <button
                                    type="button"
                                    class="link"
                                    @click=$(|_e| {
                                        if is_tech_open {
                                            tech_card.set("".to_owned());
                                        } else {
                                            tech_card.set(tid_tech.clone());
                                        }
                                    })
                                >
                                    if is_tech_open { "Hide technical details" } else { "Technical details" }
                                </button>
                            </div>
                            if is_tech_open {
                                <div class="tech">
                                    <div>
                                        "Running on "
                                        <b>(sess.gpu.display_name())</b>
                                        " (" (format_rate(sess.gpu.rate_cu_per_hour())) " credits/h)"
                                        if let (Some(lp), Some(vp)) = (tv.template.contract.local_port, tv.template.contract.vm_port) {
                                            " · Bridged " <b>"localhost:" (lp) " → vm:" (vp)</b>
                                        }
                                        if let Some(ref health) = tv.template.contract.health {
                                            " · Health " <b>(health.clone())</b>
                                        }
                                    </div>
                                    <pre>
                                        if tv.recent_logs.is_empty() {
                                            "No log lines recorded yet."
                                        } else {
                                            (tv.recent_logs.join("\n"))
                                        }
                                    </pre>
                                    <div class="cmds">
                                        <button type="button" class="cmd" data-copy=(format!("cm status {} --json", tid))>"cm status " (tid.clone()) " --json"</button>
                                        <button type="button" class="cmd" data-copy=(format!("cm logs {} -f", tid))>"cm logs " (tid.clone()) " -f"</button>
                                        <button type="button" class="cmd" data-copy=(format!("cm down {}", tid))>"cm down " (tid.clone())</button>
                                    </div>
                                </div>
                            }
                        } else if sess.state.is_preparing() {
                            <div class="det-grid">
                                <div class="det-box">
                                    <span>"Who's waiting"</span>
                                    <b>(users_label)</b>
                                </div>
                                <div class="det-box">
                                    <span>"Allocated machine"</span>
                                    <b>(sess.gpu.display_name()) " (" (sess.gpu.friendly_label()) ")"</b>
                                </div>
                            </div>
                            if !tv.recent_logs.is_empty() {
                                <div class="tech">
                                    <pre>(tv.recent_logs.join("\n"))</pre>
                                </div>
                            }
                        }
                    </div>
                </div>
            </div>
        </div>
    })
}

pub fn format_backup_label(
    last_backup_at: Option<chrono::DateTime<Utc>>,
    last_backup_bytes: Option<u64>,
) -> String {
    match (last_backup_at, last_backup_bytes) {
        (Some(at), Some(bytes)) => {
            let secs = (Utc::now() - at).num_seconds().max(0);
            let rel = if secs < 60 {
                "just now".to_owned()
            } else {
                format!("{} ago", format_duration_secs(secs))
            };
            let size = if bytes >= 1024 * 1024 {
                format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
            } else if bytes >= 1024 {
                format!("{:.1} KiB", bytes as f64 / 1024.0)
            } else {
                format!("{bytes} B")
            };
            format!("Last backup: {rel} ({size})")
        }
        _ => "No backup yet".to_owned(),
    }
}

#[procedure]
pub async fn start_machine_proc(
    cx: &Cx,
    template_id: String,
    gpu: String,
) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let gpu = GpuTier::parse(&gpu);
    match mgr
        .start_template(&template_id, "You", gpu, None, 3600, false)
        .await
    {
        Ok(_) => {
            let t = mgr.get_template(&template_id);
            let name = t.map(|x| x.name).unwrap_or(template_id);
            Ok(Ok(format!("Starting {name}.")))
        }
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn stop_machine_proc(cx: &Cx, template_id: String) -> Result<String> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr
        .stop_template(&template_id, "Stopped from dashboard", EventKind::You)
        .await
    {
        Ok(_) => Ok(format!("{template_id} turned off.")),
        Err(e) => Ok(format!("Could not stop {template_id}: {e}")),
    }
}

#[procedure]
pub async fn extend_machine_proc(cx: &Cx, template_id: String) -> Result<String> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.extend_session(&template_id, 60) {
        Ok(_) => Ok(format!(
            "{template_id} stays on for at least one more hour."
        )),
        Err(e) => Ok(format!("Could not extend {template_id}: {e}")),
    }
}

#[procedure]
pub async fn refresh_usage_proc(cx: &Cx) -> Result<String> {
    let mgr = context::<Arc<ManagerState>>(cx);
    mgr.sample_usage().await;
    match mgr.snapshot() {
        Ok(snap) => {
            if let Some(bal) = snap.balance_cu {
                Ok(format!("Updated balance from Colab: {bal:.1} credits."))
            } else {
                Ok(snap
                    .usage_error
                    .unwrap_or_else(|| "Not signed in to Google Colab.".to_owned()))
            }
        }
        Err(e) => Ok(format!("Error refreshing usage: {e}")),
    }
}

#[procedure]
pub async fn import_credentials_proc(cx: &Cx, raw_json: String) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.import_credentials(&raw_json).await {
        Ok(email) => {
            let who = email.unwrap_or_else(|| "Google Colab".to_owned());
            Ok(Ok(format!("Connected as {who}.")))
        }
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn logout_proc(cx: &Cx) -> Result<String> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.logout().await {
        Ok(()) => Ok("Signed out from colab-manager.".to_owned()),
        Err(e) => Ok(format!("Error signing out: {e}")),
    }
}

/// The template's supported GPUs, each paired with whether the Colab account
/// can allocate it (unknown eligibility counts as available).
fn gpu_options(template: &Template, eligible: Option<&[GpuTier]>) -> Vec<(GpuTier, bool)> {
    template
        .hardware
        .iter()
        .map(|g| (*g, gpu_is_eligible(*g, eligible)))
        .collect()
}
