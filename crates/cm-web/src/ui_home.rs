use std::collections::HashSet;
use std::sync::Arc;

use chrono::Utc;
use cm_core::budget::{check_start_allowed, format_duration_secs, format_rate, rate_text};
use cm_core::templates::gpu_is_eligible;
use cm_core::{EventKind, GpuMeasurement, GpuRate, GpuTier, VmUsage, rate_for, PodView, SessionState, SetupPhase, Template, validate_pod_id};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::href;
use topcoat::runtime::{Event, Signal, connected, procedure, record, shard, signal};
use topcoat::view::{View, component, emit, live, view};

use crate::history::{event_badge, spend_chart, tint_css_var};
use crate::manager::{ManagerState, format_bytes_short};
use crate::templates::backup_now_proc;
use crate::ui_icons::{chevron, play_icon, template_icon, template_icon_sm, trash_icon};

/// Modal state for either deploying a new pod from a template (`mode = "deploy"`)
/// or starting an existing stopped pod (`mode = "restart"`).
#[record]
#[derive(Clone, Default)]
struct PodModal {
    open: bool,
    mode: String,
    template: String,
    pod_id: String,
    gpu: String,
    pod_name: String,
    name_touched: bool,
}

#[record]
#[derive(Clone)]
struct HomeViewArgs {
    open: String,
    tech: String,
    modal: PodModal,
    delete_pod: String,
    /// Host for links to pod ports (see `pod_link_host`).
    pod_host: String,
}

/// Per-card UI state of an active pod card.
#[record]
#[derive(Clone)]
struct CardState {
    open: bool,
    tech_open: bool,
    pod_host: String,
}

