use std::sync::Arc;

use chrono::{DateTime, Utc};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::{href, page, query_params};
use topcoat::runtime::{Event, Signal, connected, procedure, record, shard, signal};
use topcoat::view::{View, emit, live, view};

use crate::manager::ManagerState;
use crate::ui_icons::{key_icon_sm, trash_icon};

#[topcoat::router::query_params(error = bad_request)]
pub struct SecretsQuery {
    pub add: Option<String>,
}

#[record]
#[derive(Clone, Default)]
struct SecretModalState {
    open: bool,
    replace: bool,
    locked_name: bool,
    name: String,
    value: String,
    show_value: bool,
    /// Comma-separated template IDs selected in the modal.
    templates_csv: String,
}

#[record]
#[derive(Clone)]
struct SecretsViewArgs {
    modal: SecretModalState,
    confirm_delete: String,
}

fn format_updated(ts: Option<DateTime<Utc>>) -> String {
    let Some(dt) = ts else {
        return "stored".to_owned();
    };
    let now = Utc::now();
    if dt.date_naive() == now.date_naive() {
        "updated today".to_owned()
    } else if dt.date_naive() == (now - chrono::Duration::days(1)).date_naive() {
        "updated yesterday".to_owned()
    } else {
        format!("updated {}", dt.format("%b %-d"))
    }
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let query = query_params::<SecretsQuery>(cx).ok();
    let initial_add = query.and_then(|q| q.add.clone());
    let initial_modal = match initial_add.as_deref() {
        Some("1") | Some("true") => SecretModalState {
            open: true,
            ..Default::default()
        },
        Some(name) if !name.trim().is_empty() => SecretModalState {
            open: true,
            locked_name: true,
            name: name.trim().to_ascii_uppercase(),
            ..Default::default()
        },
        _ => SecretModalState::default(),
    };

    let modal = signal(cx, || initial_modal);
    let confirm_delete = signal(cx, String::new);
    let toast = signal(cx, || None::<String>);

    let cur_toast = toast.get();
    let toast_for_live = toast.clone();

    Ok(view! {
        secrets_live(
            args: $(SecretsViewArgs {
                modal: modal.get(),
                confirm_delete: confirm_delete.get(),
            }),
            modal: modal,
            confirm_delete: confirm_delete,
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
async fn secrets_live(
    cx: &Cx,
    args: SecretsViewArgs,
    modal: Signal<SecretModalState>,
    confirm_delete: Signal<String>,
    toast: Signal<Option<String>>,
) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx).clone();
    let mut rx = mgr.subscribe_ui();

    Ok(live! {
        loop {
            let modal = modal.clone();
            let confirm_delete = confirm_delete.clone();
            let toast = toast.clone();
            let cur_modal = args.modal.clone();
            let del_name = args.confirm_delete.clone();
            let closed_modal = SecretModalState::default();

            let templates = mgr.list_templates()?;
            let stored = mgr.list_secrets()?;
            let missing = mgr.list_missing_secrets()?;

            let tpl_name = |tid: &str| -> String {
                templates
                    .iter()
                    .find(|t| t.id == tid)
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| tid.to_owned())
            };

            let del_used_by: Vec<String> = if del_name.is_empty() {
                Vec::new()
            } else {
                templates
                    .iter()
                    .filter(|t| t.secrets.iter().any(|s| s == &del_name))
                    .map(|t| t.name.clone())
                    .collect()
            };

            let selected_tpls: Vec<String> = cur_modal
                .templates_csv
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();

            let has_rows = !missing.is_empty() || !stored.is_empty();
            let open_new_modal = SecretModalState {
                open: true,
                replace: false,
                locked_name: false,
                name: String::new(),
                value: String::new(),
                show_value: false,
                templates_csv: String::new(),
            };

            let token = emit! {
                <section aria-label="Secrets">
                    <div class="prof-head">
                        <div>
                            <h1>"Secrets"</h1>
                            <p>"API keys and tokens your pods need. Values never leave your OS keyring except to reach the pod that uses them."</p>
                        </div>
                        <button
                            type="button"
                            class="btn"
                            @click=$(|_e| modal.set(open_new_modal.clone()))
                        >
                            "+ Add secret"
                        </button>
                    </div>

                    <div class="sec-facts">
                        <div class="card sec-fact">
                            <span class="ic sm" style="background:var(--sage-bg);color:var(--sage-text)" aria-hidden="true">
                                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                                    <rect x="5" y="10.5" width="14" height="9.5" rx="2.5"></rect>
                                    <path d="M8.5 10.5V8a3.5 3.5 0 0 1 7 0v2.5"></path>
                                </svg>
                            </span>
                            <div>
                                <b>"Stored in your OS keyring"</b>
                                <small>"Never written to templates, YAML or the database."</small>
                            </div>
                        </div>
                        <div class="card sec-fact">
                            <span class="ic sm" style="background:var(--blue-bg);color:var(--blue-text)" aria-hidden="true">
                                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                                    <path d="M5 12h14M13 6l6 6-6 6"></path>
                                </svg>
                            </span>
                            <div>
                                <b>"Injected as env vars"</b>
                                <small>"Via /content/cm/secrets.env (mode 0600), only for templates that ask for them."</small>
                            </div>
                        </div>
                        <div class="card sec-fact">
                            <span class="ic sm" style="background:var(--warm-bg);color:var(--warm-text)" aria-hidden="true">
                                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                                    <path d="M3.5 12s3-6 8.5-6 8.5 6 8.5 6-3 6-8.5 6-8.5-6-8.5-6z"></path>
                                    <path d="M4 20L20 4"></path>
                                </svg>
                            </span>
                            <div>
                                <b>"Redacted from logs"</b>
                                <small>"Values are masked in setup logs, History and " <code>"cm logs"</code> "."</small>
                            </div>
                        </div>
                    </div>

                    <div class="card sec-table">
                        if !has_rows {
                            <div class="empty">
                                "No secrets yet. Add tokens like " <b>"HF_TOKEN"</b> " so your templates can download models."
                            </div>
                        } else {
                            <div class="sec-row head">
                                <span></span>
                                <span>"Name"</span>
                                <span>"Used by"</span>
                                <span></span>
                            </div>

                            #[key(sec.name)]
                            for sec in &missing {
                                let sname = sec.name.clone();
                                let add_missing_modal = SecretModalState {
                                    open: true,
                                    replace: false,
                                    locked_name: true,
                                    name: sname.clone(),
                                    value: String::new(),
                                    show_value: false,
                                    templates_csv: sec.used_by.join(","),
                                };
                                <div class="sec-row missing">
                                    key_icon_sm(missing: true)
                                    <div>
                                        <span class="secret-key">(sname.clone())</span>
                                        <small style="color:var(--red)">"Missing · pods asking for it cannot start until added"</small>
                                    </div>
                                    <div class="chips">
                                        #[key(tid)]
                                        for tid in &sec.used_by {
                                            <a
                                                class="chip"
                                                href=(href!(crate::templates::page).query([("id", tid.as_str()), ("edit", "1")]))
                                            >
                                                (tpl_name(tid))
                                            </a>
                                        }
                                    </div>
                                    <div class="sec-acts">
                                        <button
                                            type="button"
                                            class="btn small"
                                            @click=$(|_e| modal.set(add_missing_modal.clone()))
                                        >
                                            "Add value"
                                        </button>
                                    </div>
                                </div>
                            }

                            #[key(sec.name)]
                            for sec in &stored {
                                let sname = sec.name.clone();
                                let sname_del = sec.name.clone();
                                let replace_modal = SecretModalState {
                                    open: true,
                                    replace: true,
                                    locked_name: true,
                                    name: sname.clone(),
                                    value: String::new(),
                                    show_value: false,
                                    templates_csv: sec.used_by.join(","),
                                };
                                let updated_lbl = format_updated(sec.updated_at);
                                <div class="sec-row">
                                    key_icon_sm(missing: false)
                                    <div>
                                        <span class="secret-key">(sname.clone())</span>
                                        <small>"•••••••••••• · " (updated_lbl)</small>
                                    </div>
                                    <div>
                                        if sec.used_by.is_empty() {
                                            <span class="muted" style="font-size:13px">"Not used by any template"</span>
                                        } else {
                                            <div class="chips">
                                                #[key(tid)]
                                                for tid in &sec.used_by {
                                                    <a
                                                        class="chip"
                                                        href=(href!(crate::templates::page).query([("id", tid.as_str()), ("edit", "1")]))
                                                    >
                                                        (tpl_name(tid))
                                                    </a>
                                                }
                                            </div>
                                        }
                                    </div>
                                    <div class="sec-acts">
                                        <button
                                            type="button"
                                            class="btn soft small"
                                            @click=$(|_e| modal.set(replace_modal.clone()))
                                        >
                                            "Replace"
                                        </button>
                                        <button
                                            type="button"
                                            class="btn quiet-danger"
                                            @click=$(|_e| confirm_delete.set(sname_del.clone()))
                                        >
                                            "Delete"
                                        </button>
                                    </div>
                                </div>
                            }
                        }
                    </div>

                    <p class="hint" style="margin-top:12px">
                        "Agents can do the same with "
                        <button
                            type="button"
                            class="code"
                            data-copy="cm secret set HF_TOKEN"
                            style="font:12px ui-monospace,Menlo,monospace"
                            @click=$(|_e| toast.set(Some("Copied cm secret set HF_TOKEN".to_owned())))
                        >
                            "cm secret set HF_TOKEN"
                        </button>
                        " (reads the value from stdin)."
                    </p>

                    if cur_modal.open {
                        let cancel_modal = closed_modal.clone();
                        let save_close_modal = closed_modal.clone();
                        <div class="modal-backdrop">
                            <div class="dlg" role="dialog" aria-modal="true" aria-labelledby="sec-h">
                                <h2 id="sec-h">
                                    if cur_modal.replace {
                                        "Replace " (cur_modal.name.clone())
                                    } else if cur_modal.locked_name {
                                        "Add " (cur_modal.name.clone())
                                    } else {
                                        "Add secret"
                                    }
                                </h2>
                                <p class="dlg-sub">
                                    if cur_modal.replace {
                                        "The new value overwrites the old one in your OS keyring. Running pods get it on their next start."
                                    } else {
                                        "Saved straight to your OS keyring. You won't see the value again here."
                                    }
                                </p>

                                <div class="f" style="margin-top:16px">
                                    <label for="sec-name">"Name"</label>
                                    <input
                                        class="input mono-in"
                                        id="sec-name"
                                        placeholder="HF_TOKEN"
                                        readonly=(cur_modal.locked_name)
                                        style="max-width:none"
                                        :value=$(modal.read().name.to_owned())
                                        @input=$(|e: Event| {
                                            let m = modal.get();
                                            modal.set(SecretModalState {
                                                open: m.open,
                                                replace: m.replace,
                                                locked_name: m.locked_name,
                                                name: e.target.value,
                                                value: m.value,
                                                show_value: m.show_value,
                                                templates_csv: m.templates_csv,
                                            });
                                        })
                                    >
                                    <p class="hint">
                                        "Uppercase letters, digits and underscores. Scripts read it as "
                                        <code>"$NAME"</code>
                                        "."
                                    </p>
                                </div>

                                <div class="f">
                                    <label for="sec-val">"Value"</label>
                                    <div class="pw">
                                        <input
                                            class="input"
                                            id="sec-val"
                                            type=(if cur_modal.show_value { "text" } else { "password" })
                                            placeholder="Paste the value"
                                            autocomplete="off"
                                            :value=$(modal.read().value.to_owned())
                                            @input=$(|e: Event| {
                                                let m = modal.get();
                                                modal.set(SecretModalState {
                                                    open: m.open,
                                                    replace: m.replace,
                                                    locked_name: m.locked_name,
                                                    name: m.name,
                                                    value: e.target.value,
                                                    show_value: m.show_value,
                                                    templates_csv: m.templates_csv,
                                                });
                                            })
                                        >
                                        <button
                                            type="button"
                                            class="btn soft small"
                                            @click=$(|_e| {
                                                let m = modal.get();
                                                modal.set(SecretModalState {
                                                    open: m.open,
                                                    replace: m.replace,
                                                    locked_name: m.locked_name,
                                                    name: m.name,
                                                    value: m.value,
                                                    show_value: !m.show_value,
                                                    templates_csv: m.templates_csv,
                                                });
                                            })
                                        >
                                            if cur_modal.show_value { "Hide" } else { "Show" }
                                        </button>
                                    </div>
                                </div>

                                if !templates.is_empty() {
                                    <div class="f">
                                        <span class="f-name">"Give it to these templates"</span>
                                        <div class="chips">
                                            #[key(t.id)]
                                            for t in &templates {
                                                let tid = t.id.clone();
                                                let checked = selected_tpls.iter().any(|x| x == &tid);
                                                let next_csv = if checked {
                                                    selected_tpls
                                                        .iter()
                                                        .filter(|x| *x != &tid)
                                                        .cloned()
                                                        .collect::<Vec<_>>()
                                                        .join(",")
                                                } else {
                                                    let mut next = selected_tpls.clone();
                                                    next.push(tid.clone());
                                                    next.join(",")
                                                };
                                                let cls = if checked { "chip-toggle on" } else { "chip-toggle" };
                                                <label class=(cls) style="font-family:inherit">
                                                    <input
                                                        type="checkbox"
                                                        checked=(checked)
                                                        @change=$(|_e| {
                                                            let m = modal.get();
                                                            modal.set(SecretModalState {
                                                                open: m.open,
                                                                replace: m.replace,
                                                                locked_name: m.locked_name,
                                                                name: m.name,
                                                                value: m.value,
                                                                show_value: m.show_value,
                                                                templates_csv: next_csv.clone(),
                                                            });
                                                        })
                                                    >
                                                    (t.name.clone())
                                                </label>
                                            }
                                        </div>
                                    </div>
                                }

                                <div class="dlg-foot">
                                    <button
                                        type="button"
                                        class="btn soft"
                                        @click=$(|_e| modal.set(cancel_modal.clone()))
                                    >
                                        "Cancel"
                                    </button>
                                    <button
                                        type="button"
                                        class="btn"
                                        @click=$(async |_e| {
                                            let m = modal.get();
                                            let res = save_secret_full_proc(
                                                m.name.clone(),
                                                m.value.clone(),
                                                m.templates_csv.clone(),
                                            ).await;
                                            if res.is_ok() {
                                                modal.set(save_close_modal.clone());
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
                        </div>
                    }

                    if !del_name.is_empty() {
                        <div class="modal-backdrop">
                            <div class="dlg narrow" role="dialog" aria-modal="true" aria-labelledby="del-sec-h">
                                trash_icon()
                                <h2 id="del-sec-h">"Delete " (del_name.clone()) "?"</h2>
                                <p class="dlg-body">
                                    "It's removed from your OS keyring. "
                                    if del_used_by.is_empty() {
                                        "No template uses it."
                                    } else {
                                        <b>(del_used_by.join(", "))</b>
                                        " will show it as missing until you add it again."
                                    }
                                </p>
                                <div class="dlg-foot">
                                    <button
                                        type="button"
                                        class="btn soft"
                                        @click=$(|_e| confirm_delete.set("".to_owned()))
                                    >
                                        "Cancel"
                                    </button>
                                    let target = del_name.clone();
                                    <button
                                        type="button"
                                        class="btn danger"
                                        @click=$(async |_e| {
                                            let res = delete_secret_page_proc(target.clone()).await;
                                            confirm_delete.set("".to_owned());
                                            if res.is_ok() {
                                                toast.set(Some(res.unwrap()));
                                            } else {
                                                toast.set(Some(res.unwrap_err()));
                                            }
                                        })
                                    >
                                        "Delete secret"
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

#[procedure]
pub async fn save_secret_full_proc(
    cx: &Cx,
    name: String,
    value: String,
    templates_csv: String,
) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let clean: String = name
        .trim()
        .to_ascii_uppercase()
        .chars()
        .map(|c| {
            if c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let tpl_ids: Vec<String> = templates_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    match mgr.set_secret_with_templates(&clean, &value, Some(tpl_ids)) {
        Ok(()) => Ok(Ok(format!("{clean} saved in your OS keyring."))),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn delete_secret_page_proc(cx: &Cx, name: String) -> Result<Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.delete_secret(&name) {
        Ok(()) => Ok(Ok(format!("{name} deleted from keyring."))),
        Err(e) => Ok(Err(e.to_string())),
    }
}
