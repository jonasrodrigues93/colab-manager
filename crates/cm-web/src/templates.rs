use std::collections::BTreeMap;
use std::sync::Arc;

use cm_core::budget::{format_duration_secs, format_rate};
use cm_core::templates::render_template_yaml_lines;
use cm_core::{GpuTier, ServiceContract, ServiceKind, SessionState, Template};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::{href, page, query_params};
use topcoat::runtime::{Event, Signal, procedure, record, shard, signal};
use topcoat::view::{View, ViewExt, view};

use crate::manager::ManagerState;
use crate::ui_home::{start_machine_proc, stop_machine_proc};
use crate::ui_icons::{chevron, template_icon};

#[topcoat::router::query_params(error = bad_request)]
pub struct TemplatesQuery {
    pub id: Option<String>,
}

#[record]
#[derive(Clone, PartialEq)]
pub struct TemplateDraft {
    pub id: String,
    pub name: String,
    pub description: String,
    pub gpu_csv: String,
    pub idle_str: String,
    pub cap_str: String,
    pub service: String,
    pub setup: String,
    pub local_port: String,
    pub vm_port: String,
    pub health: String,
    pub sync_csv: String,
}

impl TemplateDraft {
    fn from_template(t: &Template) -> Self {
        let gpu_csv = t
            .gpu
            .iter()
            .map(|g| g.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let sync_csv = t
            .pre_stop_sync
            .iter()
            .filter(|(_, enabled)| **enabled)
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join("|");
        Self {
            id: t.id.clone(),
            name: t.name.clone(),
            description: t.description.clone(),
            gpu_csv,
            idle_str: t.idle_minutes.to_string(),
            cap_str: format!("{:.0}", t.budget_per_session),
            service: t.contract.service.as_str().to_owned(),
            setup: t.setup.clone(),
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
            sync_csv,
        }
    }

    fn to_template(&self, base: &Template) -> std::result::Result<Template, String> {
        let gpu: Vec<GpuTier> = self
            .gpu_csv
            .split(',')
            .filter(|s| !s.trim().is_empty())
            .filter_map(GpuTier::parse)
            .collect();
        if gpu.is_empty() {
            return Err("Pick at least one machine power tier.".to_owned());
        }
        let idle_minutes = self
            .idle_str
            .trim()
            .parse::<u32>()
            .unwrap_or(base.idle_minutes)
            .clamp(5, 60);
        let cap: f64 = self
            .cap_str
            .trim()
            .parse::<f64>()
            .map_err(|_| "Session credit limit must be a number.".to_owned())?;
        if cap < 1.0 {
            return Err("Session credit limit must be at least 1.".to_owned());
        }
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

        let enabled_sync: Vec<&str> = self
            .sync_csv
            .split('|')
            .filter(|s| !s.trim().is_empty())
            .collect();
        let mut pre_stop_sync = BTreeMap::new();
        for k in base.pre_stop_sync.keys() {
            pre_stop_sync.insert(k.clone(), enabled_sync.contains(&k.as_str()));
        }

        Ok(Template {
            id: base.id.clone(),
            name: self.name.trim().to_owned(),
            description: self.description.trim().to_owned(),
            icon: base.icon.clone(),
            tint: base.tint.clone(),
            gpu,
            high_mem: base.high_mem,
            setup: self.setup.trim().to_owned(),
            contract: ServiceContract {
                service,
                local_port,
                vm_port,
                health,
            },
            idle_minutes,
            budget_per_session: cap,
            pre_stop_sync,
            on_ready: base.on_ready.clone(),
            pre_stop: base.pre_stop.clone(),
            typical_phases_secs: base.typical_phases_secs,
        })
    }
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let snap = mgr.snapshot()?;
    let selected = {
        let query = query_params::<TemplatesQuery>(cx)?;
        query
            .id
            .clone()
            .filter(|id| snap.templates.iter().any(|t| t.template.id == *id))
    }
    .or_else(|| snap.templates.first().map(|t| t.template.id.clone()))
    .unwrap_or_else(|| "workbench".to_owned());

    let selected_tv = snap
        .templates
        .iter()
        .find(|t| t.template.id == selected)
        .cloned()
        .or_else(|| snap.templates.first().cloned());

    let Some(tv) = selected_tv else {
        return Ok(view! {
            <div class="card empty">
                <p style="margin-bottom:8px;color:var(--ink);font-weight:600">
                    "No templates registered yet."
                </p>
                <p>
                    "Templates (with their service contract and setup script) are created by agents via "
                    <code>"cm template create"</code>
                    " or YAML files in "
                    <code>"~/.config/colab-manager/templates/"</code>
                    ". Once created, you can inspect usage, adjust VM hardware and credit rules, and start or stop them here."
                </p>
            </div>
        }
        .boxed());
    };

    let draft = signal(cx, || TemplateDraft::from_template(&tv.template));
    let adv_open = signal(cx, || false);
    let toast = signal(cx, || None::<String>);

    let ready_min = tv.template.typical_ready_minutes();
    let last_label = tv
        .last_used_label
        .clone()
        .unwrap_or_else(|| "Never".to_owned());
    let sync_keys: Vec<String> = tv.template.pre_stop_sync.keys().cloned().collect();
    let cur_toast = toast.get();

    Ok(view! {
        <div class="p-layout">
            <nav class="p-list" aria-label="Templates">
                #[key(item.template.id)]
                for item in &snap.templates {
                    let is_cur = item.template.id == tv.template.id;
                    let state_word = match item.active_session.as_ref().map(|s| s.state) {
                        Some(SessionState::Ready | SessionState::Idle) => "Running",
                        Some(SessionState::Creating | SessionState::Setup) => "Getting ready",
                        Some(SessionState::Stopping) => "Turning off",
                        _ => "Off",
                    };
                    <a
                        href=(href!(crate::templates::page).query([("id", item.template.id.as_str())]))
                        aria-current=(if is_cur { "true" } else { "false" })
                    >
                        template_icon(icon: item.template.icon.clone(), tint: item.template.tint.clone())
                        <span>
                            <b>(item.template.name.clone())</b>
                            <small>(state_word)</small>
                        </span>
                    </a>
                }
            </nav>

            <form class="card editor" onsubmit="return false">
                editor_header(
                    icon: tv.template.icon.clone(),
                    tint: tv.template.tint.clone(),
                    ready_min: ready_min,
                    last_label: last_label,
                    draft: $(draft.get()),
                )

                <div class="group">
                    <h3>"About"</h3>
                    <p>"How it shows up for you and your agents."</p>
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
                                        gpu_csv: d.gpu_csv,
                                        idle_str: d.idle_str,
                                        cap_str: d.cap_str,
                                        service: d.service,
                                        setup: d.setup,
                                        local_port: d.local_port,
                                        vm_port: d.vm_port,
                                        health: d.health,
                                        sync_csv: d.sync_csv,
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
                                        gpu_csv: d.gpu_csv,
                                        idle_str: d.idle_str,
                                        cap_str: d.cap_str,
                                        service: d.service,
                                        setup: d.setup,
                                        local_port: d.local_port,
                                        vm_port: d.vm_port,
                                        health: d.health,
                                        sync_csv: d.sync_csv,
                                    });
                                })
                            >
                        </div>
                    </div>
                </div>

                <div class="group">
                    <h3>"Machine power"</h3>
                    <p>"Pick one or more, in order of preference. If the first is busy, the next one is used."</p>
                    power_picker(
                        gpu_csv: $(draft.read().gpu_csv.to_owned()),
                        draft: draft.clone(),
                        toast: toast.clone(),
                    )
                </div>

                <div class="group">
                    <h3>"Saving credits"</h3>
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
                                    gpu_csv: d.gpu_csv,
                                    idle_str: e.target.value,
                                    cap_str: d.cap_str,
                                    service: d.service,
                                    setup: d.setup,
                                    local_port: d.local_port,
                                    vm_port: d.vm_port,
                                    health: d.health,
                                    sync_csv: d.sync_csv,
                                });
                            })
                        >
                    </div>

                    <div class="f">
                        <label for="e-cap">"Never spend more than"</label>
                        <div class="row" style="align-items:center;gap:10px">
                            <input
                                class="input short"
                                id="e-cap"
                                type="number"
                                min="1"
                                :value=$(draft.read().cap_str.to_owned())
                                @input=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(TemplateDraft {
                                        id: d.id,
                                        name: d.name,
                                        description: d.description,
                                        gpu_csv: d.gpu_csv,
                                        idle_str: d.idle_str,
                                        cap_str: e.target.value,
                                        service: d.service,
                                        setup: d.setup,
                                        local_port: d.local_port,
                                        vm_port: d.vm_port,
                                        health: d.health,
                                        sync_csv: d.sync_csv,
                                    });
                                })
                            >
                            <span class="muted">"credits in one session"</span>
                        </div>
                        cap_hint(draft: $(draft.get()))
                    </div>

                    if !sync_keys.is_empty() {
                        <div class="f">
                            <span class="f-name">"Before turning off, save to Google Drive"</span>
                            sync_picker(
                                keys: sync_keys,
                                sync_csv: $(draft.read().sync_csv.to_owned()),
                                draft: draft.clone(),
                            )
                        </div>
                    }
                </div>

                <button
                    type="button"
                    class=(if adv_open.get() { "adv-toggle open" } else { "adv-toggle" })
                    aria-expanded=(if adv_open.get() { "true" } else { "false" })
                    @click=$(|_e| adv_open.toggle())
                >
                    "Advanced "
                    <small>"connection, setup script, file for agents"</small>
                    chevron()
                </button>

                <div :hidden=$(!adv_open.get())>
                    <div class="row" style="margin-top:14px">
                        <div class="f">
                            <label for="e-service">"Service"</label>
                            <select
                                class="input"
                                id="e-service"
                                :value=$(draft.read().service.to_owned())
                                @change=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(TemplateDraft {
                                        id: d.id,
                                        name: d.name,
                                        description: d.description,
                                        gpu_csv: d.gpu_csv,
                                        idle_str: d.idle_str,
                                        cap_str: d.cap_str,
                                        service: e.target.value,
                                        setup: d.setup,
                                        local_port: d.local_port,
                                        vm_port: d.vm_port,
                                        health: d.health,
                                        sync_csv: d.sync_csv,
                                    });
                                })
                            >
                                <option value="comfyui">"ComfyUI"</option>
                                <option value="openai">"OpenAI-compatible (llama.cpp)"</option>
                                <option value="shell">"Terminal only"</option>
                            </select>
                        </div>
                        <div class="f">
                            <label for="e-setup">"Setup script"</label>
                            <input
                                class="input"
                                id="e-setup"
                                :value=$(draft.read().setup.to_owned())
                                @input=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(TemplateDraft {
                                        id: d.id,
                                        name: d.name,
                                        description: d.description,
                                        gpu_csv: d.gpu_csv,
                                        idle_str: d.idle_str,
                                        cap_str: d.cap_str,
                                        service: d.service,
                                        setup: e.target.value,
                                        local_port: d.local_port,
                                        vm_port: d.vm_port,
                                        health: d.health,
                                        sync_csv: d.sync_csv,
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
                                        gpu_csv: d.gpu_csv,
                                        idle_str: d.idle_str,
                                        cap_str: d.cap_str,
                                        service: d.service,
                                        setup: d.setup,
                                        local_port: e.target.value,
                                        vm_port: d.vm_port,
                                        health: d.health,
                                        sync_csv: d.sync_csv,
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
                                        gpu_csv: d.gpu_csv,
                                        idle_str: d.idle_str,
                                        cap_str: d.cap_str,
                                        service: d.service,
                                        setup: d.setup,
                                        local_port: d.local_port,
                                        vm_port: e.target.value,
                                        health: d.health,
                                        sync_csv: d.sync_csv,
                                    });
                                })
                            >
                        </div>
                        <div class="f">
                            <label for="e-health">"Health check path"</label>
                            <input
                                class="input"
                                id="e-health"
                                style="max-width:200px"
                                :value=$(draft.read().health.to_owned())
                                @input=$(|e: Event| {
                                    let d = draft.get();
                                    draft.set(TemplateDraft {
                                        id: d.id,
                                        name: d.name,
                                        description: d.description,
                                        gpu_csv: d.gpu_csv,
                                        idle_str: d.idle_str,
                                        cap_str: d.cap_str,
                                        service: d.service,
                                        setup: d.setup,
                                        local_port: d.local_port,
                                        vm_port: d.vm_port,
                                        health: e.target.value,
                                        sync_csv: d.sync_csv,
                                    });
                                })
                            >
                        </div>
                    </div>

                    yaml_preview(template_id: tv.template.id.clone(), draft: $(draft.get()))
                </div>

                <div class="save">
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
                        "Save"
                    </button>
                    if tv.active_session.is_some() {
                        <a class="btn soft" href=(href!(crate::page))>"View on Home"</a>
                        let tid_stop = tv.template.id.clone();
                        <button
                            type="button"
                            class="btn quiet-danger"
                            @click=$(async |_e| {
                                let msg = stop_machine_proc(tid_stop.clone()).await;
                                toast.set(Some(msg));
                            })
                        >
                            "Turn off"
                        </button>
                    } else {
                        let tid = tv.template.id.clone();
                        <button
                            type="button"
                            class="btn soft"
                            @click=$(async |_e| {
                                let res = start_machine_proc(tid.clone()).await;
                                if res.is_ok() {
                                    toast.set(Some(res.unwrap()));
                                } else {
                                    toast.set(Some(res.unwrap_err()));
                                }
                            })
                        >
                            "Start it"
                        </button>
                    }
                    dirty_status(template_id: tv.template.id.clone(), draft: $(draft.get()))
                </div>
            </form>
        </div>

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
    }.boxed())
}

