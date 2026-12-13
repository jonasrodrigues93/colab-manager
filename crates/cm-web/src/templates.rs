use std::collections::HashSet;
use std::sync::Arc;

use chrono::Utc;
use cm_core::budget::{format_duration_secs, rate_text};
use cm_core::templates::{
    ScriptKind, gpu_is_eligible, render_template_yaml_lines, validate_template_id,
    validate_user_folders,
};
use cm_core::{
    GpuTier, OnLost, PodView, ServiceContract, ServiceKind, SessionState, SetupPhase, Template,
    rate_for,
};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::{href, page, query_params};
use topcoat::runtime::{Event, Signal, procedure, record, shard, signal};
use topcoat::view::{View, ViewExt, view};

use crate::manager::{ManagerState, format_bytes_short};
use crate::ui_icons::{chevron, template_icon, trash_icon};

#[topcoat::router::query_params(error = bad_request)]
pub struct TemplatesQuery {
    pub id: Option<String>,
    pub edit: Option<String>,
    pub new: Option<String>,
}

#[record]
#[derive(Clone, PartialEq)]
pub struct TemplateDraft {
    pub id: String,
    pub name: String,
    pub description: String,
    pub hardware_csv: String,
    pub idle_str: String,
    pub cap_str: String,
    pub install_timeout_str: String,
    pub on_lost: String,
    pub high_mem: bool,
    pub user_folders_text: String,
    pub secrets_csv: String,
    pub install_sh: String,
    pub start_sh: String,
    pub service: String,
    pub local_port: String,
    pub vm_port: String,
    pub health: String,
}

impl TemplateDraft {
    fn from_template(t: &Template, install_sh: String, start_sh: String) -> Self {
        let hardware_csv = t
            .hardware
            .iter()
            .map(|g| g.as_str())
            .collect::<Vec<_>>()
            .join(",");
        Self {
            id: t.id.clone(),
            name: t.name.clone(),
            description: t.description.clone(),
            hardware_csv,
            idle_str: t.idle_minutes.to_string(),
            cap_str: format!("{:.0}", t.budget_per_session),
            install_timeout_str: t.install_timeout_secs.to_string(),
            on_lost: t.on_lost.as_str().to_owned(),
            high_mem: t.high_mem,
            user_folders_text: t.user_folders.join("\n"),
            secrets_csv: t.secrets.join(","),
            install_sh,
            start_sh,
            service: t.contract.service.as_str().to_owned(),
            local_port: t
                .contract
                .local_port
                .map(|x| x.to_string())
                .unwrap_or_default(),
            vm_port: t
                .contract
                .vm_port
                .map(|x| x.to_string())
                .unwrap_or_default(),
            health: t.contract.health.clone().unwrap_or_default(),
        }
    }

    fn new_blank(next_id: String) -> Self {
        Self {
            id: next_id,
            name: "New template".to_owned(),
            description: "Custom Colab environment".to_owned(),
            hardware_csv: "cpu".to_owned(),
            idle_str: "10".to_owned(),
            cap_str: "5".to_owned(),
            install_timeout_str: "1800".to_owned(),
            on_lost: "notify".to_owned(),
            high_mem: false,
            user_folders_text: String::new(),
            secrets_csv: String::new(),
            install_sh: "#!/usr/bin/env bash\nset -euo pipefail\n".to_owned(),
            start_sh: "#!/usr/bin/env bash\nset -euo pipefail\n".to_owned(),
            service: "shell".to_owned(),
            local_port: String::new(),
            vm_port: String::new(),
            health: String::new(),
        }
    }

    fn to_template(
        &self,
        base: &Template,
        allow_new_id: bool,
    ) -> std::result::Result<Template, String> {
        let id = if allow_new_id {
            let trimmed = self.id.trim().to_owned();
            validate_template_id(&trimmed).map_err(|e| e.to_string())?;
            trimmed
        } else {
            base.id.clone()
        };
        if self.name.trim().is_empty() {
            return Err("Name cannot be empty.".to_owned());
        }
        let hardware: Vec<GpuTier> = self
            .hardware_csv
            .split(',')
            .filter_map(GpuTier::parse)
            .collect();
        if hardware.is_empty() {
            return Err("Select at least one supported GPU.".to_owned());
        }
        let idle_minutes: u32 = self
            .idle_str
            .trim()
            .parse()
            .map_err(|_| "Idle minutes must be a whole number.".to_owned())?;
        let cap: f64 = self
            .cap_str
            .trim()
            .parse()
            .map_err(|_| "Credit cap must be a valid number.".to_owned())?;
        if cap < 1.0 {
            return Err("Credit cap must be at least 1.".to_owned());
        }
        let install_timeout_secs: u64 = self
            .install_timeout_str
            .trim()
            .parse()
            .map_err(|_| "Install timeout must be a whole number of seconds.".to_owned())?;
        if !(60..=7200).contains(&install_timeout_secs) {
            return Err("Install timeout must be between 60 and 7200 seconds.".to_owned());
        }
        let on_lost =
            OnLost::parse(&self.on_lost).ok_or_else(|| "Invalid on_lost action.".to_owned())?;

        let user_folders: Vec<String> = self
            .user_folders_text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        validate_user_folders(&user_folders).map_err(|e| e.to_string())?;

        let secrets: Vec<String> = self
            .secrets_csv
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();

        let service = ServiceKind::parse(&self.service).unwrap_or(ServiceKind::Shell);
        let local_port = if self.local_port.trim().is_empty() {
            None
        } else {
            Some(
                self.local_port
                    .trim()
                    .parse::<u16>()
                    .map_err(|_| "Local port must be 1..65535.".to_owned())?,
            )
        };
        let vm_port = if self.vm_port.trim().is_empty() {
            None
        } else {
            Some(
                self.vm_port
                    .trim()
                    .parse::<u16>()
                    .map_err(|_| "VM port must be 1..65535.".to_owned())?,
            )
        };
        let health = if self.health.trim().is_empty() {
            None
        } else {
            Some(self.health.trim().to_owned())
        };

        let (icon, tint) = if allow_new_id {
            match service {
                ServiceKind::Comfyui => ("image".to_owned(), "warm".to_owned()),
                ServiceKind::Openai => ("chat".to_owned(), "blue".to_owned()),
                ServiceKind::Shell => ("term".to_owned(), "sage".to_owned()),
            }
        } else {
            (base.icon.clone(), base.tint.clone())
        };

        Ok(Template {
            id,
            name: self.name.trim().to_owned(),
            description: self.description.trim().to_owned(),
            icon,
            tint,
            hardware,
            high_mem: self.high_mem,
            user_folders,
            secrets,
            contract: ServiceContract {
                service,
                local_port,
                vm_port,
                health,
            },
            idle_minutes,
            budget_per_session: cap,
            install_timeout_secs,
            health_timeout_secs: base.health_timeout_secs,
            on_lost,
            typical_phases_secs: base.typical_phases_secs,
        })
    }
}

fn service_summary(t: &Template) -> String {
    match t.contract.service {
        ServiceKind::Comfyui => t
            .contract
            .vm_port
            .map(|p| format!("ComfyUI · port {p}"))
            .unwrap_or_else(|| "ComfyUI".to_owned()),
        ServiceKind::Openai => t
            .contract
            .vm_port
            .map(|p| format!("OpenAI API · port {p}"))
            .unwrap_or_else(|| "OpenAI API".to_owned()),
        ServiceKind::Shell => "Terminal only (cm ssh)".to_owned(),
    }
}