#[component]
pub async fn home_page(
    cx: &Cx,
    initial_deploy_open: bool,
    initial_pick: String,
    initial_open_pod: String,
    pod_host: String,
) -> Result<impl View> {
    let pod_host = signal(cx, || pod_host);
    let open_card = signal(cx, || initial_open_pod);
    let tech_card = signal(cx, String::new);
    let modal = signal(cx, || PodModal {
        open: initial_deploy_open,
        mode: "deploy".to_owned(),
        template: initial_pick,
        pod_id: String::new(),
        gpu: String::new(),
        pod_name: String::new(),
        name_touched: false,
    });
    let delete_pod = signal(cx, String::new);
    let toast = signal(cx, || None::<String>);

    let cur_toast = toast.get();
    let toast_for_live = toast.clone();

    Ok(view! {
        home_live(
            args: $(HomeViewArgs {
                open: open_card.get(),
                tech: tech_card.get(),
                modal: modal.get(),
                delete_pod: delete_pod.get(),
                pod_host: pod_host.get(),
            }),
            open_card: open_card,
            tech_card: tech_card,
            modal: modal,
            delete_pod: delete_pod,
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

fn suggest_pod_slug(template_id: &str, existing_ids: &HashSet<String>) -> String {
    if !existing_ids.contains(template_id) {
        return template_id.to_owned();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{template_id}-{n}");
        if !existing_ids.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn next_free_port(base: Option<u16>, used_ports: &HashSet<u16>) -> Option<u16> {
    let mut port = base?;
    while used_ports.contains(&port) {
        port = port.checked_add(1)?;
    }
    Some(port)
}

#[shard]
#[allow(clippy::too_many_arguments)]
async fn home_live(
    cx: &Cx,
    args: HomeViewArgs,
    open_card: Signal<String>,
    tech_card: Signal<String>,
    modal: Signal<PodModal>,
    delete_pod: Signal<String>,
    toast: Signal<Option<String>>,
) -> Result<impl View> {
    let cur_open = args.open;
    let cur_tech = args.tech;
    let args_pod_host = args.pod_host;
    let cur_modal = args.modal;
    let del_pod_id = args.delete_pod;
    let mgr = context::<Arc<ManagerState>>(cx).clone();
    let mut rx = mgr.subscribe_ui();

    Ok(live! {
        loop {
            let open_card = open_card.clone();
            let tech_card = tech_card.clone();
            let modal = modal.clone();
            let delete_pod = delete_pod.clone();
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

            let active_pods: Vec<PodView> = snap
                .pods
                .iter()
                .filter(|pv| pv.active_session.is_some())
                .cloned()
                .collect();
            let stopped_pods: Vec<PodView> = snap
                .pods
                .iter()
                .filter(|pv| pv.active_session.is_none())
                .cloned()
                .collect();

            let running_count = active_pods
                .iter()
                .filter(|pv| {
                    pv.active_session
                        .as_ref()
                        .is_some_and(|s| s.state != SessionState::Stopping)
                })
                .count();

            let existing_pod_ids: HashSet<String> =
                snap.pods.iter().map(|pv| pv.pod.id.clone()).collect();
            let used_ports: HashSet<u16> = snap
                .pods
                .iter()
                .filter_map(|pv| pv.pod.local_port)
                .collect();
            let missing_set: HashSet<String> = snap.missing_secrets.iter().cloned().collect();

            let is_restart_mode = cur_modal.mode == "restart";
            let restart_pod = if is_restart_mode {
                snap.pods
                    .iter()
                    .find(|pv| pv.pod.id == cur_modal.pod_id)
                    .cloned()
            } else {
                None
            };

            let picked_tpl_id = if let Some(ref pv) = restart_pod {
                pv.pod.template_id.clone()
            } else if !cur_modal.template.is_empty()
                && snap.templates.iter().any(|tv| tv.template.id == cur_modal.template)
            {
                cur_modal.template.clone()
            } else {
                snap.templates
                    .first()
                    .map(|tv| tv.template.id.clone())
                    .unwrap_or_default()
            };

            let picked_tpl = snap
                .templates
                .iter()
                .find(|tv| tv.template.id == picked_tpl_id)
                .map(|tv| tv.template.clone());

            let gpu_choices: Vec<(GpuTier, bool)> = picked_tpl
                .as_ref()
                .map(|t| gpu_options(t, eligible.as_deref()))
                .unwrap_or_default();
            let preferred_gpu_str = if !cur_modal.gpu.is_empty() {
                cur_modal.gpu.clone()
            } else if let Some(ref pv) = restart_pod {
                pv.pod.preferred_gpu.as_str().to_owned()
            } else {
                String::new()
            };
            let chosen_gpu: Option<GpuTier> = gpu_choices
                .iter()
                .find(|(g, ok)| *ok && g.as_str() == preferred_gpu_str)
                .or_else(|| gpu_choices.iter().find(|(_, ok)| *ok))
                .map(|(g, _)| *g);
            let gpu_measurements = snap.gpu_measurements.clone();
            let gpu_rates = snap.gpu_rates.clone();
            let chosen_detail = chosen_gpu.map(|g| gpu_detail(g, &gpu_measurements, &gpu_rates));

            let effective_pod_name = if cur_modal.name_touched {
                cur_modal
                    .pod_name
                    .trim()
                    .to_ascii_lowercase()
                    .chars()
                    .map(|c| if c.is_whitespace() || c == '_' { '-' } else { c })
                    .collect()
            } else if !picked_tpl_id.is_empty() {
                suggest_pod_slug(&picked_tpl_id, &existing_pod_ids)
            } else {
                String::new()
            };
            let pod_name_err: Option<String> = if is_restart_mode {
                None
            } else if effective_pod_name.is_empty() {
                Some("Give the pod a name.".to_owned())
            } else if validate_pod_id(&effective_pod_name).is_err() {
                Some("Use lowercase letters, numbers and dashes.".to_owned())
            } else if existing_pod_ids.contains(&effective_pod_name) {
                Some("A pod with this name already exists.".to_owned())
            } else {
                None
            };
            let preview_port = picked_tpl
                .as_ref()
                .and_then(|t| next_free_port(t.contract.local_port, &used_ports));

            let modal_missing_secrets: Vec<String> = picked_tpl
                .as_ref()
                .map(|t| {
                    t.secrets
                        .iter()
                        .filter(|s| missing_set.contains(*s))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            let start_allowed = check_start_allowed(
                snap.balance_cu,
                snap.today_spent_cu,
                snap.month_spent_cu,
                snap.limits,
            );

            let del_target = if del_pod_id.is_empty() {
                None
            } else {
                snap.pods.iter().find(|pv| pv.pod.id == del_pod_id).cloned()
            };

            let closed_modal = PodModal::default();
            let open_deploy_modal = PodModal {
                open: true,
                mode: "deploy".to_owned(),
                template: String::new(),
                pod_id: String::new(),
                gpu: String::new(),
                pod_name: String::new(),
                name_touched: false,
            };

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
                                        "Across " (running_count) " active pod" (if running_count > 1 { "s" } else { "" })
                                    } else {
                                        "All pods off"
                                    }
                                </div>
                            </div>
                            <div class="burn-list">
                                if active_pods.is_empty() {
                                    <div class="burn-item">
                                        <span class="muted">"Start a stopped pod or deploy a new one."</span>
                                    </div>
                                } else {
                                    #[key(pv.pod.id)]
                                    for pv in &active_pods {
                                        if let Some(ref sess) = pv.active_session {
                                            let dot_color = tint_css_var(&pv.template.tint);
                                            <div class="burn-item">
                                                <span class="name">
                                                    <i class="dot" style=(format!("background:{dot_color}"))></i>
                                                    (pv.pod.id.clone())
                                                    " "
                                                    <span class="muted">"(" (sess.gpu.display_name()) ")"</span>
                                                </span>
                                                <b>(rate_text(pv.rate_cu_h, "cr/h"))</b>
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
                                <div class="guard-row">
                                    <span>"Secrets"</span>
                                    <a class="link" href=(href!(crate::secrets::page)) style="font-size:13.5px">
                                        (snap.secrets_count) " stored"
                                        if !snap.missing_secrets.is_empty() {
                                            " · "
                                            <span style="color:var(--red)">(snap.missing_secrets.len()) " missing"</span>
                                        }
                                    </a>
                                </div>
                            </div>
                        </div>
                    </div>

                    <div class="dash-grid">
                        <div class="col">
                            <div>
                                <div class="sec">
                                    <h2>
                                        "Active pods"
                                        <span class="sub">"(" (active_pods.len()) ")"</span>
                                    </h2>
                                    if has_templates {
                                        <button
                                            type="button"
                                            class="btn small"
                                            @click=$(|_e| modal.set(open_deploy_modal.clone()))
                                        >
                                            "+ Deploy pod"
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
                                    } else if active_pods.is_empty() {
                                        <div class="card empty">
                                            "No pods are running right now. Start a stopped pod below, or deploy a new one from a template."
                                        </div>
                                    } else {
                                        #[key(pv.pod.id)]
                                        for pv in &active_pods {
                                            active_pod_card(
                                                pv: pv.clone(),
                                                card: CardState {
                                                    open: cur_open == pv.pod.id,
                                                    tech_open: cur_tech == pv.pod.id,
                                                    pod_host: args_pod_host.clone(),
                                                },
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
                                        "Stopped pods"
                                        <span class="sub">"cost nothing while off · files kept locally"</span>
                                    </h2>
                                </div>
                                <div class="off-grid">
                                    if stopped_pods.is_empty() {
                                        <div class="card empty" style="grid-column:1/-1;padding:18px">
                                            if has_templates {
                                                "No stopped pods yet. Pods you turn off stay here with their saved files, ready to start again or delete."
                                            } else {
                                                "Create a template first to deploy your first pod."
                                            }
                                        </div>
                                    } else {
                                        #[key(pv.pod.id)]
                                        for pv in &stopped_pods {
                                            let pid = pv.pod.id.clone();
                                            let pid_del = pv.pod.id.clone();
                                            let pref_gpu = pv.pod.preferred_gpu;
                                            let opts = gpu_options(&pv.template, eligible.as_deref());
                                            let startable = opts.iter().any(|(_, ok)| *ok);
                                            let ready_m = pv.template.typical_ready_minutes();
                                            let lost = pv.last_outcome == Some(SessionState::Lost);
                                            let backup_txt = pv
                                                .last_backup_bytes
                                                .map(format_bytes_short)
                                                .unwrap_or_else(|| "—".to_owned());
                                            let last_txt = pv
                                                .last_used_label
                                                .clone()
                                                .unwrap_or_else(|| "Never".to_owned());
                                            let pod_missing: Vec<String> = pv
                                                .template
                                                .secrets
                                                .iter()
                                                .filter(|s| missing_set.contains(*s))
                                                .cloned()
                                                .collect();
                                            <div class="card off-card">
                                                <div class="off-card-top">
                                                    template_icon(icon: pv.template.icon.clone(), tint: pv.template.tint.clone())
                                                    <div style="flex:1;min-width:0">
                                                        <div class="off-name">
                                                            <b>(pv.pod.id.clone())</b>
                                                            if lost {
                                                                <span class="pill err"><i></i>"Ended by Colab"</span>
                                                            } else {
                                                                <span class="pill off"><i></i>"Off"</span>
                                                            }
                                                        </div>
                                                        <small>(pv.template.name.clone()) " · " (pref_gpu.display_name())</small>
                                                    </div>
                                                </div>

                                                <div class="off-facts">
                                                    <div>
                                                        <span>"Saved files"</span>
                                                        <b>(backup_txt)</b>
                                                    </div>
                                                    <div>
                                                        <span>"Last run"</span>
                                                        <b title=(last_txt.clone())>(last_txt)</b>
                                                    </div>
                                                    <div>
                                                        <span>"Spent so far"</span>
                                                        <b>(format!("{:.1} cr", pv.pod.total_spent_cu))</b>
                                                    </div>
                                                </div>

                                                if !pod_missing.is_empty() {
                                                    <div class="warn-line">
                                                        <span>"Needs " <b>(pod_missing.join(", "))</b></span>
                                                        <a class="link" href=(href!(crate::secrets::page)) style="font-size:12.5px">"Add secret"</a>
                                                    </div>
                                                }

                                                let restart_modal = PodModal {
                                                    open: true,
                                                    mode: "restart".to_owned(),
                                                    template: String::new(),
                                                    pod_id: pid.clone(),
                                                    gpu: pref_gpu.as_str().to_owned(),
                                                    pod_name: String::new(),
                                                    name_touched: false,
                                                };
                                                <div class="off-actions">
                                                    <button
                                                        type="button"
                                                        class="btn small"
                                                        disabled=(!startable)
                                                        title=(if startable { "" } else { "No supported GPU is available on your Colab account" })
                                                        @click=$(|_e| modal.set(restart_modal.clone()))
                                                    >
                                                        play_icon()
                                                        "Start again"
                                                    </button>
                                                    <span class="muted" style="font-size:12.5px">
                                                        "~" (ready_m) " min · " (rate_text(rate_for(&gpu_rates, pref_gpu), "cr/h"))
                                                    </span>
                                                    <button
                                                        type="button"
                                                        class="btn quiet-danger"
                                                        @click=$(|_e| delete_pod.set(pid_del.clone()))
                                                    >
                                                        "Delete"
                                                    </button>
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
                                                        <span>(row.sessions_count) " runs"</span>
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

                    if cur_modal.open {
                        <div class="modal-backdrop">
                            <div class="dlg" role="dialog" aria-modal="true" aria-labelledby="dlg-h">
                                <h2 id="dlg-h">
                                    if let Some(ref pv) = restart_pod {
                                        "Start " (pv.pod.id.clone()) " again"
                                    } else {
                                        "Deploy a pod"
                                    }
                                </h2>
                                <p class="dlg-sub">
                                    if let Some(ref pv) = restart_pod {
                                        if pv.last_outcome == Some(SessionState::Lost) {
                                            "Colab ended its last run. Starts with the current " (pv.template.name.clone()) " template and restores its last local backup."
                                        } else {
                                            "Starts with the current " (pv.template.name.clone()) " template. Saved files restore automatically."
                                        }
                                    } else {
                                        "Pick a template, a GPU and a pod name. Each pod keeps its own saved files between runs."
                                    }
                                </p>

                                if !is_restart_mode {
                                    <span class="choose-label">"Template"</span>
                                    <div class="choose">
                                        #[key(tv.template.id)]
                                        for tv in &snap.templates {
                                            let tid = tv.template.id.clone();
                                            let is_selected = picked_tpl_id == tid;
                                            let cls = if is_selected { "picked" } else { "" };
                                            let n_pods = tv.pod_count;
                                            let pod_lbl = if n_pods == 0 {
                                                "no pods yet".to_owned()
                                            } else if n_pods == 1 {
                                                "1 pod".to_owned()
                                            } else {
                                                format!("{n_pods} pods")
                                            };
                                            <label class=(cls)>
                                                <input
                                                    type="radio"
                                                    name="pick"
                                                    checked=(is_selected)
                                                    @change=$(|_e| {
                                                        let m = modal.get();
                                                        modal.set(PodModal {
                                                            open: m.open,
                                                            mode: m.mode,
                                                            template: tid.clone(),
                                                            pod_id: m.pod_id,
                                                            gpu: "".to_owned(),
                                                            pod_name: m.pod_name,
                                                            name_touched: m.name_touched,
                                                        });
                                                    })
                                                >
                                                template_icon_sm(icon: tv.template.icon.clone(), tint: tv.template.tint.clone())
                                                <span class="t">
                                                    <b>(tv.template.name.clone())</b>
                                                    <small>(tv.template.description.clone())</small>
                                                </span>
                                                <span class="right">
                                                    <small>
                                                        (tv.template.hardware.iter().map(|g| g.display_name()).collect::<Vec<_>>().join(" / "))
                                                    </small>
                                                    <br>
                                                    <small>(pod_lbl)</small>
                                                </span>
                                            </label>
                                        }
                                    </div>
                                }

                                if !gpu_choices.is_empty() {
                                    <span class="choose-label">"GPU"</span>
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
                                            <label class=(cls) title=(if ok { "" } else { "Not available on your Colab account" })>
                                                <input
                                                    type="radio"
                                                    name="gpu"
                                                    disabled=(!ok)
                                                    checked=(is_selected)
                                                    @change=$(|_e| {
                                                        let m = modal.get();
                                                        modal.set(PodModal {
                                                            open: m.open,
                                                            mode: m.mode,
                                                            template: m.template,
                                                            pod_id: m.pod_id,
                                                            gpu: gid.clone(),
                                                            pod_name: m.pod_name,
                                                            name_touched: m.name_touched,
                                                        });
                                                    })
                                                >
                                                <span class="t">
                                                    <b>(g.display_name())</b>
                                                    <small>
                                                        if ok {
                                                            (rate_text(rate_for(&gpu_rates, g), "cr/h"))
                                                        } else {
                                                            "Not on your plan"
                                                        }
                                                    </small>
                                                </span>
                                            </label>
                                        }
                                    </div>
                                    if let Some(ref d) = chosen_detail {
                                        <div class="gpu-spec">
                                            <div class="m-strip">
                                                <div class="m-kv">
                                                    <span>"GPU"</span>
                                                    <strong title=(d.chip.clone())>(d.chip.clone())</strong>
                                                </div>
                                                <div class="m-kv">
                                                    <span>"GPU memory"</span>
                                                    <strong>(d.vram.clone())</strong>
                                                </div>
                                                <div class="m-kv">
                                                    <span>"Cost"</span>
                                                    <strong>(d.rate.clone())</strong>
                                                </div>
                                                <div class="m-kv">
                                                    <span>"RAM"</span>
                                                    <strong>(d.ram.clone())</strong>
                                                </div>
                                                <div class="m-kv">
                                                    <span>"CPUs"</span>
                                                    <strong>(d.vcpus.clone())</strong>
                                                </div>
                                                <div class="m-kv">
                                                    <span>"Disk"</span>
                                                    <strong>(d.disk.clone())</strong>
                                                </div>
                                            </div>
                                            <p class="hint">(d.source.clone())</p>
                                            if let Some(ref note) = d.note {
                                                <p class="hint bad">(note.clone())</p>
                                            }
                                        </div>
                                    }
                                }

                                if !is_restart_mode && picked_tpl.is_some() {
                                    <div>
                                        <label class="choose-label" for="m-name">"Pod name"</label>
                                        <input
                                            class="input mono-in"
                                            id="m-name"
                                            style="max-width:none"
                                            autocomplete="off"
                                            spellcheck="false"
                                            :value=(effective_pod_name.clone())
                                            @input=$(|e: Event| {
                                                let m = modal.get();
                                                modal.set(PodModal {
                                                    open: m.open,
                                                    mode: m.mode,
                                                    template: m.template,
                                                    pod_id: m.pod_id,
                                                    gpu: m.gpu,
                                                    pod_name: e.target.value,
                                                    name_touched: true,
                                                });
                                            })
                                        >
                                        if let Some(ref err) = pod_name_err {
                                            <p class="hint bad">(err.clone())</p>
                                        } else if let Some(port) = preview_port {
                                            <p class="hint">"Reachable at " (args_pod_host.clone()) ":" (port) " once ready."</p>
                                        } else {
                                            <p class="hint">"Open a shell with cm ssh " (effective_pod_name.clone()) "."</p>
                                        }
                                    </div>
                                }

                                match (&picked_tpl, &start_allowed) {
                                    (None, _) => {
                                        <div class="estimate warn">"Create a template first."</div>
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
                                    (Some(tpl), Ok(())) => {
                                        let chosen_rate = chosen_gpu.and_then(|g| rate_for(&gpu_rates, g));
                                        let r = chosen_rate.unwrap_or(0.0);
                                        let total_rate = snap.live_rate_cu_h + r;
                                        let ready_min = tpl.typical_ready_minutes();
                                        let est_cls = if modal_missing_secrets.is_empty() {
                                            "estimate"
                                        } else {
                                            "estimate caution"
                                        };
                                        <div class=(est_cls)>
                                            if chosen_rate.is_some() {
                                                "Costs "
                                                <b>(format_rate(r)) " credits/hour"</b>
                                                " and is usually"
                                            } else {
                                                "Cost not measured yet for this GPU; it is usually"
                                            }
                                            " ready in "
                                            <b>"~" (ready_min) " min"</b>
                                            if let Some(bal) = snap.balance_cu
                                                && chosen_rate.is_some()
                                            {
                                                let hours = if total_rate > 0.0 { bal / total_rate } else { 0.0 };
                                                ". With it on, your credits last "
                                                if hours >= 48.0 {
                                                    <b>"about " ((hours / 24.0).round() as i64) " days"</b>
                                                } else {
                                                    <b>"about " (hours.round().max(1.0) as i64) " hours"</b>
                                                }
                                            }
                                            ". Turns off after "
                                            (tpl.idle_minutes)
                                            " min unused."
                                            if let Some(bytes) = restart_pod.as_ref().and_then(|p| p.last_backup_bytes) {
                                                " Restores " <b>(format_bytes_short(bytes))</b> " of saved files."
                                            }
                                            if !modal_missing_secrets.is_empty() {
                                                <span class="note">
                                                    <b>(modal_missing_secrets.join(", "))</b>
                                                    " missing from your keyring — add before starting. "
                                                    <a class="link" href=(href!(crate::secrets::page))>"Open Secrets"</a>
                                                </span>
                                            }
                                        </div>
                                    }
                                }

                                let cancel_modal = closed_modal.clone();
                                let submit_close_modal = closed_modal.clone();
                                <div class="dlg-foot">
                                    <button
                                        type="button"
                                        class="btn soft"
                                        @click=$(|_e| modal.set(cancel_modal.clone()))
                                    >
                                        "Cancel"
                                    </button>
                                    let chosen_gpu_id = chosen_gpu.map(|g| g.as_str().to_owned()).unwrap_or_default();
                                    let can_submit = picked_tpl.is_some()
                                        && start_allowed.is_ok()
                                        && chosen_gpu.is_some()
                                        && pod_name_err.is_none()
                                        && modal_missing_secrets.is_empty();
                                    if let Some(ref pv) = restart_pod {
                                        let target_pid = pv.pod.id.clone();
                                        <button
                                            type="button"
                                            class="btn"
                                            disabled=(!can_submit)
                                            @click=$(async |_e| {
                                                modal.set(submit_close_modal.clone());
                                                let res = start_pod_proc(target_pid.clone(), chosen_gpu_id.clone()).await;
                                                if res.is_ok() {
                                                    open_card.set(target_pid.clone());
                                                    toast.set(Some(res.unwrap()));
                                                } else {
                                                    toast.set(Some(res.unwrap_err()));
                                                }
                                            })
                                        >
                                            "Start again"
                                        </button>
                                    } else {
                                        let deploy_tpl = picked_tpl_id.clone();
                                        let deploy_name = effective_pod_name.clone();
                                        <button
                                            type="button"
                                            class="btn"
                                            disabled=(!can_submit)
                                            @click=$(async |_e| {
                                                modal.set(submit_close_modal.clone());
                                                let res = deploy_pod_proc(
                                                    deploy_tpl.clone(),
                                                    deploy_name.clone(),
                                                    chosen_gpu_id.clone(),
                                                ).await;
                                                if res.is_ok() {
                                                    open_card.set(deploy_name.clone());
                                                    toast.set(Some(res.unwrap()));
                                                } else {
                                                    toast.set(Some(res.unwrap_err()));
                                                }
                                            })
                                        >
                                            "Deploy pod"
                                        </button>
                                    }
                                </div>
                            </div>
                        </div>
                    }

                    if let Some(ref pv) = del_target {
                        let pid = pv.pod.id.clone();
                        let bk_txt = pv
                            .last_backup_bytes
                            .map(format_bytes_short)
                            .unwrap_or_else(|| "no saved files".to_owned());
                        let folders = if pv.template.user_folders.is_empty() {
                            "no folders".to_owned()
                        } else {
                            pv.template.user_folders.join(", ")
                        };
                        <div class="modal-backdrop">
                            <div class="dlg narrow" role="dialog" aria-modal="true" aria-labelledby="del-pod-h">
                                trash_icon()
                                <h2 id="del-pod-h">"Delete pod " (pid.clone()) "?"</h2>
                                <p class="dlg-body">
                                    "This removes the pod and its saved files on this computer ("
                                    <b>(bk_txt)</b>
                                    " from "
                                    (folders)
                                    "). The "
                                    <b>(pv.template.name.clone())</b>
                                    " template stays, so you can deploy a fresh pod any time. This can't be undone."
                                </p>
                                <div class="dlg-foot">
                                    <button
                                        type="button"
                                        class="btn soft"
                                        @click=$(|_e| delete_pod.set("".to_owned()))
                                    >
                                        "Cancel"
                                    </button>
                                    <button
                                        type="button"
                                        class="btn danger"
                                        @click=$(async |_e| {
                                            let res = delete_pod_proc(pid.clone()).await;
                                            delete_pod.set("".to_owned());
                                            if res.is_ok() {
                                                toast.set(Some(res.unwrap()));
                                            } else {
                                                toast.set(Some(res.unwrap_err()));
                                            }
                                        })
                                    >
                                        "Delete pod"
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
async fn active_pod_card(
    cx: &Cx,
    pv: PodView,
    card: CardState,
    open_card: Signal<String>,
    tech_card: Signal<String>,
    toast: Signal<Option<String>>,
) -> Result<impl View> {
    let is_open = card.open;
    let is_tech_open = card.tech_open;
    let pod_host = card.pod_host;
    let sess = pv.active_session.clone().unwrap();
    let pid = pv.pod.id.clone();
    let tid = pv.template.id.clone();
    let local_port = pv.pod.local_port.or(pv.template.contract.local_port);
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
    let rem_secs: u64 = pv
        .typical_phases_secs
        .iter()
        .skip(current_step_idx)
        .sum::<u64>()
        .saturating_sub(phase_elapsed.min(pv.typical_phases_secs[current_step_idx]));
    let left_mins = (rem_secs + 30) / 60;

    let idle_secs = (now - sess.last_use_at).num_seconds().max(0);
    let idle_left_secs = ((pv.template.idle_minutes as i64) * 60 - idle_secs).max(0);

    let users_label = if pv.leases.is_empty() {
        if sess.state.is_preparing() {
            format!("{} waiting", sess.initiator)
        } else {
            sess.initiator.clone()
        }
    } else {
        pv.leases
            .iter()
            .map(|l| l.owner.clone())
            .collect::<Vec<_>>()
            .join(" + ")
    };

    let rule_label = if let Some(lease) = pv.leases.first() {
        format!("Paused ({} lease)", lease.owner)
    } else if let Some(ext) = sess.extended_until
        && ext > now
    {
        let mins = ((ext - now).num_minutes()).max(1);
        format!("Extended ({mins}m)")
    } else {
        format!("In {} if idle", format_duration_secs(idle_left_secs))
    };

    let cap = pv.template.budget_per_session.max(1.0);
    let cap_pct = ((sess.spent_cu / cap) * 100.0).clamp(0.0, 100.0);
    let cap_rem_secs = pv
        .rate_cu_h
        .filter(|r| *r > 0.0)
        .map(|r| (((cap - sess.spent_cu).max(0.0) / r) * 3600.0).round() as i64);
    let rate_label = rate_text(pv.rate_cu_h, "cr/h");
    let backup_summary = if pv.template.user_folders.is_empty() {
        "No user folders configured".to_owned()
    } else {
        format!(
            "{} ({})",
            pv.template.user_folders.join(", "),
            format_backup_label(pv.last_backup_at, pv.last_backup_bytes)
        )
    };

    Ok(view! {
        <div class=(card_cls)>
            <div class="m-head">
                template_icon(icon: pv.template.icon.clone(), tint: pv.template.tint.clone())
                <div class="m-title">
                    <div class="m-title-row">
                        <b>(pid.clone())</b>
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
                    <div class="m-desc">(pv.template.name.clone()) " · " (pv.template.description.clone())</div>
                </div>
                <div class="m-cost">
                    <b>(format!("{:.1}", sess.spent_cu)) " cr"</b>
                    <small>(rate_label.clone())</small>
                </div>
            </div>

            match sess.state {
                SessionState::Ready | SessionState::Idle => {
                    <div class="m-strip">
                        <div class="m-kv">
                            <span>"Open at"</span>
                            if let Some(port) = local_port {
                                let addr = format!("{pod_host}:{port}");
                                let copied_msg = format!("Copied {pod_host}:{port}");
                                <span class="inline-act">
                                    <button
                                        type="button"
                                        class="mini-copy"
                                        data-copy=(addr)
                                        @click=$(|_e| {
                                            toast.set(Some(copied_msg.clone()));
                                        })
                                    >
                                        (pod_host.clone()) ":" (port)
                                    </button>
                                </span>
                            } else {
                                <strong>"cm ssh " (pid.clone())</strong>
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
                    if let Some(ref u) = pv.usage {
                        let as_of = u.sampled_at.with_timezone(&chrono::Local).format("%H:%M").to_string();
                        <div class="meters" title=(format!("Read from the VM at {as_of}; updates every minute."))>
                            #[key(m.label)]
                            for m in usage_meters(u) {
                                <div class="meter">
                                    <span class="meter-label">(m.label)</span>
                                    <b class="meter-pct">(format!("{:.0}", m.pct)) <small>"%"</small></b>
                                    <div class="meter-bar">
                                        <i style=(format!("width:{:.1}%;background:{}", m.pct.max(1.5), m.color))></i>
                                    </div>
                                    <span class="meter-sub">(m.detail.clone())</span>
                                </div>
                            }
                        </div>
                    }
                    <div class="m-foot">
                        if let Some(port) = local_port
                            && pv.template.contract.service.as_str() == "comfyui"
                        {
                            let url = format!("http://{pod_host}:{port}");
                            <a class="btn small" href=(url) target="_blank" rel="noreferrer">
                                "Open"
                            </a>
                        }
                        let pid_ext = pid.clone();
                        <button
                            type="button"
                            class="btn soft small"
                            @click=$(async |_e| {
                                let msg = extend_machine_proc(pid_ext.clone()).await;
                                toast.set(Some(msg));
                            })
                        >
                            "Keep +1h"
                        </button>
                        if !pv.template.user_folders.is_empty() {
                            let pid_bk = pid.clone();
                            <button
                                type="button"
                                class="btn soft small"
                                @click=$(async |_e| {
                                    let res = backup_now_proc(pid_bk.clone()).await;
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
                        let pid_stop = pid.clone();
                        <button
                            type="button"
                            class="btn quiet-danger"
                            @click=$(async |_e| {
                                let msg = stop_machine_proc(pid_stop.clone()).await;
                                open_card.set("".to_owned());
                                toast.set(Some(msg));
                            })
                        >
                            "Turn off"
                        </button>
                        let pid_det = pid.clone();
                        <button
                            type="button"
                            class="toggle-det"
                            aria-expanded=(if is_open { "true" } else { "false" })
                            @click=$(|_e| {
                                if is_open {
                                    open_card.set("".to_owned());
                                } else {
                                    open_card.set(pid_det.clone());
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
                                let typ = pv.typical_phases_secs[idx].max(1);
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
                        if let Some(port) = local_port {
                            <span class="muted" style="font-size:13px">
                                "Will be at "
                                <span class="mini-copy">(pod_host.clone()) ":" (port)</span>
                            </span>
                        }
                        let pid_cancel = pid.clone();
                        <button
                            type="button"
                            class="btn soft small"
                            @click=$(async |_e| {
                                let msg = stop_machine_proc(pid_cancel.clone()).await;
                                open_card.set("".to_owned());
                                toast.set(Some(msg));
                            })
                        >
                            "Cancel"
                        </button>
                        let pid_det = pid.clone();
                        <button
                            type="button"
                            class="toggle-det"
                            aria-expanded=(if is_open { "true" } else { "false" })
                            @click=$(|_e| {
                                if is_open {
                                    open_card.set("".to_owned());
                                } else {
                                    open_card.set(pid_det.clone());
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
                                        "This run's budget (" (format!("{:.1}", sess.spent_cu)) " of " (format!("{:.0}", cap)) " credits)"
                                    </span>
                                    <div class="track" style="margin:6px 0 4px;background:#fff">
                                        <span style=(format!("width:{cap_pct:.1}%;background:var(--warm)"))></span>
                                    </div>
                                    if let Some(secs) = cap_rem_secs {
                                        <b>"~" (format_duration_secs(secs)) " remaining before cap"</b>
                                    }
                                </div>
                                <div class="det-box">
                                    <span>"Saved files on this computer"</span>
                                    <b>(backup_summary)</b>
                                </div>
                            </div>
                            <div style="display:flex;justify-content:space-between;align-items:center;gap:10px;flex-wrap:wrap">
                                <span>
                                    "From template "
                                    <a class="link" href=(href!(crate::templates::page).query([("id", tid.as_str()), ("edit", "1")]))>
                                        (pv.template.name.clone())
                                    </a>
                                    " · "
                                    <b>(sess.gpu.friendly_label()) " (" (sess.gpu.display_name()) ")"</b>
                                </span>
                                let pid_tech = pid.clone();
                                <button
                                    type="button"
                                    class="link"
                                    @click=$(|_e| {
                                        if is_tech_open {
                                            tech_card.set("".to_owned());
                                        } else {
                                            tech_card.set(pid_tech.clone());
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
                                        " (" (rate_label.clone()) ")"
                                        if let (Some(lp), Some(vp)) = (local_port, pv.template.contract.vm_port) {
                                            " · Bridged " <b>"localhost:" (lp) " → vm:" (vp)</b>
                                        }
                                        if let Some(ref health) = pv.template.contract.health {
                                            " · Health " <b>(health.clone())</b>
                                        }
                                    </div>
                                    <pre>
                                        if pv.recent_logs.is_empty() {
                                            "No log lines recorded yet."
                                        } else {
                                            (pv.recent_logs.join("\n"))
                                        }
                                    </pre>
                                    <div class="cmds">
                                        <button type="button" class="cmd" data-copy=(format!("cm status {} --json", pid))>"cm status " (pid.clone()) " --json"</button>
                                        <button type="button" class="cmd" data-copy=(format!("cm logs {} -f", pid))>"cm logs " (pid.clone()) " -f"</button>
                                        <button type="button" class="cmd" data-copy=(format!("cm pod stop {}", pid))>"cm pod stop " (pid.clone())</button>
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
                                    <span>"Allocated VM"</span>
                                    <b>(sess.gpu.display_name()) " (" (sess.gpu.friendly_label()) ")"</b>
                                </div>
                            </div>
                            if !pv.recent_logs.is_empty() {
                                <div class="tech">
                                    <pre>(pv.recent_logs.join("\n"))</pre>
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
            format!("Last backup: {rel} ({})", format_bytes_short(bytes))
        }
        _ => "No backup yet".to_owned(),
    }
}

#[procedure]
pub async fn deploy_pod_proc(
    cx: &Cx,
    template_id: String,
    pod_name: String,
    gpu: String,
) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let gpu = GpuTier::parse(&gpu);
    let name_opt = if pod_name.trim().is_empty() {
        None
    } else {
        Some(pod_name.trim())
    };
    match mgr
        .deploy_pod(&template_id, name_opt, gpu, "You", None, 3600, false)
        .await
    {
        Ok((pod, _)) => Ok(Ok(format!("Deploying pod {}.", pod.id))),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn start_pod_proc(
    cx: &Cx,
    pod_id: String,
    gpu: String,
) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let gpu = GpuTier::parse(&gpu);
    match mgr
        .start_pod(&pod_id, "You", gpu, None, 3600, false)
        .await
    {
        Ok(_) => Ok(Ok(format!("Starting pod {pod_id}."))),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn delete_pod_proc(cx: &Cx, pod_id: String) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.delete_pod(&pod_id) {
        Ok(()) => Ok(Ok(format!("Pod {pod_id} deleted."))),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn stop_machine_proc(cx: &Cx, pod_id: String) -> Result<String> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr
        .stop_pod(&pod_id, "Stopped from dashboard", EventKind::You)
        .await
    {
        Ok(_) => Ok(format!("{pod_id} turned off. Files saved; start it again any time.")),
        Err(e) => Ok(format!("Could not stop {pod_id}: {e}")),
    }
}

#[procedure]
pub async fn extend_machine_proc(cx: &Cx, pod_id: String) -> Result<String> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.extend_session(&pod_id, 60) {
        Ok(_) => Ok(format!("{pod_id} stays on for at least one more hour.")),
        Err(e) => Ok(format!("Could not extend {pod_id}: {e}")),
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
/// One resource meter of a running pod: a percentage, a bar and the
/// absolute figures underneath.
struct UsageMeter {
    label: &'static str,
    pct: f64,
    detail: String,
    color: &'static str,
}

/// Meters in a fixed order: compute first (GPU, CPU), then memory, then disk.
fn usage_meters(u: &VmUsage) -> Vec<UsageMeter> {
    let gb = |mb: u64| mb as f64 / 1024.0;
    let pct = |used: u64, total: u64| {
        if total == 0 {
            0.0
        } else {
            (used as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
        }
    };
    // Loads are not warnings when high; capacity turns warm, then red.
    let capacity = |p: f64| {
        if p >= 90.0 {
            "var(--red)"
        } else if p >= 75.0 {
            "var(--warm)"
        } else {
            "var(--sage)"
        }
    };
    let mut out = Vec::new();
    if let Some(util) = u.gpu_util_pct {
        out.push(UsageMeter {
            label: "GPU",
            pct: f64::from(util.min(100)),
            detail: u
                .gpu_name
                .trim_start_matches("NVIDIA ")
                .trim()
                .to_owned(),
            color: "var(--blue)",
        });
    }
    if u.vram_total_mb > 0 {
        let p = pct(u.vram_used_mb, u.vram_total_mb);
        out.push(UsageMeter {
            label: "VRAM",
            pct: p,
            detail: format!("{:.1} / {:.0} GB", gb(u.vram_used_mb), gb(u.vram_total_mb)),
            color: capacity(p),
        });
    }
    if let Some(cpu) = u.cpu_util_pct {
        out.push(UsageMeter {
            label: "CPU",
            pct: f64::from(cpu.min(100)),
            detail: format!("{} vCPUs", u.vcpus),
            color: "var(--blue)",
        });
    }
    let p = pct(u.ram_used_mb, u.ram_total_mb);
    out.push(UsageMeter {
        label: "RAM",
        pct: p,
        detail: format!("{:.1} / {:.0} GB", gb(u.ram_used_mb), gb(u.ram_total_mb)),
        color: capacity(p),
    });
    let p = pct(u.disk_used_mb, u.disk_total_mb);
    out.push(UsageMeter {
        label: "Disk",
        pct: p,
        detail: format!("{:.0} / {:.0} GB", gb(u.disk_used_mb), gb(u.disk_total_mb)),
        color: capacity(p),
    });
    out
}

/// What the start dialog shows about the selected GPU.
struct GpuDetail {
    chip: String,
    vram: String,
    ram: String,
    vcpus: String,
    disk: String,
    rate: String,
    source: String,
    note: Option<String>,
}

fn gpu_detail(gpu: GpuTier, measurements: &[GpuMeasurement], rates: &[GpuRate]) -> GpuDetail {
    let measured = measurements.iter().find(|m| m.gpu == gpu);
    let unknown = || "—".to_owned();
    let gb = |mb: u64| format!("{:.0} GB", mb as f64 / 1024.0);
    let source = match measured {
        Some(m) => format!(
            "Measured on a {} VM on {}.",
            gpu.display_name(),
            m.measured_at.with_timezone(&chrono::Local).format("%b %-d")
        ),
        None => format!(
            "Not measured yet: the manager reads it the first time a pod runs on {}.",
            gpu.display_name()
        ),
    };
    GpuDetail {
        chip: measured
            .map(|m| m.gpu_name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| gpu.display_name().to_owned()),
        vram: measured
            .filter(|m| m.vram_mb > 0)
            .map(|m| gb(m.vram_mb))
            .unwrap_or_else(unknown),
        ram: measured.map(|m| gb(m.ram_mb)).unwrap_or_else(unknown),
        vcpus: measured.map(|m| m.vcpus.to_string()).unwrap_or_else(unknown),
        disk: measured
            .map(|m| format!("{} GB", m.disk_gb))
            .unwrap_or_else(unknown),
        rate: match rate_for(rates, gpu) {
            Some(r) => format!("{} cr/h", format_rate(r)),
            None => unknown(),
        },
        source,
        note: gpu
            .lacks_native_bf16()
            .then(|| "No native bf16: models in bf16 run noticeably slower on this GPU.".to_owned()),
    }
}

fn gpu_options(template: &Template, eligible: Option<&[GpuTier]>) -> Vec<(GpuTier, bool)> {
    template
        .hardware
        .iter()
        .map(|g| (*g, gpu_is_eligible(*g, eligible)))
        .collect()
}