#[shard]
async fn editor_header(
    cx: &Cx,
    icon: String,
    tint: String,
    ready_min: u64,
    last_label: String,
    draft: TemplateDraft,
) -> Result<impl View> {
    let first_gpu = draft
        .gpu_csv
        .split(',')
        .find_map(GpuTier::parse)
        .unwrap_or(GpuTier::Cpu);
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
        <div class="facts3">
            <div class="fact">
                <span>"Costs"</span>
                <b>(format_rate(first_gpu.rate_cu_per_hour()))</b>
                " "
                <span style="display:inline">"an hour"</span>
            </div>
            <div class="fact">
                <span>"Ready in"</span>
                <b>"~" (ready_min) " min"</b>
            </div>
            <div class="fact">
                <span>"Last used"</span>
                <b style="font-size:15px">(last_label)</b>
            </div>
        </div>
    })
}

#[shard]
async fn power_picker(
    cx: &Cx,
    gpu_csv: String,
    draft: Signal<TemplateDraft>,
    toast: Signal<Option<String>>,
) -> Result<impl View> {
    let picked: Vec<GpuTier> = gpu_csv.split(',').filter_map(GpuTier::parse).collect();
    let first = picked.first().copied().unwrap_or(GpuTier::Cpu);
    let hours_200 = (200.0 / first.rate_cu_per_hour()).round() as i64;

    Ok(view! {
        <div class="power">
            #[key(tier.as_str())]
            for tier in GpuTier::ALL {
                let idx = picked.iter().position(|g| *g == tier);
                let checked = idx.is_some();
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
                                toast.set(Some("Pick at least one machine power tier.".to_owned()));
                            } else {
                                let d = draft.get();
                                draft.set(TemplateDraft {
                                    id: d.id,
                                    name: d.name,
                                    description: d.description,
                                    gpu_csv: next_csv.clone(),
                                    idle_str: d.idle_str,
                                    cap_str: d.cap_str,
                                    service: d.service,
                                    setup: d.setup,
                                    local_port: d.local_port,
                                    vm_port: d.vm_port,
                                    health: d.health,
                                    sync_csv: d.sync_csv,
                                });
                            }
                        })
                    >
                    <b>(tier.friendly_label())</b>
                    <span>(tier.display_name()) " · " (format_rate(tier.rate_cu_per_hour())) " credits/h"</span>
                    if let Some(pos) = idx
                        && picked.len() > 1
                    {
                        <i class="order">(pos + 1)</i>
                    }
                </label>
            }
        </div>
        <p class="f hint" style="margin-top:10px">
            "With " (first.friendly_label().to_lowercase()) ", 200 credits last about " (hours_200) " hours."
        </p>
    })
}