fn service_pill_label(t: &Template) -> &'static str {
    match t.contract.service {
        ServiceKind::Comfyui => "ComfyUI",
        ServiceKind::Openai => "OpenAI API",
        ServiceKind::Shell => "Shell",
    }
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let snap = mgr.snapshot()?;
    let available_secrets: Vec<String> = mgr
        .list_secrets()
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.name)
        .collect();
    let stored_secret_set: HashSet<String> = available_secrets.iter().cloned().collect();

    let (query_id, is_edit_q, is_new) = {
        let q = query_params::<TemplatesQuery>(cx)?;
        let edit_flag = q.edit.as_deref().is_some_and(|v| v == "1" || v == "true");
        let new_flag = q.new.as_deref().is_some_and(|v| v == "1" || v == "true");
        (q.id.clone(), edit_flag, new_flag)
    };

    let toast = signal(cx, || None::<String>);

    if !is_new && (!is_edit_q || query_id.is_none()) {
        let cur_toast = toast.get();
        return Ok(view! {
            <section aria-label="Templates">
                <div class="prof-head">
                    <div>
                        <h1>"Templates"</h1>
                        <p>
                            "Reusable blueprints for your pods. Deploy as many pods as you want from one template; each keeps its own saved files."
                        </p>
                    </div>
                    <a class="btn" href=(href!(crate::templates::page).query([("new", "1")]))>"+ New template"</a>
                </div>

                if snap.templates.is_empty() {
                    <div class="card empty">
                        <p style="margin-bottom:10px;color:var(--ink);font-weight:600">
                            "No templates registered yet."
                        </p>
                        <p style="margin-bottom:16px">
                            "Create one with "
                            <code>"+ New template"</code>
                            " or via "
                            <code>"cm template create"</code>
                            "."
                        </p>
                        <a class="btn" href=(href!(crate::templates::page).query([("new", "1")]))>"+ New template"</a>
                    </div>
                } else {
                    <div class="prof-grid">
                        #[key(tv.template.id)]
                        for tv in &snap.templates {
                            let tid = tv.template.id.clone();
                            let first_gpu = tv.template.primary_hardware();
                            let hw_chain = tv
                                .template
                                .hardware
                                .iter()
                                .map(|g| g.display_name())
                                .collect::<Vec<_>>()
                                .join(" / ");
                            let startable = tv
                                .template
                                .hardware
                                .iter()
                                .any(|g| gpu_is_eligible(*g, snap.eligible_gpus.as_deref()));
                            let ready_m = tv.template.typical_ready_minutes();
                            let pods_label = if tv.pod_count == 0 {
                                "None yet".to_owned()
                            } else {
                                format!("{} · {} running", tv.pod_count, tv.running_pod_count)
                            };
                            let folders_label = if tv.template.user_folders.is_empty() {
                                "None".to_owned()
                            } else {
                                tv.template.user_folders.join(", ")
                            };
                            <article class="card prof-card">
                                <div class="prof-top">
                                    template_icon(icon: tv.template.icon.clone(), tint: tv.template.tint.clone())
                                    <div class="prof-top-main">
                                        <div class="prof-top-row">
                                            <b>(tv.template.name.clone())</b>
                                            <span class="pill gpu">(service_pill_label(&tv.template))</span>
                                        </div>
                                        <p>(tv.template.description.clone())</p>
                                    </div>
                                </div>

                                <div class="prof-stats">
                                    <div class="prof-stat">
                                        <span>"GPUs & cost"</span>
                                        <b>(hw_chain) " · " (rate_text(rate_for(&snap.gpu_rates, first_gpu), "cr/h"))</b>
                                    </div>
                                    <div class="prof-stat">
                                        <span>"Typical startup"</span>
                                        <b>"~" (ready_m) " min"</b>
                                    </div>
                                    <div class="prof-stat">
                                        <span>"Auto-stop rules"</span>
                                        <b>(tv.template.idle_minutes) "m idle · " (format!("{:.0}", tv.template.budget_per_session)) " cr cap"</b>
                                    </div>
                                    <div class="prof-stat">
                                        <span>"Pods"</span>
                                        <b>(pods_label)</b>
                                    </div>
                                </div>

                                <div class="prof-lines">
                                    <div class="prof-line">
                                        <span>"Endpoint"</span>
                                        <b>(service_summary(&tv.template))</b>
                                    </div>
                                    <div class="prof-line">
                                        <span>"User folders"</span>
                                        <b>(folders_label)</b>
                                    </div>
                                    <div class="prof-line">
                                        <span>"Secrets"</span>
                                        <span class="chips" style="justify-content:flex-end">
                                            if tv.template.secrets.is_empty() {
                                                <span class="muted">"None"</span>
                                            } else {
                                                #[key(sec)]
                                                for sec in &tv.template.secrets {
                                                    let is_missing = !stored_secret_set.contains(sec);
                                                    let cls = if is_missing { "chip mono missing" } else { "chip mono" };
                                                    <span
                                                        class=(cls)
                                                        title=(if is_missing { "Missing from keyring" } else { "Stored in keyring" })
                                                    >
                                                        (sec.clone())
                                                        if is_missing { " · missing" }
                                                    </span>
                                                }
                                            }
                                        </span>
                                    </div>
                                    if tv.template.on_lost == OnLost::Recreate {
                                        <div class="prof-line">
                                            <span>"On Colab loss"</span>
                                            <b>"Recreate automatically"</b>
                                        </div>
                                    }
                                </div>

                                <div class="prof-foot">
                                    if startable {
                                        <a
                                            class="btn small"
                                            href=(href!(crate::page).query([("deploy", "1"), ("pick", tid.as_str())]))
                                        >
                                            "Deploy"
                                        </a>
                                    } else {
                                        <button
                                            type="button"
                                            class="btn small"
                                            disabled=(true)
                                            title="No supported GPU is available on your Colab account"
                                        >
                                            "Deploy"
                                        </button>
                                    }
                                    <a
                                        class="btn soft small"
                                        href=(href!(crate::templates::page).query([("id", tid.as_str()), ("edit", "1")]))
                                    >
                                        "Edit"
                                    </a>
                                </div>
                            </article>
                        }
                    </div>
                }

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
            </section>
        }
        .boxed());
    }

    let base_template = if is_new {
        let next_n = snap.templates.len() + 1;
        let next_id = format!("custom-{next_n}");
        let blank_draft = TemplateDraft::new_blank(next_id);
        let fallback = Template {
            id: blank_draft.id.clone(),
            name: blank_draft.name.clone(),
            description: blank_draft.description.clone(),
            icon: "term".to_owned(),
            tint: "sage".to_owned(),
            hardware: vec![GpuTier::Cpu],
            high_mem: false,
            user_folders: Vec::new(),
            secrets: Vec::new(),
            contract: ServiceContract {
                service: ServiceKind::Shell,
                local_port: None,
                vm_port: None,
                health: None,
            },
            idle_minutes: 10,
            budget_per_session: 5.0,
            install_timeout_secs: 1800,
            health_timeout_secs: 600,
            on_lost: OnLost::Notify,
            typical_phases_secs: [10, 60, 0, 10],
        };
        (fallback, None, true)
    } else {
        let selected_id = query_id
            .as_deref()
            .filter(|id| snap.templates.iter().any(|t| t.template.id == *id))
            .or_else(|| snap.templates.first().map(|t| t.template.id.as_str()));
        let Some(tv) =
            selected_id.and_then(|id| snap.templates.iter().find(|t| t.template.id == id).cloned())
        else {
            return Ok(view! {
                <div class="card empty">
                    <p style="margin-bottom:10px">"Template not found."</p>
                    <a class="btn soft" href=(href!(crate::templates::page))>"← All templates"</a>
                </div>
            }
            .boxed());
        };
        (tv.template.clone(), Some(tv), false)
    };

    let (base_tpl, _maybe_tv, allow_new_id) = base_template;
    let init_install = if allow_new_id {
        "#!/usr/bin/env bash\nset -euo pipefail\n".to_owned()
    } else {
        mgr.read_script(&base_tpl.id, ScriptKind::Install)
            .ok()
            .flatten()
            .unwrap_or_default()
    };
    let init_start = if allow_new_id {
        "#!/usr/bin/env bash\nset -euo pipefail\n".to_owned()
    } else {
        mgr.read_script(&base_tpl.id, ScriptKind::Start)
            .ok()
            .flatten()
            .unwrap_or_default()
    };

    let draft = signal(cx, || {
        if allow_new_id {
            TemplateDraft::new_blank(base_tpl.id.clone())
        } else {
            TemplateDraft::from_template(&base_tpl, init_install.clone(), init_start.clone())
        }
    });
    let adv_open = signal(cx, || false);
    let confirm_delete = signal(cx, || false);

    let ready_min = base_tpl.typical_ready_minutes();
    let recent_runs = if allow_new_id {
        Vec::new()
    } else {
        mgr.db
            .recent_sessions_for_template(&base_tpl.id, 4)
            .unwrap_or_default()
    };
    let template_pods: Vec<PodView> = if allow_new_id {
        Vec::new()
    } else {
        snap.pods
            .iter()
            .filter(|pv| pv.pod.template_id == base_tpl.id)
            .cloned()
            .collect()
    };
    let crumb_label = if allow_new_id {
        "Creating new template".to_owned()
    } else {
        format!("Editing {}", base_tpl.name)
    };
    let cur_toast = toast.get();
    let is_del_open = confirm_delete.get();

    Ok(view! {
        <section aria-label="Edit template">
            <div class="edit-bar">
                <a class="btn soft small" href=(href!(crate::templates::page))>"← All templates"</a>
                <span>(crumb_label)</span>
            </div>

            <div class="p-layout">
                <form class="card editor" onsubmit="return false">
                    editor_header(
                        icon: base_tpl.icon.clone(),
                        tint: base_tpl.tint.clone(),
                        draft: $(draft.get()),
                    )

                    <div class="group">
                        <h3>"About"</h3>
                        <p>"How this setup appears for you and your agents."</p>
                        if allow_new_id {
                            <div class="f">
                                <label for="e-new-id">"Template ID"</label>
                                <input
                                    class="input"
                                    id="e-new-id"
                                    placeholder="my-template"
                                    :value=$(draft.read().id.to_owned())
                                    @input=$(|e: Event| {
                                        let d = draft.get();
                                        draft.set(TemplateDraft {
                                            id: e.target.value,
                                            name: d.name,
                                            description: d.description,
                                            hardware_csv: d.hardware_csv,
                                            idle_str: d.idle_str,
                                            cap_str: d.cap_str,
                                            install_timeout_str: d.install_timeout_str,
                                            on_lost: d.on_lost,
                                            high_mem: d.high_mem,
                                            user_folders_text: d.user_folders_text,
                                            secrets_csv: d.secrets_csv,
                                            install_sh: d.install_sh,
                                            start_sh: d.start_sh,
                                            service: d.service,
                                            local_port: d.local_port,
                                            vm_port: d.vm_port,
                                            health: d.health,
                                        });
                                    })
                                >
                                <p class="hint">"Lowercase letters, digits, and hyphens (directory name under templates/)."</p>
                            </div>
                        }
                        <div class="row">
                            <div class="f">
                                <label for="e-name">"Name"</label>
                                <input
                                    class="input"
                                    id="e-name"
                                    :value=$(draft.read().name.to_owned())
                                    @input=$(|e: Event| {
                                        let d = draft.get();
                                        draft.set(TemplateDraft {
                                            id: d.id,
                                            name: e.target.value,
                                            description: d.description,
                                            hardware_csv: d.hardware_csv,
                                            idle_str: d.idle_str,
                                            cap_str: d.cap_str,
                                            install_timeout_str: d.install_timeout_str,
                                            on_lost: d.on_lost,
                                            high_mem: d.high_mem,
                                            user_folders_text: d.user_folders_text,
                                            secrets_csv: d.secrets_csv,
                                            install_sh: d.install_sh,
                                            start_sh: d.start_sh,
                                            service: d.service,
                                            local_port: d.local_port,
                                            vm_port: d.vm_port,
                                            health: d.health,
                                        });
                                    })
                                >
                            </div>
                            <div class="f">
                                <label for="e-desc">"What it does"</label>
                                <input
                                    class="input"
                                    id="e-desc"
                                    :value=$(draft.read().description.to_owned())
                                    @input=$(|e: Event| {
                                        let d = draft.get();
                                        draft.set(TemplateDraft {
                                            id: d.id,
                                            name: d.name,
                                            description: e.target.value,
                                            hardware_csv: d.hardware_csv,
                                            idle_str: d.idle_str,
                                            cap_str: d.cap_str,
                                            install_timeout_str: d.install_timeout_str,
                                            on_lost: d.on_lost,
                                            high_mem: d.high_mem,
                                            user_folders_text: d.user_folders_text,
                                            secrets_csv: d.secrets_csv,
                                            install_sh: d.install_sh,
                                            start_sh: d.start_sh,
                                            service: d.service,
                                            local_port: d.local_port,
                                            vm_port: d.vm_port,
                                            health: d.health,
                                        });
                                    })
                                >
                            </div>
                        </div>
                    </div>

                    <div class="group">
                        <h3>"Supported GPUs"</h3>
                        <p>"Pick the GPUs this template can run on. You choose one of them each time you start it. If Colab can't give you that GPU, the start fails."</p>
                        hardware_picker(
                            hardware_csv: $(draft.read().hardware_csv.to_owned()),
                            draft: draft.clone(),
                            toast: toast.clone(),
                        )
                        <div class="f" style="margin-top:12px">
                            <label class="switch">
                                <input
                                    type="checkbox"
                                    id="e-high-mem"
                                    :checked=$(draft.read().high_mem.to_owned())
                                    @change=$(|_e| {
                                        let d = draft.get();
                                        draft.set(TemplateDraft {
                                            id: d.id,
                                            name: d.name,
                                            description: d.description,
                                            hardware_csv: d.hardware_csv,
                                            idle_str: d.idle_str,
                                            cap_str: d.cap_str,
                                            install_timeout_str: d.install_timeout_str,
                                            on_lost: d.on_lost,
                                            high_mem: !d.high_mem,
                                            user_folders_text: d.user_folders_text,
                                            secrets_csv: d.secrets_csv,
                                            install_sh: d.install_sh,
                                            start_sh: d.start_sh,
                                            service: d.service,
                                            local_port: d.local_port,
                                            vm_port: d.vm_port,
                                            health: d.health,
                                        });
                                    })
                                >
                                <i></i>
                                <span>"High-RAM"</span>
                            </label>
                            <p class="hint">
                                "Same as Colab's High-RAM option. Off by default. L4 and TPUs have a single machine shape, so it does not apply to them."
                            </p>
                        </div>
                    </div>

                    <div class="group">
                        <h3>"Saving credits & persistence"</h3>
                        <p>"A machine that is on keeps spending, even when nobody uses it."</p>
                        <div class="f">
                            <label for="e-idle">
                                "Turn off when nobody has used it for "
                                <span class="out">$(draft.read().idle_str.to_owned()) " minutes"</span>
                            </label>
                            <input
                                type="range"
                                id="e-idle"
                                min="5"
                                max="60"
                                step="5"
                                :value=$(draft.read().idle_str.to_owned())
                                @input=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(TemplateDraft {
                                        id: d.id,
                                        name: d.name,
                                        description: d.description,
                                        hardware_csv: d.hardware_csv,
                                        idle_str: e.target.value,
                                        cap_str: d.cap_str,
                                        install_timeout_str: d.install_timeout_str,
                                        on_lost: d.on_lost,
                                        high_mem: d.high_mem,
                                        user_folders_text: d.user_folders_text,
                                        secrets_csv: d.secrets_csv,
                                        install_sh: d.install_sh,
                                        start_sh: d.start_sh,
                                        service: d.service,
                                        local_port: d.local_port,
                                        vm_port: d.vm_port,
                                        health: d.health,
                                    });
                                })
                            >
                        </div>

                        <div class="f">
                            <label for="e-cap">"Session budget cap"</label>
                            cap_stepper(
                                cap_str: $(draft.read().cap_str.to_owned()),
                                draft: draft.clone(),
                            )
                            cap_hint(draft: $(draft.get()))
                        </div>

                        <div class="f">
                            <label for="e-folders">"User folders (backed up per pod)"</label>
                            <textarea
                                class="input"
                                id="e-folders"
                                rows="3"
                                style="max-width:none;font:13px/1.5 ui-monospace,Menlo,monospace"
                                placeholder="/content/ComfyUI/user"
                                :value=$(draft.read().user_folders_text.to_owned())
                                @input=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(TemplateDraft {
                                        id: d.id,
                                        name: d.name,
                                        description: d.description,
                                        hardware_csv: d.hardware_csv,
                                        idle_str: d.idle_str,
                                        cap_str: d.cap_str,
                                        install_timeout_str: d.install_timeout_str,
                                        on_lost: d.on_lost,
                                        high_mem: d.high_mem,
                                        user_folders_text: e.target.value,
                                        secrets_csv: d.secrets_csv,
                                        install_sh: d.install_sh,
                                        start_sh: d.start_sh,
                                        service: d.service,
                                        local_port: d.local_port,
                                        vm_port: d.vm_port,
                                        health: d.health,
                                    });
                                })
                            ></textarea>
                            <p class="hint">
                                "Paths under /content/. Each pod keeps its own copy on this computer and restores it when started again."
                            </p>
                        </div>

                        <div class="f">
                            <label for="e-onlost">"If Colab ends the VM externally"</label>
                            <select
                                class="input"
                                id="e-onlost"
                                :value=$(draft.read().on_lost.to_owned())
                                @change=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(TemplateDraft {
                                        id: d.id,
                                        name: d.name,
                                        description: d.description,
                                        hardware_csv: d.hardware_csv,
                                        idle_str: d.idle_str,
                                        cap_str: d.cap_str,
                                        install_timeout_str: d.install_timeout_str,
                                        on_lost: e.target.value,
                                        high_mem: d.high_mem,
                                        user_folders_text: d.user_folders_text,
                                        secrets_csv: d.secrets_csv,
                                        install_sh: d.install_sh,
                                        start_sh: d.start_sh,
                                        service: d.service,
                                        local_port: d.local_port,
                                        vm_port: d.vm_port,
                                        health: d.health,
                                    });
                                })
                            >
                                <option value="notify">"Mark lost and notify only"</option>
                                <option value="recreate">"Recreate automatically (max once per hour)"</option>
                            </select>
                        </div>
                    </div>

                    <div class="group">
                        <h3>"Secrets"</h3>
                        <p>"OS keyring secrets injected as environment variables into install.sh and start.sh."</p>
                        secrets_picker(
                            available: available_secrets,
                            secrets_csv: $(draft.read().secrets_csv.to_owned()),
                            draft: draft.clone(),
                        )
                    </div>

                    <button
                        type="button"
                        class=(if adv_open.get() { "adv-toggle open" } else { "adv-toggle" })
                        aria-expanded=(if adv_open.get() { "true" } else { "false" })
                        @click=$(|_e| adv_open.toggle())
                    >
                        "Advanced "
                        <small>"connection, install.sh, start.sh, template.yaml"</small>
                        chevron()
                    </button>

                    if adv_open.get() {
                        <div class="group" style="margin-top:10px;border-top:0;padding-top:10px">
                            <div class="row">
                                <div class="f">
                                    <label for="e-svc">"Service"</label>
                                    <select
                                        class="input"
                                        id="e-svc"
                                        :value=$(draft.read().service.to_owned())
                                        @change=$(|e: Event| {
                                            let d = draft.get();
                                            draft.set(TemplateDraft {
                                                id: d.id,
                                                name: d.name,
                                                description: d.description,
                                                hardware_csv: d.hardware_csv,
                                                idle_str: d.idle_str,
                                                cap_str: d.cap_str,
                                                install_timeout_str: d.install_timeout_str,
                                                on_lost: d.on_lost,
                                                high_mem: d.high_mem,
                                                user_folders_text: d.user_folders_text,
                                                secrets_csv: d.secrets_csv,
                                                install_sh: d.install_sh,
                                                start_sh: d.start_sh,
                                                service: e.target.value,
                                                local_port: d.local_port,
                                                vm_port: d.vm_port,
                                                health: d.health,
                                            });
                                        })
                                    >
                                        <option value="comfyui">"ComfyUI"</option>
                                        <option value="openai">"OpenAI-compatible (llama.cpp)"</option>
                                        <option value="shell">"Terminal only"</option>
                                    </select>
                                </div>
                                <div class="f">
                                    <label for="e-install-timeout">"Install timeout (secs)"</label>
                                    <input
                                        class="input short"
                                        id="e-install-timeout"
                                        type="number"
                                        min="60"
                                        max="7200"
                                        :value=$(draft.read().install_timeout_str.to_owned())
                                        @input=$(|e: Event| {
                                            let d = draft.get();
                                            draft.set(TemplateDraft {
                                                id: d.id,
                                                name: d.name,
                                                description: d.description,
                                                hardware_csv: d.hardware_csv,
                                                idle_str: d.idle_str,
                                                cap_str: d.cap_str,
                                                install_timeout_str: e.target.value,
                                                on_lost: d.on_lost,
                                                high_mem: d.high_mem,
                                                user_folders_text: d.user_folders_text,
                                                secrets_csv: d.secrets_csv,
                                                install_sh: d.install_sh,
                                                start_sh: d.start_sh,
                                                service: d.service,
                                                local_port: d.local_port,
                                                vm_port: d.vm_port,
                                                health: d.health,
                                            });
                                        })
                                    >
                                </div>
                            </div>
                            <div class="row">
                                <div class="f">
                                    <label for="e-port">"Local address port"</label>
                                    <input
                                        class="input short"
                                        id="e-port"
                                        type="number"
                                        :value=$(draft.read().local_port.to_owned())
                                        @input=$(|e: Event| {
                                            let d = draft.get();
                                            draft.set(TemplateDraft {
                                                id: d.id,
                                                name: d.name,
                                                description: d.description,
                                                hardware_csv: d.hardware_csv,
                                                idle_str: d.idle_str,
                                                cap_str: d.cap_str,
                                                install_timeout_str: d.install_timeout_str,
                                                on_lost: d.on_lost,
                                                high_mem: d.high_mem,
                                                user_folders_text: d.user_folders_text,
                                                secrets_csv: d.secrets_csv,
                                                install_sh: d.install_sh,
                                                start_sh: d.start_sh,
                                                service: d.service,
                                                local_port: e.target.value,
                                                vm_port: d.vm_port,
                                                health: d.health,
                                            });
                                        })
                                    >
                                </div>
                                <div class="f">
                                    <label for="e-vmport">"Port on the machine"</label>
                                    <input
                                        class="input short"
                                        id="e-vmport"
                                        type="number"
                                        :value=$(draft.read().vm_port.to_owned())
                                        @input=$(|e: Event| {
                                            let d = draft.get();
                                            draft.set(TemplateDraft {
                                                id: d.id,
                                                name: d.name,
                                                description: d.description,
                                                hardware_csv: d.hardware_csv,
                                                idle_str: d.idle_str,
                                                cap_str: d.cap_str,
                                                install_timeout_str: d.install_timeout_str,
                                                on_lost: d.on_lost,
                                                high_mem: d.high_mem,
                                                user_folders_text: d.user_folders_text,
                                                secrets_csv: d.secrets_csv,
                                                install_sh: d.install_sh,
                                                start_sh: d.start_sh,
                                                service: d.service,
                                                local_port: d.local_port,
                                                vm_port: e.target.value,
                                                health: d.health,
                                            });
                                        })
                                    >
                                </div>
                                <div class="f">
                                    <label for="e-health">"Health check path"</label>
                                    <input
                                        class="input"
                                        id="e-health"
                                        style="max-width:220px"
                                        :value=$(draft.read().health.to_owned())
                                        @input=$(|e: Event| {
                                            let d = draft.get();
                                            draft.set(TemplateDraft {
                                                id: d.id,
                                                name: d.name,
                                                description: d.description,
                                                hardware_csv: d.hardware_csv,
                                                idle_str: d.idle_str,
                                                cap_str: d.cap_str,
                                                install_timeout_str: d.install_timeout_str,
                                                on_lost: d.on_lost,
                                                high_mem: d.high_mem,
                                                user_folders_text: d.user_folders_text,
                                                secrets_csv: d.secrets_csv,
                                                install_sh: d.install_sh,
                                                start_sh: d.start_sh,
                                                service: d.service,
                                                local_port: d.local_port,
                                                vm_port: d.vm_port,
                                                health: e.target.value,
                                            });
                                        })
                                    >
                                </div>
                            </div>
                            <div class="f">
                                <label for="e-install-sh">"install.sh"</label>
                                <textarea
                                    class="input"
                                    id="e-install-sh"
                                    rows="6"
                                    style="max-width:none;font:12.5px/1.5 ui-monospace,Menlo,monospace"
                                    :value=$(draft.read().install_sh.to_owned())
                                    @input=$(|e: Event| {
                                        let d = draft.get();
                                        draft.set(TemplateDraft {
                                            id: d.id,
                                            name: d.name,
                                            description: d.description,
                                            hardware_csv: d.hardware_csv,
                                            idle_str: d.idle_str,
                                            cap_str: d.cap_str,
                                            install_timeout_str: d.install_timeout_str,
                                            on_lost: d.on_lost,
                                            high_mem: d.high_mem,
                                            user_folders_text: d.user_folders_text,
                                            secrets_csv: d.secrets_csv,
                                            install_sh: e.target.value,
                                            start_sh: d.start_sh,
                                            service: d.service,
                                            local_port: d.local_port,
                                            vm_port: d.vm_port,
                                            health: d.health,
                                        });
                                    })
                                ></textarea>
                            </div>
                            <div class="f">
                                <label for="e-start-sh">"start.sh"</label>
                                <textarea
                                    class="input"
                                    id="e-start-sh"
                                    rows="5"
                                    style="max-width:none;font:12.5px/1.5 ui-monospace,Menlo,monospace"
                                    :value=$(draft.read().start_sh.to_owned())
                                    @input=$(|e: Event| {
                                        let d = draft.get();
                                        draft.set(TemplateDraft {
                                            id: d.id,
                                            name: d.name,
                                            description: d.description,
                                            hardware_csv: d.hardware_csv,
                                            idle_str: d.idle_str,
                                            cap_str: d.cap_str,
                                            install_timeout_str: d.install_timeout_str,
                                            on_lost: d.on_lost,
                                            high_mem: d.high_mem,
                                            user_folders_text: d.user_folders_text,
                                            secrets_csv: d.secrets_csv,
                                            install_sh: d.install_sh,
                                            start_sh: e.target.value,
                                            service: d.service,
                                            local_port: d.local_port,
                                            vm_port: d.vm_port,
                                            health: d.health,
                                        });
                                    })
                                ></textarea>
                            </div>
                            yaml_preview(
                                template_id: base_tpl.id.clone(),
                                allow_new_id: allow_new_id,
                                draft: $(draft.get()),
                            )
                        </div>
                    }

                    <div class="save">
                        if allow_new_id {
                            <button
                                type="button"
                                class="btn"
                                @click=$(async |_e| {
                                    let res = create_template_proc(draft.get()).await;
                                    if res.is_ok() {
                                        toast.set(Some(res.unwrap()));
                                    } else {
                                        toast.set(Some(res.unwrap_err()));
                                    }
                                })
                            >
                                "Create template"
                            </button>
                        } else {
                            <button
                                type="button"
                                class="btn"
                                @click=$(async |_e| {
                                    let res = save_template_proc(draft.get()).await;
                                    if res.is_ok() {
                                        toast.set(Some(res.unwrap()));
                                    } else {
                                        toast.set(Some(res.unwrap_err()));
                                    }
                                })
                            >
                                "Save changes"
                            </button>
                        }
                        <a class="btn soft" href=(href!(crate::templates::page))>"Cancel"</a>

                        if !allow_new_id {
                            let has_pods = !template_pods.is_empty();
                            let blocked_msg = format!(
                                "Delete its pod(s) first: {}.",
                                template_pods
                                    .iter()
                                    .map(|pv| pv.pod.id.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            );
                            <button
                                type="button"
                                class="btn quiet-danger"
                                @click=$(|_e| {
                                    if has_pods {
                                        toast.set(Some(blocked_msg.clone()));
                                    } else {
                                        confirm_delete.set(true);
                                    }
                                })
                            >
                                "Delete template"
                            </button>
                            <a
                                class="btn soft"
                                style="margin-left:auto"
                                href=(href!(crate::page).query([("deploy", "1"), ("pick", base_tpl.id.as_str())]))
                            >
                                "Deploy"
                            </a>
                            dirty_status(template_id: base_tpl.id.clone(), draft: $(draft.get()))
                        }
                    </div>
                </form>

                <aside class="p-side">
                    if !allow_new_id {
                        <div class="card">
                            <span class="eyebrow">"Pods from this template"</span>
                            <div class="runs-mini">
                                if template_pods.is_empty() {
                                    <span class="muted">"No pods yet."</span>
                                    <a
                                        class="btn soft small"
                                        style="justify-self:start"
                                        href=(href!(crate::page).query([("deploy", "1"), ("pick", base_tpl.id.as_str())]))
                                    >
                                        "Deploy first pod"
                                    </a>
                                } else {
                                    #[key(pv.pod.id)]
                                    for pv in &template_pods {
                                        let bk = pv
                                            .last_backup_bytes
                                            .map(format_bytes_short)
                                            .unwrap_or_else(|| "—".to_owned());
                                        let (p_label, p_cls) = match pv.active_session.as_ref().map(|s| s.state) {
                                            Some(SessionState::Ready | SessionState::Idle) => ("Running", "pill on"),
                                            Some(SessionState::Creating | SessionState::Setup) => ("Starting", "pill prep"),
                                            Some(SessionState::Stopping) => ("Turning off", "pill stopping"),
                                            _ if pv.last_outcome == Some(SessionState::Lost) => ("Ended by Colab", "pill err"),
                                            _ => ("Off", "pill off"),
                                        };
                                        <div class="run-row">
                                            <a
                                                class="run-link"
                                                href=(href!(crate::page).query([("pod", pv.pod.id.as_str())]))
                                            >
                                                <div>
                                                    <b>(pv.pod.id.clone())</b>
                                                    <small>(pv.pod.preferred_gpu.display_name()) " · " (bk) " saved"</small>
                                                </div>
                                                <span class=(p_cls)><i></i>(p_label)</span>
                                            </a>
                                        </div>
                                    }
                                    <a
                                        class="btn soft small"
                                        style="justify-self:start;margin-top:4px"
                                        href=(href!(crate::page).query([("deploy", "1"), ("pick", base_tpl.id.as_str())]))
                                    >
                                        "+ Deploy another pod"
                                    </a>
                                }
                            </div>
                        </div>
                    }

                    <div class="card">
                        <span class="eyebrow">"Cost & duration estimate"</span>
                        editor_facts(ready_min: ready_min, draft: $(draft.get()))
                    </div>

                    <div class="card">
                        <span class="eyebrow">"Typical startup time"</span>
                        <div class="typ-bar">
                            #[key(phase.as_str())]
                            for phase in SetupPhase::ALL {
                                let weight = base_tpl.typical_phases_secs[phase.index()].max(1);
                                <span style=(format!("flex:{weight}"))></span>
                            }
                        </div>
                        <div class="typ-list">
                            #[key(phase.as_str())]
                            for phase in SetupPhase::ALL {
                                let secs = base_tpl.typical_phases_secs[phase.index()];
                                <div>
                                    <span>(phase.label())</span>
                                    <b>
                                        if secs > 0 {
                                            (format_duration_secs(secs as i64))
                                        } else {
                                            "—"
                                        }
                                    </b>
                                </div>
                            }
                        </div>
                    </div>

                    <div class="card">
                        <span class="eyebrow">"Recent sessions"</span>
                        <div class="runs-mini">
                            if recent_runs.is_empty() {
                                <span class="muted">"No sessions recorded yet."</span>
                            } else {
                                #[key(run.id)]
                                for run in &recent_runs {
                                    let dur_secs = run
                                        .stopped_at
                                        .map(|end| (end - run.started_at).num_seconds())
                                        .unwrap_or(0);
                                    let day_str = if run.started_at.date_naive() == Utc::now().date_naive() {
                                        run.started_at.format("Today %H:%M").to_string()
                                    } else {
                                        run.started_at.format("%b %-d %H:%M").to_string()
                                    };
                                    let outcome_note = match run.state {
                                        SessionState::Lost => " · Lost",
                                        SessionState::Failed => " · Failed",
                                        _ => "",
                                    };
                                    <div class="run-row">
                                        <div>
                                            <b>(day_str)</b>
                                            <small>(run.gpu.display_name()) " · " (format_duration_secs(dur_secs)) (outcome_note)</small>
                                        </div>
                                        <b>(format!("{:.1} cr", run.spent_cu))</b>
                                    </div>
                                }
                            }
                        </div>
                    </div>
                </aside>
            </div>

            if is_del_open {
                let del_tid = base_tpl.id.clone();
                let del_tname = base_tpl.name.clone();
                <div class="modal-backdrop">
                    <div class="dlg narrow" role="dialog" aria-modal="true" aria-labelledby="del-tpl-h">
                        trash_icon()
                        <h2 id="del-tpl-h">"Delete " (del_tname) "?"</h2>
                        <p class="dlg-body">
                            "The template and its scripts are removed. No pod uses it, so nothing else changes."
                        </p>
                        <div class="dlg-foot">
                            <button
                                type="button"
                                class="btn soft"
                                @click=$(|_e| confirm_delete.set(false))
                            >
                                "Cancel"
                            </button>
                            <button
                                type="button"
                                class="btn danger"
                                @click=$(async |_e| {
                                    let res = delete_template_proc(del_tid.clone()).await;
                                    confirm_delete.set(false);
                                    if res.is_ok() {
                                        toast.set(Some(res.unwrap()));
                                    } else {
                                        toast.set(Some(res.unwrap_err()));
                                    }
                                })
                            >
                                "Delete template"
                            </button>
                        </div>
                    </div>
                </div>
            }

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
        </section>
    }
    .boxed())
}

