use std::sync::Arc;

use chrono::{Local, Timelike, Utc};
use cm_core::budget::{check_start_allowed, format_duration_secs, format_rate};
use cm_core::{EventKind, SessionState, SetupPhase, TemplateView};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::runtime::{Event, Signal, connected, procedure, record, shard, signal};
use topcoat::view::{View, component, emit, live, view};

use crate::manager::ManagerState;
use crate::ui_icons::{chevron, template_icon};

#[record]
#[derive(Clone)]
struct HomeViewArgs {
    open: String,
    tech: String,
    dialog_open: bool,
    picked: String,
}

#[component]
pub async fn home_page(cx: &Cx) -> Result<impl View> {
    let open_card = signal(cx, String::new);
    let tech_card = signal(cx, String::new);
    let dialog_open = signal(cx, || false);
    let picked = signal(cx, String::new);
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
async fn home_live(
    cx: &Cx,
    args: HomeViewArgs,
    open_card: Signal<String>,
    tech_card: Signal<String>,
    dialog_open: Signal<bool>,
    picked: Signal<String>,
    toast: Signal<Option<String>>,
) -> Result<impl View> {
    let cur_open = args.open;
    let cur_tech = args.tech;
    let is_dialog_open = args.dialog_open;
    let cur_picked = args.picked;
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
            let local_now = Local::now();
            let part_of_day = match local_now.hour() {
                5..=11 => "morning",
                12..=17 => "afternoon",
                _ => "evening",
            };
            let greeting = format!("{} {}", local_now.format("%A"), part_of_day);
            let gauge_pct = ((snap.today_spent_cu / snap.limits.daily_limit_cu) * 100.0)
                .clamp(0.0, 100.0);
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
            let start_allowed = check_start_allowed(
                snap.balance_cu,
                snap.today_spent_cu,
                snap.month_spent_cu,
                snap.limits,
            );

            let token = emit! {
                <section aria-labelledby="headline">
                    <p class="hello">(greeting)</p>
                    <h1 class="headline" id="headline">
                        if let Some(bal) = snap.balance_cu {
                            "You have "
                            <em>(bal.floor() as i64) " credits"</em>
                            ". "
                            if let Some(hours) = snap.forecast_hours {
                                if hours >= 48.0 {
                                    "That's about " ((hours / 24.0).round() as i64) " days at the current pace."
                                } else {
                                    "That's about " (hours.round().max(1.0) as i64) " hours at the current pace."
                                }
                            } else {
                                "Nothing is on, so nothing is being spent."
                            }
                        } else {
                            "Colab credits "
                            <em>"unavailable"</em>
                            "."
                        }
                    </h1>
                    if !snap.auth_authenticated {
                        auth_card(toast: toast.clone())
                    } else if snap.balance_cu.is_none() {
                        <div class="tipbox" style="margin-top:16px">
                            <div>
                                <b>"Could not read credits from `colab usage`. "</b>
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

                    <div class="gauge" aria-hidden="true">
                        <span style=(format!("width:{gauge_pct:.1}%"))></span>
                    </div>
                    <div class="gauge-cap">
                        <span>
                            if snap.live_rate_cu_h > 0.0 {
                                "Spending "
                                <b>(format_rate(snap.live_rate_cu_h))</b>
                                " credits an hour right now"
                            } else {
                                "Nothing is spending credits"
                            }
                        </span>
                        <span>
                            "Today "
                            <b>(format!("{:.1}", snap.today_spent_cu))</b>
                            " of your "
                            (format!("{:.0}", snap.limits.daily_limit_cu))
                            "-credit daily limit"
                            " · "
                            if let Some(m_lim) = snap.monthly_limit_cu {
                                "This month: " (format!("{:.1}", snap.month_spent_cu)) " / " (format!("{m_lim:.0}")) " credits"
                            } else {
                                "This month: " (format!("{:.1}", snap.month_spent_cu)) " credits"
                            }
                        </span>
                    </div>

                    <div class="sec">
                        <h2>"Running now"</h2>
                        if has_templates {
                            <button
                                type="button"
                                class="btn"
                                @click=$(|_e| {
                                    picked.set("".to_owned());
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
                                "No templates registered yet. Agents create templates via "
                                <code>"cm template create"</code>
                                " or YAML files in "
                                <code>"~/.config/colab-manager/templates/"</code>
                                "."
                            </div>
                        } else if active_views.is_empty() {
                            <div class="card empty">
                                "Nothing is on right now. Machines only cost credits while they are on."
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

                    <div class="off-list">
                        #[key(tv.template.id)]
                        for tv in &off_views {
                            let tid = tv.template.id.clone();
                            <div class="off">
                                template_icon(icon: tv.template.icon.clone(), tint: tv.template.tint.clone())
                                <span class="txt">
                                    <b>(tv.template.name.clone())</b>
                                    " is off. "
                                    if tv.last_outcome == Some(SessionState::Lost) {
                                        "Ended by Colab. "
                                    }
                                    if let Some(ref last) = tv.last_used_label {
                                        "Last used " (last.clone()) "."
                                    }
                                    if !tv.template.user_folders.is_empty() {
                                        " "
                                        (format_backup_label(tv.last_backup_at, tv.last_backup_bytes))
                                        "."
                                    }
                                </span>
                                <button
                                    type="button"
                                    class="btn soft small"
                                    @click=$(|_e| {
                                        picked.set(tid.clone());
                                        dialog_open.set(true);
                                    })
                                >
                                    "Start"
                                </button>
                            </div>
                        }
                    </div>

                    <p class="safety">
                        <span
                            class=(if snap.watchdog.connected { "dot" } else { "dot warn" })
                            aria-hidden="true"
                        ></span>
                        <span>
                            if snap.watchdog.connected {
                                "Connected"
                                if let Some(ref email) = snap.auth_email {
                                    " as " <b>(email.clone())</b>
                                }
                                ". If this computer goes quiet for 5 minutes, machines turn themselves off."
                            } else {
                                "Watchdog warning: last keepalive failed ("
                                (snap.watchdog.last_error.clone().unwrap_or_else(|| "retrying".into()))
                                ")."
                            }
                        </span>
                        if snap.auth_authenticated {
                            <button
                                type="button"
                                class="link"
                                style="margin-left:auto;font-size:13px"
                                @click=$(async |_e| {
                                    let msg = logout_proc().await;
                                    toast.set(Some(msg));
                                })
                            >
                                "Sign out"
                            </button>
                        }
                    </p>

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
                                                @change=$(|_e| picked.set(tid.clone()))
                                            >
                                            template_icon(icon: tv.template.icon.clone(), tint: tv.template.tint.clone())
                                            <span class="t">
                                                <b>(tv.template.name.clone())</b>
                                                <small>
                                                    if busy { "Already on" } else { (tv.template.description.clone()) }
                                                </small>
                                            </span>
                                            <small>(format_rate(tv.template.primary_hardware().rate_cu_per_hour())) " / hour"</small>
                                        </label>
                                    }
                                </div>

                                match (&picked_tv, &start_allowed) {
                                    (None, _) => {
                                        <div class="estimate">"Everything is already on."</div>
                                    }
                                    (Some(_), Err(err)) => {
                                        <div class="estimate warn">
                                            "Starting is blocked: " (err.to_string()) ". Adjust limits in Settings."
                                        </div>
                                    }
                                    (Some(tv), Ok(())) => {
                                        let r = tv.template.primary_hardware().rate_cu_per_hour();
                                        let total_rate = snap.live_rate_cu_h + r;
                                        let ready_min = tv.template.typical_ready_minutes();
                                        <div class="estimate">
                                            "Costs "
                                            <b>(format_rate(r)) " credits an hour"</b>
                                            " and is usually ready in "
                                            <b>(ready_min) " min"</b>
                                            if let Some(bal) = snap.balance_cu {
                                                let hours = if total_rate > 0.0 { bal / total_rate } else { 0.0 };
                                                ". With it on, your credits last "
                                                if hours >= 48.0 {
                                                    <b>"about " ((hours / 24.0).round() as i64) " days"</b>
                                                } else {
                                                    <b>"about " (hours.round().max(1.0) as i64) " hours"</b>
                                                }
                                            }
                                            ". It turns itself off after "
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
                                    let can_start = picked_tv.is_some() && start_allowed.is_ok();
                                    <button
                                        type="button"
                                        class="btn"
                                        disabled=(!can_start)
                                        @click=$(async |_e| {
                                            dialog_open.set(false);
                                            let res = start_machine_proc(chosen_id.clone()).await;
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
async fn auth_card(cx: &Cx, toast: Signal<Option<String>>) -> Result<impl View> {
    let json_input = signal(cx, String::new);

    Ok(view! {
        <div class="card" style="margin-top:20px;padding:22px 24px">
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
    let sess_opt = tv.active_session.clone();
    let tid = tv.template.id.clone();
    let now = Utc::now();
    let card_cls = if is_open { "card m open" } else { "card m" };

    let total_typical: u64 = tv.typical_phases_secs.iter().sum::<u64>().max(1);
    let current_step_idx = sess_opt
        .as_ref()
        .and_then(|s| s.current_phase)
        .map(|p| p.index())
        .unwrap_or(0);
    let done_secs: u64 = tv.typical_phases_secs.iter().take(current_step_idx).sum();
    let step_elapsed = sess_opt
        .as_ref()
        .and_then(|s| s.phase_started_at)
        .map(|t| (now - t).num_seconds().max(0) as u64)
        .unwrap_or(0);
    let current_cap = tv.typical_phases_secs[current_step_idx];
    let progress_pct =
        (((done_secs + step_elapsed.min(current_cap)) as f64 / total_typical as f64) * 100.0)
            .clamp(4.0, 98.0);
    let left_secs = total_typical.saturating_sub(done_secs + step_elapsed.min(current_cap));
    let left_mins = (left_secs + 30) / 60;

    let idle_limit_secs = (tv.template.idle_minutes as i64) * 60;
    let lease_owners: Vec<String> = tv.leases.iter().map(|l| l.owner.clone()).collect();

    Ok(view! {
        if let Some(sess) = sess_opt {
            let up_secs = (now - sess.started_at).num_seconds();
            let idle_left_secs = (idle_limit_secs - (now - sess.last_use_at).num_seconds()).max(0);
            let users_label = if lease_owners.is_empty() {
                sess.initiator.clone()
            } else {
                format!("{} (lease: {})", sess.initiator, lease_owners.join(", "))
            };
            let rule_label = if !lease_owners.is_empty() {
                format!(
                    "After {} min unused, once leases finish. Or at {:.0} credits.",
                    tv.template.idle_minutes, tv.template.budget_per_session
                )
            } else if let Some(ext) = sess.extended_until.filter(|t| *t > now) {
                let mins = ((ext - now).num_seconds() / 60).max(1);
                format!(
                    "Kept on for {mins} more min. Or at {:.0} credits.",
                    tv.template.budget_per_session
                )
            } else {
                format!(
                    "In {} if nobody uses it. Or at {:.0} credits.",
                    format_duration_secs(idle_left_secs),
                    tv.template.budget_per_session
                )
            };
            <div class=(card_cls)>
            <button
                type="button"
                class="m-row"
                aria-expanded=(if is_open { "true" } else { "false" })
                @click=$(|_e| {
                    if is_open {
                        open_card.set("".to_owned());
                    } else {
                        open_card.set(tid.clone());
                    }
                })
            >
                template_icon(icon: tv.template.icon.clone(), tint: tv.template.tint.clone())
                <span class="m-main">
                    <b>(tv.template.name.clone())</b>
                    match sess.state {
                        SessionState::Ready | SessionState::Idle => {
                            <span class="pill on">
                                <i></i>
                                "Running for " (format_duration_secs(up_secs))
                            </span>
                        }
                        SessionState::Creating | SessionState::Setup => {
                            <span class="pill prep">
                                <i></i>
                                "Getting ready, "
                                if left_mins < 1 {
                                    "almost there"
                                } else {
                                    "about " (left_mins) " min"
                                }
                            </span>
                            <div class="prog">
                                <span style=(format!("width:{progress_pct:.1}%"))></span>
                            </div>
                        }
                        SessionState::Stopping => {
                            <span class="pill stopping">
                                <i></i>
                                "Turning off, saving your files"
                            </span>
                        }
                        _ => {}
                    }
                </span>
                <span class="m-side">
                    <b>(format!("{:.1}", sess.spent_cu)) " credits"</b>
                    if sess.state.is_preparing() { "so far" } else { "this session" }
                </span>
                chevron()
            </button>

            <div class="more">
                <div>
                    <div class="det">
                    match sess.state {
                        SessionState::Ready | SessionState::Idle => {
                            <div class="line mob-only">
                                <span>"This session"</span>
                                <span>(format!("{:.1}", sess.spent_cu)) " credits"</span>
                            </div>
                            <div class="line">
                                <span>"Open it at"</span>
                                if let Some(port) = tv.template.contract.local_port {
                                    let addr = format!("localhost:{port}");
                                    let copied_msg = format!("Copied localhost:{port}");
                                    <button
                                        type="button"
                                        class="code"
                                        data-copy=(addr)
                                        @click=$(|_e| {
                                            toast.set(Some(copied_msg.clone()));
                                        })
                                    >
                                        "localhost:" (port)
                                    </button>
                                } else {
                                    <span>"From the terminal: " <b>"cm ssh " (tid.clone())</b></span>
                                }
                            </div>
                            <div class="line">
                                <span>"Who's using it"</span>
                                <span>(users_label)</span>
                            </div>
                            <div class="line">
                                <span>"Turns itself off"</span>
                                <span>(rule_label)</span>
                            </div>
                            if !tv.template.user_folders.is_empty() {
                                <div class="line">
                                    <span>"Backup"</span>
                                    <span>(format_backup_label(tv.last_backup_at, tv.last_backup_bytes))</span>
                                </div>
                            }
                            <div class="acts">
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
                                    "Keep on 1 more hour"
                                </button>
                                let tid_stop = tid.clone();
                                <button
                                    type="button"
                                    class="btn quiet-danger small"
                                    @click=$(async |_e| {
                                        let msg = stop_machine_proc(tid_stop.clone()).await;
                                        open_card.set("".to_owned());
                                        toast.set(Some(msg));
                                    })
                                >
                                    "Turn off"
                                </button>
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
                                    if is_tech_open { "Hide details" } else { "Technical details" }
                                </button>
                            </div>
                            if is_tech_open {
                                <div class="tech">
                                    <div>
                                        "Running on "
                                        <b>(sess.gpu.display_name())</b>
                                        " (" (format_rate(sess.gpu.rate_cu_per_hour())) " credits/h)"
                                        if let (Some(lp), Some(vp)) = (tv.template.contract.local_port, tv.template.contract.vm_port) {
                                            ", bridged localhost:" (lp) " -> machine port " (vp)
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
                                        <span class="cmd" data-copy=(format!("cm status {} --json", tid))>"cm status " (tid.clone()) " --json"</span>
                                        <span class="cmd" data-copy=(format!("cm logs {} -f", tid))>"cm logs " (tid.clone()) " -f"</span>
                                        <span class="cmd" data-copy=(format!("cm down {}", tid))>"cm down " (tid.clone())</span>
                                    </div>
                                </div>
                            }
                        }
                        SessionState::Creating | SessionState::Setup => {
                            <div class="line" style="display:block">
                                <ul class="steps">
                                    #[key(phase.as_str())]
                                    for phase in SetupPhase::ALL {
                                        if tv.typical_phases_secs[phase.index()] > 0 || phase.index() <= current_step_idx {
                                            let cls = if phase.index() < current_step_idx {
                                                "done"
                                            } else if phase.index() == current_step_idx {
                                                "now"
                                            } else {
                                                ""
                                            };
                                            let typical_m = (tv.typical_phases_secs[phase.index()] + 30) / 60;
                                            <li class=(cls)>
                                                <span>(phase.label())</span>
                                                if phase.index() == current_step_idx {
                                                    <span>"usually " (typical_m.max(1)) " min"</span>
                                                }
                                            </li>
                                        }
                                    }
                                </ul>
                            </div>
                            <div class="line">
                                <span>"Who's waiting"</span>
                                <span>(users_label)</span>
                            </div>
                            if let Some(port) = tv.template.contract.local_port {
                                <div class="line">
                                    <span>"It will be at"</span>
                                    <span class="code">"localhost:" (port)</span>
                                </div>
                            }
                            <div class="acts">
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
                            </div>
                        }
                        _ => {}
                    }
                    </div>
                </div>
            </div>
        </div>
        }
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
pub async fn start_machine_proc(cx: &Cx, template_id: String) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.start_template(&template_id, "You", None, 3600, false).await {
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
        Ok(_) => Ok(format!("{template_id} stays on for at least one more hour.")),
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
        Ok(()) => Ok("Disconnected Google Colab account.".to_owned()),
        Err(e) => Ok(format!("Could not sign out: {e}")),
    }
}
