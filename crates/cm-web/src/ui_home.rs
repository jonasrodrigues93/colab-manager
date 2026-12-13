use std::collections::HashSet;
use std::sync::Arc;

use chrono::{Duration, Utc};
use cm_core::budget::{check_start_allowed, format_duration_secs, format_rate, rate_text};
use cm_core::templates::gpu_is_eligible;
use cm_core::{
    EventKind, GpuMeasurement, GpuRate, GpuTier, PodView, SessionState, SetupPhase, Template,
    VmUsage, rate_for, validate_pod_id,
};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::href;
use topcoat::runtime::{Event, Signal, connected, procedure, record, shard, signal};
use topcoat::view::{View, component, emit, live, view};

use crate::history::event_badge;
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

        crate::calibration::calibration_prompt()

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

            let summary = if active_pods.is_empty() {
                "Nothing is running. Start a stopped pod or deploy a new one from a template."
                    .to_owned()
            } else {
                format!(
                    "{} pods on · spending {} credits/h · {} stopped (free)",
                    active_pods.len(),
                    format_rate(snap.live_rate_cu_h),
                    stopped_pods.len()
                )
            };

            // Daily spend totals for the last 14 days (oldest first), summed
            // over templates — same aggregation as the history chart.
            let daily_totals_14: Vec<f64> = {
                let today = Utc::now().date_naive();
                (0..14)
                    .rev()
                    .map(|offset| {
                        let key = (today - Duration::days(offset))
                            .format("%Y-%m-%d")
                            .to_string();
                        hist.daily_by_template
                            .iter()
                            .filter(|row| row.day == key)
                            .map(|row| row.spent_cu)
                            .sum()
                    })
                    .collect()
            };
            let spark_avg_daily = (daily_totals_14.iter().sum::<f64>() / 14.0).max(0.0);
            let spark_max = daily_totals_14
                .iter()
                .cloned()
                .fold(0.0_f64, f64::max)
                .max(10.0);
            let spark_points = daily_totals_14
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let x = 3.0 + (i as f64) * (132.0 - 6.0) / 13.0;
                    let y = 51.0 - (v / spark_max) * 48.0;
                    format!("{x:.1},{y:.1}")
                })
                .collect::<Vec<_>>()
                .join(" ");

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

                    <div class="ph">
                        <div>
                            <h1>"Dashboard"</h1>
                            <p>(summary)</p>
                        </div>
                        <button
                            type="button"
                            class="btn primary"
                            @click=$(|_e| modal.set(open_deploy_modal.clone()))
                        >
                            "+ Deploy pod"
                        </button>
                    </div>

                    <div class="grid">
                        <div class="col">
                            <div class="card panel">
                                <div class="card-head">
                                    <h2>
                                        "Pods"
                                        <span class="sub">
                                            if !active_pods.is_empty() {
                                                (active_pods.len()) " pods on"
                                            }
                                        </span>
                                    </h2>
                                    <span class="muted" style="font-size:13px">
                                        if !stopped_pods.is_empty() {
                                            (stopped_pods.len()) " pods stopped"
                                        }
                                    </span>
                                </div>

                                if !has_templates {
                                    <div class="empty">
                                        "No templates registered yet. Create one in "
                                        <a class="link" href=(href!(crate::templates::page))>"Templates"</a>
                                        " or via "
                                        <code>"cm template create"</code>
                                        "."
                                    </div>
                                } else if active_pods.is_empty() {
                                    <div class="empty">
                                        "No pods are running. Start a stopped pod below, or deploy a new one from a template."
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

                                if !stopped_pods.is_empty() {
                                    <div class="grp">
                                        "Stopped pods "
                                        <span>"· free while off, files kept on this computer"</span>
                                    </div>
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
                                            let restart_modal = PodModal {
                                                open: true,
                                                mode: "restart".to_owned(),
                                                template: String::new(),
                                                pod_id: pid.clone(),
                                                gpu: pref_gpu.as_str().to_owned(),
                                                pod_name: String::new(),
                                                name_touched: false,
                                            };
                                            <article class="pod is-off">
                                                <div class="pod-head">
                                                    template_icon_sm(icon: pv.template.icon.clone(), tint: pv.template.tint.clone())
                                                    <div class="pod-title">
                                                        <div class="pod-name">
                                                            <b>(pv.pod.id.clone())</b>
                                                            <span class="pill gpu">(pref_gpu.display_name())</span>
                                                            if lost {
                                                                <span class="warn-line">"Ended by Colab"</span>
                                                            }
                                                            if !pod_missing.is_empty() {
                                                                <span class="warn-line">
                                                                    "Needs "
                                                                    <b>(pod_missing.join(", "))</b>
                                                                    " "
                                                                    <a class="link" href=(href!(crate::secrets::page))>"Add secret"</a>
                                                                </span>
                                                            }
                                                        </div>
                                                        <div class="pod-sub">
                                                            (pv.template.name.clone()) " · " (pref_gpu.display_name()) " · "
                                                            <b>(backup_txt)</b>
                                                            " saved · last run " (last_txt)
                                                        </div>
                                                    </div>
                                                    <div class="off-side">
                                                        <span class="off-hint">
                                                            "~" (ready_m) " min · " (rate_text(rate_for(&gpu_rates, pref_gpu), "cr/h"))
                                                        </span>
                                                        <button
                                                            type="button"
                                                            class="btn ghost sm"
                                                            disabled=(!startable)
                                                            title=(if startable { "" } else { "No supported GPU is available on your Colab account" })
                                                            @click=$(|_e| modal.set(restart_modal.clone()))
                                                        >
                                                            play_icon()
                                                            "Start"
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="icon-btn"
                                                            title="Delete pod and its saved files"
                                                            aria-label=(format!("Delete {}", pv.pod.id))
                                                            @click=$(|_e| delete_pod.set(pid_del.clone()))
                                                        >
                                                            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M6 6l12 12M18 6L6 18"></path></svg>
                                                        </button>
                                                    </div>
                                                </div>
                                            </article>
                                        }
                                }
                            </div>
                        </div>

                        <div class="col">
                            usage_card(
                                month_spent_cu: snap.month_spent_cu,
                                prev_month_spent_cu: hist.prev_month_spent_cu,
                                today_spent_cu: snap.today_spent_cu,
                                yesterday_spent_cu: hist.yesterday_spent_cu,
                                avg_daily_spent_cu: spark_avg_daily,
                                spark_points: spark_points.clone(),
                            )

                            <div class="card panel">
                                <div class="card-head">
                                    <h2>"Activity"</h2>
                                    <a class="link quiet" href=(href!(crate::history::page))>"View all →"</a>
                                </div>
                                <div class="ev-mini">
                                    if hist.events.is_empty() {
                                        <span class="muted" style="display:block;padding:2px 20px 16px;font-size:13px">"No events recorded yet."</span>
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
async fn usage_card(
    cx: &Cx,
    month_spent_cu: f64,
    prev_month_spent_cu: f64,
    today_spent_cu: f64,
    yesterday_spent_cu: f64,
    avg_daily_spent_cu: f64,
    spark_points: String,
) -> Result<impl View> {
    let usage_period = signal(cx, || "month".to_owned());
    let cur_mode = usage_period.get();
    let is_day = cur_mode == "day";
    let (total, prev) = if is_day {
        (today_spent_cu, yesterday_spent_cu)
    } else {
        (month_spent_cu, prev_month_spent_cu)
    };
    let delta_pct = if prev > 0.0 {
        Some((total - prev) / prev * 100.0)
    } else {
        None
    };

    Ok(view! {
        <div class="card usage-card">
            <div class="usage-top">
                <div>
                    <div class="seg usage-seg" role="group" aria-label="Spend period">
                        <button
                            type="button"
                            aria-pressed=(if is_day { "true" } else { "false" })
                            @click=$(|_e| usage_period.set("day".to_owned()))
                        >
                            "Day"
                        </button>
                        <button
                            type="button"
                            aria-pressed=(if is_day { "false" } else { "true" })
                            @click=$(|_e| usage_period.set("month".to_owned()))
                        >
                            "Month"
                        </button>
                    </div>
                    <div class="usage-big">(format!("{total:.1}"))<small>" cr"</small></div>
                    <span class="usage-delta">
                        if let Some(pct) = delta_pct {
                            <b class=(if pct < 0.0 { "down" } else { "up" })>
                                (format!("{} {:.1}%", if pct < 0.0 { "↓" } else { "↑" }, pct.abs()))
                            </b>
                            <span class="vs">
                                "vs prev " (if is_day { "day" } else { "month" })
                            </span>
                        }
                    </span>
                </div>
                <svg id="us-spark" viewBox="0 0 132 54" preserveAspectRatio="none" role="img" aria-label="Credits used per day, last 14 days">
                    <polyline points=(spark_points) fill="none" stroke="var(--red)" stroke-width="1.8" stroke-linejoin="round" stroke-linecap="round"></polyline>
                </svg>
            </div>
            <div class="usage-foot">
                <span>
                    if is_day {
                        "Yesterday "
                        <b>(format!("{yesterday_spent_cu:.1} cr"))</b>
                        " · month "
                        <b>(format!("{month_spent_cu:.1} cr"))</b>
                    } else {
                        "Today "
                        <b>(format!("{today_spent_cu:.1} cr"))</b>
                        " · avg "
                        <b>(format!("{avg_daily_spent_cu:.1} cr/day"))</b>
                    }
                </span>
                <a class="link quiet" href=(href!(crate::history::page))>"Full history →"</a>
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
    let pod_state_cls = match sess.state {
        SessionState::Ready | SessionState::Idle => "is-on",
        SessionState::Creating | SessionState::Setup => "is-prep",
        SessionState::Stopping => "is-stopping",
        _ => "",
    };
    let pod_cls = if pod_state_cls.is_empty() {
        if is_open {
            "pod open".to_owned()
        } else {
            "pod".to_owned()
        }
    } else if is_open {
        format!("pod {pod_state_cls} open")
    } else {
        format!("pod {pod_state_cls}")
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
        <article class=(pod_cls)>
            <div class="pod-head">
                template_icon(icon: pv.template.icon.clone(), tint: pv.template.tint.clone())
                <div class="pod-title">
                    <div class="pod-name">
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
                    <div class="pod-sub">(pv.template.name.clone()) " · " (pv.template.description.clone())</div>
                </div>
                if sess.state == SessionState::Stopping {
                    <div class="pod-cost">
                        <b>(format!("{:.1}", sess.spent_cu)) " cr"</b>
                        <small>(rate_label.clone())</small>
                    </div>
                } else {
                    let pid_stop = pid.clone();
                    let stop_title = if sess.state.is_preparing() {
                        "Cancel start"
                    } else {
                        "Turn off pod"
                    };
                    let stop_label = if sess.state.is_preparing() {
                        format!("Cancel start of {pid}")
                    } else {
                        format!("Turn off {pid}")
                    };
                    <button
                        type="button"
                        class="pod-stop"
                        title=(stop_title)
                        aria-label=(stop_label)
                        @click=$(async |_e| {
                            let msg = stop_machine_proc(pid_stop.clone()).await;
                            open_card.set("".to_owned());
                            toast.set(Some(msg));
                        })
                    >
                        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"><path d="M12 3v8"></path><path d="M6.3 6.5a8 8 0 1 0 11.4 0"></path></svg>
                    </button>
                }
            </div>

            match sess.state {
                SessionState::Ready | SessionState::Idle => {
                    <div class="pod-meta">
                        <span class="addrwrap">
                            if let Some(port) = local_port
                                && pv.template.contract.service.as_str() == "comfyui"
                            {
                                let url = format!("http://{pod_host}:{port}");
                                <a class="btn primary sm open-btn" href=(url) target="_blank" rel="noreferrer">
                                    "Open"
                                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M7 17L17 7M9.5 7H17v7.5"></path></svg>
                                </a>
                            }
                            if let Some(port) = local_port {
                                let addr = format!("{pod_host}:{port}");
                                let copied_msg = format!("Copied {pod_host}:{port}");
                                <button
                                    type="button"
                                    class="addr"
                                    data-copy=(addr)
                                    @click=$(|_e| {
                                        toast.set(Some(copied_msg.clone()));
                                    })
                                >
                                    (pod_host.clone()) ":" (port)
                                </button>
                            } else {
                                <b>"cm ssh " (pid.clone())</b>
                            }
                        </span>
                        <span>(users_label.clone())</span>
                        <span>(rule_label)</span>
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
                    <div class="pod-foot">
                        <div class="budget">
                            <span>
                                <b>(format!("{:.1} cr", sess.spent_cu))</b>
                                " of " (format!("{:.0}", cap)) " cr budget"
                            </span>
                            <div class="track">
                                <span style=(format!("width:{cap_pct:.1}%;background:{}", if cap_pct >= 80.0 { "var(--amber)" } else { "var(--ink)" }))></span>
                            </div>
                            <span class="pod-rate">(rate_label.clone())</span>
                        </div>
                        <div class="acts">
                            let pid_det = pid.clone();
                            <button
                                type="button"
                                class="toggle"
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
                    </div>
                }
                SessionState::Creating | SessionState::Setup => {
                    <div class="pod-meta">
                        if let Some(port) = local_port {
                            let addr = format!("{pod_host}:{port}");
                            let copied_msg = format!("Copied {pod_host}:{port}");
                            <button
                                type="button"
                                class="addr"
                                data-copy=(addr)
                                @click=$(|_e| {
                                    toast.set(Some(copied_msg.clone()));
                                })
                            >
                                (pod_host.clone()) ":" (port)
                            </button>
                        } else {
                            <b>"cm ssh " (pid.clone())</b>
                        }
                        <span>"Waiting: " <b>(users_label.clone())</b></span>
                        <span>"Turns off after " (pv.template.idle_minutes) " min idle, once ready"</span>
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
                                <div class="track">
                                    <i style=(format!("width:{pct:.0}%"))></i>
                                </div>
                                <span>(idx + 1) ". " (phase.label())</span>
                            </div>
                        }
                    </div>
                    let eta = if left_mins < 1 {
                        "almost ready".to_owned()
                    } else {
                        format!("~{left_mins} min left")
                    };
                    <div class="pod-foot">
                        <div class="budget">
                            "Step " (current_step_idx + 1) " of 4: " (current_phase.label()) " · "
                            <b style="color:var(--accent-2)">(eta)</b>
                            <span class="pod-rate">
                                " · " <b>(format!("{:.1} cr", sess.spent_cu))</b> " · " (rate_label.clone())
                            </span>
                        </div>
                        <div class="acts">
                            let pid_det = pid.clone();
                            <button
                                type="button"
                                class="toggle"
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
                                <div class="acts" style="margin-left:0">
                                    let pid_ext = pid.clone();
                                    <button
                                        type="button"
                                        class="btn ghost sm"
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
                                            class="btn ghost sm"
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
                                </div>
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
        </article>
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
    match mgr.start_pod(&pod_id, "You", gpu, None, 3600, false).await {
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
        Ok(_) => Ok(format!(
            "{pod_id} turned off. Files saved; start it again any time."
        )),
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
            detail: u.gpu_name.trim_start_matches("NVIDIA ").trim().to_owned(),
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
            "Not measured yet: calibrate it in Settings, or it is read the first time a pod runs on {}.",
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
        vcpus: measured
            .map(|m| m.vcpus.to_string())
            .unwrap_or_else(unknown),
        disk: measured
            .map(|m| format!("{} GB", m.disk_gb))
            .unwrap_or_else(unknown),
        rate: match rate_for(rates, gpu) {
            Some(r) => format!("{} cr/h", format_rate(r)),
            None => unknown(),
        },
        source,
        note: if gpu.is_tpu() {
            Some(format!(
                "TPU with {} GB HBM. The VM probe reads no GPU (nvidia-smi is \
                 absent), so TPU utilisation is not shown and busy work does \
                 not count as activity — bridge traffic does.",
                gpu.hbm_gb().unwrap_or_default()
            ))
        } else if gpu.lacks_native_bf16() {
            Some("No native bf16: models in bf16 run noticeably slower on this GPU.".to_owned())
        } else {
            None
        },
    }
}

fn gpu_options(template: &Template, eligible: Option<&[GpuTier]>) -> Vec<(GpuTier, bool)> {
    template
        .hardware
        .iter()
        .map(|g| (*g, gpu_is_eligible(*g, eligible)))
        .collect()
}