#[shard]
async fn editor_header(
    cx: &Cx,
    icon: String,
    tint: String,
    draft: TemplateDraft,
) -> Result<impl View> {
    let title = if draft.name.trim().is_empty() {
        "Untitled".to_owned()
    } else {
        draft.name.clone()
    };

    Ok(view! {
        <div class="e-head">
            template_icon(icon: icon, tint: tint)
            <h2>(title)</h2>
        </div>
        <p class="e-summary">(draft.description)</p>
    })
}

#[shard]
async fn editor_facts(cx: &Cx, ready_min: u64, draft: TemplateDraft) -> Result<impl View> {
    let first_gpu = draft
        .hardware_csv
        .split(',')
        .find_map(GpuTier::parse)
        .unwrap_or(GpuTier::Cpu);
    let rate = measured_rate(cx, first_gpu);
    let cap = draft.cap_str.trim().parse::<f64>().unwrap_or(1.0).max(1.0);
    let idle = draft
        .idle_str
        .trim()
        .parse::<f64>()
        .unwrap_or(10.0)
        .max(1.0);
    let max_secs = rate.map(|r| ((cap / r) * 3600.0).round() as i64);
    let worst_idle = rate.map(|r| r * idle / 60.0);

    Ok(view! {
        <div class="facts2">
            <div class="fact">
                <span>"Cost"</span>
                <b>(rate_text(rate, "cr/h"))</b>
            </div>
            <div class="fact">
                <span>"Ready in"</span>
                <b>"~" (ready_min) " min"</b>
            </div>
            <div class="fact">
                <span>"Max session"</span>
                <b>(max_secs.map(format_duration_secs).unwrap_or_else(|| "—".to_owned()))</b>
            </div>
            <div class="fact">
                <span>"Worst idle"</span>
                <b>(worst_idle.map(|w| format!("{w:.2} cr")).unwrap_or_else(|| "—".to_owned()))</b>
            </div>
        </div>
    })
}