#[shard]
async fn cap_hint(cx: &Cx, draft: TemplateDraft) -> Result<impl View> {
    let first = draft
        .gpu_csv
        .split(',')
        .find_map(GpuTier::parse)
        .unwrap_or(GpuTier::Cpu);
    let cap = draft.cap_str.trim().parse::<f64>().unwrap_or(1.0).max(1.0);
    let secs = ((cap / first.rate_cu_per_hour()) * 3600.0).round() as i64;
    Ok(view! {
        <p class="hint">
            "That's about " (format_duration_secs(secs)) " on the " (first.friendly_label().to_lowercase()) "."
        </p>
    })
}

#[shard]
async fn sync_picker(
    cx: &Cx,
    keys: Vec<String>,
    sync_csv: String,
    draft: Signal<TemplateDraft>,
) -> Result<impl View> {
    let enabled: Vec<String> = sync_csv
        .split('|')
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    Ok(view! {
        <div class="checks">
            #[key(k)]
            for k in &keys {
                let is_on = enabled.contains(k);
                let next_csv = if is_on {
                    enabled
                        .iter()
                        .filter(|x| *x != k)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("|")
                } else {
                    let mut next = enabled.clone();
                    next.push(k.clone());
                    next.join("|")
                };
                <label>
                    <input
                        type="checkbox"
                        checked=(is_on)
                        @change=$(|_e| {
                            let d = draft.get();
                            draft.set(TemplateDraft {
                                id: d.id,
                                name: d.name,
                                description: d.description,
                                gpu_csv: d.gpu_csv,
                                idle_str: d.idle_str,
                                cap_str: d.cap_str,
                                service: d.service,
                                setup: d.setup,
                                local_port: d.local_port,
                                vm_port: d.vm_port,
                                health: d.health,
                                sync_csv: next_csv.clone(),
                            });
                        })
                    >
                    (k.clone())
                </label>
            }
        </div>
    })
}