#[shard]
async fn hardware_picker(
    cx: &Cx,
    hardware_csv: String,
    draft: Signal<TemplateDraft>,
    toast: Signal<Option<String>>,
) -> Result<impl View> {
    let picked: Vec<GpuTier> = hardware_csv.split(',').filter_map(GpuTier::parse).collect();
    let first = picked.first().copied().unwrap_or(GpuTier::Cpu);
    let rates = context::<Arc<ManagerState>>(cx)
        .db
        .gpu_rates()
        .unwrap_or_default();
    let hours_200 = rate_for(&rates, first).map(|r| (200.0 / r).round() as i64);

    Ok(view! {
        <div class="power">
            #[key(tier.as_str())]
            for tier in GpuTier::ALL {
                let checked = picked.contains(&tier);
                let next_csv = if checked {
                    picked
                        .iter()
                        .filter(|g| **g != tier)
                        .map(|g| g.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                } else {
                    let mut next = picked.clone();
                    next.push(tier);
                    next.iter().map(|g| g.as_str()).collect::<Vec<_>>().join(",")
                };
                <label class=(if checked { "checked" } else { "" })>
                    <input
                        type="checkbox"
                        checked=(checked)
                        @change=$(|_e| {
                            if next_csv.is_empty() {
                                toast.set(Some("Pick at least one supported GPU.".to_owned()));
                            } else {
                                let d = draft.get();
                                draft.set(TemplateDraft {
                                    id: d.id,
                                    name: d.name,
                                    description: d.description,
                                    hardware_csv: next_csv.clone(),
                                    idle_str: d.idle_str,
                                    cap_str: d.cap_str,
                                    install_timeout_str: d.install_timeout_str,
                                    on_lost: d.on_lost,
                                    high_mem: d.high_mem,
                                    user_folders_text: d.user_folders_text,
                                    secrets_csv: d.secrets_csv,
                                    install_sh: d.install_sh,
                                    start_sh: d.start_sh,
                                    service: d.service,
                                    local_port: d.local_port,
                                    vm_port: d.vm_port,
                                    health: d.health,
                                });
                            }
                        })
                    >
                    <b>(tier.friendly_label())</b>
                    <span>(tier.display_name()) " · " (rate_text(rate_for(&rates, tier), "credits/h"))</span>
                </label>
            }
        </div>
        if let Some(hours_200) = hours_200 {
            <p class="f hint" style="margin-top:10px">
                "With "
                (first.display_name())
                " ("
                (first.friendly_label().to_lowercase())
                "), 200 monthly credits cover about "
                (hours_200)
                " hours."
            </p>
        }
    })
}

#[shard]
async fn secrets_picker(
    cx: &Cx,
    available: Vec<String>,
    secrets_csv: String,
    draft: Signal<TemplateDraft>,
) -> Result<impl View> {
    let picked: Vec<String> = secrets_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let stored: HashSet<String> = available.iter().cloned().collect();
    let mut all_names = available;
    for p in &picked {
        if !all_names.contains(p) {
            all_names.push(p.clone());
        }
    }

    Ok(view! {
        <div class="chips">
            #[key(sec)]
            for sec in &all_names {
                let is_on = picked.contains(sec);
                let is_missing = !stored.contains(sec);
                let next_csv = if is_on {
                    picked
                        .iter()
                        .filter(|x| *x != sec)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(",")
                } else {
                    let mut next = picked.clone();
                    next.push(sec.clone());
                    next.join(",")
                };
                let cls = match (is_on, is_missing) {
                    (true, true) => "chip-toggle missing on",
                    (true, false) => "chip-toggle on",
                    (false, true) => "chip-toggle missing",
                    (false, false) => "chip-toggle",
                };
                <label
                    class=(cls)
                    title=(if is_missing { "Not in your keyring yet" } else { "Stored in keyring" })
                >
                    <input
                        type="checkbox"
                        checked=(is_on)
                        @change=$(|_e| {
                            let d = draft.get();
                            draft.set(TemplateDraft {
                                id: d.id,
                                name: d.name,
                                description: d.description,
                                hardware_csv: d.hardware_csv,
                                idle_str: d.idle_str,
                                cap_str: d.cap_str,
                                install_timeout_str: d.install_timeout_str,
                                on_lost: d.on_lost,
                                high_mem: d.high_mem,
                                user_folders_text: d.user_folders_text,
                                secrets_csv: next_csv.clone(),
                                install_sh: d.install_sh,
                                start_sh: d.start_sh,
                                service: d.service,
                                local_port: d.local_port,
                                vm_port: d.vm_port,
                                health: d.health,
                            });
                        })
                    >
                    (sec.clone())
                    if is_missing { " · missing" }
                </label>
            }
            <a class="chip-add" href=(href!(crate::secrets::page).query([("add", "1")]))>
                "+ New secret"
            </a>
        </div>
    })
}

#[shard]
async fn cap_stepper(cx: &Cx, cap_str: String, draft: Signal<TemplateDraft>) -> Result<impl View> {
    let cur = cap_str.trim().parse::<f64>().unwrap_or(1.0);
    let cap_dec = format!("{:.0}", (cur - 1.0).max(1.0));
    let cap_inc = format!("{:.0}", (cur + 1.0).max(1.0));
    Ok(view! {
        <div class="stepper">
            <button
                type="button"
                aria-label="Decrease budget cap"
                @click=$(|_e| {
                    let d = draft.get();
                    draft.set(TemplateDraft {
                        id: d.id,
                        name: d.name,
                        description: d.description,
                        hardware_csv: d.hardware_csv,
                        idle_str: d.idle_str,
                        cap_str: cap_dec.clone(),
                        install_timeout_str: d.install_timeout_str,
                        on_lost: d.on_lost,
                        high_mem: d.high_mem,
                        user_folders_text: d.user_folders_text,
                        secrets_csv: d.secrets_csv,
                        install_sh: d.install_sh,
                        start_sh: d.start_sh,
                        service: d.service,
                        local_port: d.local_port,
                        vm_port: d.vm_port,
                        health: d.health,
                    });
                })
            >
                "−"
            </button>
            <span class="stepper-val">
                <input
                    id="e-cap"
                    type="number"
                    min="1"
                    step="1"
                    :value=$(draft.read().cap_str.to_owned())
                    @input=$(|e: Event| {
                        let d = draft.get();
                        draft.set(TemplateDraft {
                            id: d.id,
                            name: d.name,
                            description: d.description,
                            hardware_csv: d.hardware_csv,
                            idle_str: d.idle_str,
                            cap_str: e.target.value,
                            install_timeout_str: d.install_timeout_str,
                            on_lost: d.on_lost,
                            high_mem: d.high_mem,
                            user_folders_text: d.user_folders_text,
                            secrets_csv: d.secrets_csv,
                            install_sh: d.install_sh,
                            start_sh: d.start_sh,
                            service: d.service,
                            local_port: d.local_port,
                            vm_port: d.vm_port,
                            health: d.health,
                        });
                    })
                >
                <span class="unit">"credits per run"</span>
            </span>
            <button
                type="button"
                aria-label="Increase budget cap"
                @click=$(|_e| {
                    let d = draft.get();
                    draft.set(TemplateDraft {
                        id: d.id,
                        name: d.name,
                        description: d.description,
                        hardware_csv: d.hardware_csv,
                        idle_str: d.idle_str,
                        cap_str: cap_inc.clone(),
                        install_timeout_str: d.install_timeout_str,
                        on_lost: d.on_lost,
                        high_mem: d.high_mem,
                        user_folders_text: d.user_folders_text,
                        secrets_csv: d.secrets_csv,
                        install_sh: d.install_sh,
                        start_sh: d.start_sh,
                        service: d.service,
                        local_port: d.local_port,
                        vm_port: d.vm_port,
                        health: d.health,
                    });
                })
            >
                "+"
            </button>
        </div>
    })
}

/// Measured hourly rate of `gpu`, if the manager has seen one.
fn measured_rate(cx: &Cx, gpu: GpuTier) -> Option<f64> {
    let rates = context::<Arc<ManagerState>>(cx)
        .db
        .gpu_rates()
        .unwrap_or_default();
    rate_for(&rates, gpu)
}

#[shard]
async fn cap_hint(cx: &Cx, draft: TemplateDraft) -> Result<impl View> {
    let first = draft
        .hardware_csv
        .split(',')
        .find_map(GpuTier::parse)
        .unwrap_or(GpuTier::Cpu);
    let cap = draft.cap_str.trim().parse::<f64>().unwrap_or(1.0).max(1.0);
    let secs = measured_rate(cx, first).map(|r| ((cap / r) * 3600.0).round() as i64);
    Ok(view! {
        if let Some(secs) = secs {
            <p class="hint">
                "That's about " (format_duration_secs(secs)) " on " (first.display_name()) "."
            </p>
        }
    })
}

#[shard]
async fn yaml_preview(
    cx: &Cx,
    template_id: String,
    allow_new_id: bool,
    draft: TemplateDraft,
) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let base = if allow_new_id {
        Template {
            id: draft.id.clone(),
            name: draft.name.clone(),
            description: draft.description.clone(),
            icon: "term".to_owned(),
            tint: "sage".to_owned(),
            hardware: vec![GpuTier::Cpu],
            high_mem: false,
            user_folders: Vec::new(),
            secrets: Vec::new(),
            contract: ServiceContract {
                service: ServiceKind::Shell,
                local_port: None,
                vm_port: None,
                health: None,
            },
            idle_minutes: 10,
            budget_per_session: 5.0,
            install_timeout_secs: 1800,
            health_timeout_secs: 600,
            on_lost: OnLost::Notify,
            typical_phases_secs: [10, 60, 0, 10],
        }
    } else {
        mgr.get_template(&template_id)?
    };
    let saved_lines = render_template_yaml_lines(&base);
    let preview_template = draft.to_template(&base, allow_new_id).unwrap_or(base);
    let now_lines = render_template_yaml_lines(&preview_template);

    let yaml_plain: String = now_lines
        .iter()
        .map(|(k, v)| match v {
            None => k.clone(),
            Some(val) => format!("{k}: {val}"),
        })
        .collect::<Vec<_>>()
        .join("\n");

    let rows: Vec<(String, Option<String>, bool)> = now_lines
        .into_iter()
        .enumerate()
        .map(|(i, (k, v))| {
            let changed = saved_lines.get(i).map(|(_, sv)| sv != &v).unwrap_or(true);
            (k, v, changed)
        })
        .collect();
    let display_id = preview_template.id;

    Ok(view! {
        <div class="f">
            <span class="f-name" style="display:flex;justify-content:space-between;max-width:none">
                "template.yaml"
                <button
                    type="button"
                    class="link"
                    style="font-size:13.5px"
                    data-copy=(yaml_plain)
                >
                    "Copy"
                </button>
            </span>
            <pre class="yaml">
                for (k, v, changed) in &rows {
                    if *changed {
                        <span class="chg">
                            match v {
                                None => { <span class="k">(k.clone())</span> }
                                Some(val) => {
                                    <span class="k">(k.clone()) ": "</span>
                                    (val.clone())
                                }
                            }
                        </span>
                        "\n"
                    } else {
                        match v {
                            None => {
                                <span class="k">(k.clone())</span>
                                "\n"
                            }
                            Some(val) => {
                                <span class="k">(k.clone()) ": "</span>
                                (val.clone())
                                "\n"
                            }
                        }
                    }
                }
            </pre>
            <p class="hint">
                "Agents read the same thing with "
                <code>"cm template show " (display_id) " --json"</code>
                "."
            </p>
        </div>
    })
}

#[shard]
async fn dirty_status(cx: &Cx, template_id: String, draft: TemplateDraft) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let saved = mgr.get_template(&template_id)?;
    let saved_install = mgr
        .read_script(&template_id, ScriptKind::Install)
        .ok()
        .flatten()
        .unwrap_or_default();
    let saved_start = mgr
        .read_script(&template_id, ScriptKind::Start)
        .ok()
        .flatten()
        .unwrap_or_default();
    let saved_draft = TemplateDraft::from_template(&saved, saved_install, saved_start);
    let dirty = saved_draft != draft;
    let pods = mgr
        .db
        .list_pods_for_template(&template_id)
        .unwrap_or_default();
    let running_n = mgr
        .db
        .active_sessions()?
        .into_iter()
        .filter(|s| s.template_id == template_id)
        .count();
    let text = if dirty {
        if !pods.is_empty() {
            let pod_word = if pods.len() == 1 { "pod" } else { "pods" };
            if running_n > 0 {
                format!(
                    "Unsaved · applies to all {} {pod_word} on next start ({running_n} running keep old settings until then).",
                    pods.len()
                )
            } else {
                format!(
                    "Unsaved · applies to all {} {pod_word} on next start.",
                    pods.len()
                )
            }
        } else {
            "Unsaved changes".to_owned()
        }
    } else {
        String::new()
    };

    Ok(view! {
        <span class="state" style="flex-basis:100%">(text)</span>
    })
}