#[shard]
async fn yaml_preview(cx: &Cx, template_id: String, draft: TemplateDraft) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let base = mgr.get_template(&template_id)?;
    let saved_lines = render_template_yaml_lines(&base);
    let preview_template = draft.to_template(&base).unwrap_or(base);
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

    Ok(view! {
        <div class="f">
            <span class="f-name" style="display:flex;justify-content:space-between;max-width:none">
                "template.yaml"
                <button
                    type="button"
                    class="link"
                    style="font-size:14px"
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
                <code>"cm template show " (template_id) " --json"</code>
                "."
            </p>
        </div>
    })
}

#[shard]
async fn dirty_status(cx: &Cx, template_id: String, draft: TemplateDraft) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let saved = mgr.get_template(&template_id)?;
    let saved_draft = TemplateDraft::from_template(&saved);
    let dirty = saved_draft != draft;
    let is_on = mgr
        .db
        .active_sessions()?
        .into_iter()
        .any(|s| s.template_id == template_id);
    let text = if dirty {
        if is_on {
            "Unsaved. A machine that is on keeps its old settings."
        } else {
            "Unsaved changes"
        }
    } else {
        ""
    };

    Ok(view! {
        <span class="state">(text)</span>
    })
}

#[procedure]
pub async fn save_template_proc(cx: &Cx, draft: TemplateDraft) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let base = match mgr.get_template(&draft.id) {
        Ok(t) => t,
        Err(e) => return Ok(Err(e.to_string())),
    };
    let updated = match draft.to_template(&base) {
        Ok(t) => t,
        Err(e) => return Ok(Err(e)),
    };
    match mgr.upsert_template(updated) {
        Ok(saved) => Ok(Ok(format!("{} saved. The next start uses it.", saved.name))),
        Err(e) => Ok(Err(e.to_string())),
    }
}