#[procedure]
pub async fn delete_template_proc(cx: &Cx, template_id: String) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.remove_template(&template_id) {
        Ok(()) => Ok(Ok(format!(
            "Template '{template_id}' deleted. Return to All templates."
        ))),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn save_template_proc(cx: &Cx, draft: TemplateDraft) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let base = match mgr.get_template(&draft.id) {
        Ok(t) => t,
        Err(e) => return Ok(Err(e.to_string())),
    };
    let updated = match draft.to_template(&base, false) {
        Ok(t) => t,
        Err(e) => return Ok(Err(e)),
    };
    let saved = match mgr.upsert_template(updated) {
        Ok(t) => t,
        Err(e) => return Ok(Err(e.to_string())),
    };

    let existing_install = mgr
        .read_script(&saved.id, ScriptKind::Install)
        .ok()
        .flatten();
    if (!draft.install_sh.trim().is_empty() || existing_install.is_some())
        && let Err(e) = mgr.write_script(&saved.id, ScriptKind::Install, &draft.install_sh)
    {
        return Ok(Err(e.to_string()));
    }

    let existing_start = mgr.read_script(&saved.id, ScriptKind::Start).ok().flatten();
    if (!draft.start_sh.trim().is_empty() || existing_start.is_some())
        && let Err(e) = mgr.write_script(&saved.id, ScriptKind::Start, &draft.start_sh)
    {
        return Ok(Err(e.to_string()));
    }

    Ok(Ok(format!("{} saved. The next start uses it.", saved.name)))
}

#[procedure]
pub async fn create_template_proc(cx: &Cx, draft: TemplateDraft) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let blank = Template {
        id: draft.id.clone(),
        name: draft.name.clone(),
        description: draft.description.clone(),
        icon: "term".to_owned(),
        tint: "sage".to_owned(),
        hardware: vec![GpuTier::Cpu],
        high_mem: false,
        user_folders: Vec::new(),
        secrets: Vec::new(),
        contract: ServiceContract {
            service: ServiceKind::Shell,
            local_port: None,
            vm_port: None,
            health: None,
        },
        idle_minutes: 10,
        budget_per_session: 5.0,
        install_timeout_secs: 1800,
        health_timeout_secs: 600,
        on_lost: OnLost::Notify,
        typical_phases_secs: [10, 60, 0, 10],
    };
    let created = match draft.to_template(&blank, true) {
        Ok(t) => t,
        Err(e) => return Ok(Err(e)),
    };
    if mgr.get_template(&created.id).is_ok() {
        return Ok(Err(format!("Template '{}' already exists.", created.id)));
    }
    let saved = match mgr.upsert_template(created) {
        Ok(t) => t,
        Err(e) => return Ok(Err(e.to_string())),
    };
    if !draft.install_sh.trim().is_empty()
        && let Err(e) = mgr.write_script(&saved.id, ScriptKind::Install, &draft.install_sh)
    {
        return Ok(Err(e.to_string()));
    }
    if !draft.start_sh.trim().is_empty()
        && let Err(e) = mgr.write_script(&saved.id, ScriptKind::Start, &draft.start_sh)
    {
        return Ok(Err(e.to_string()));
    }
    Ok(Ok(format!(
        "{} created. Click All templates to browse.",
        saved.name
    )))
}

#[procedure]
pub async fn backup_now_proc(cx: &Cx, template_id: String) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.manual_backup(&template_id).await {
        Ok(Some(bytes)) => Ok(Ok(format!("Backup saved ({bytes} bytes)."))),
        Ok(None) => Ok(Ok("No user folders exist on the VM yet.".to_owned())),
        Err(e) => Ok(Err(e.to_string())),
    }
}
