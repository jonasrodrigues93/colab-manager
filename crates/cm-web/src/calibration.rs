//! Hardware calibration: brings up one short VM per accelerator type, reads
//! its hardware and Colab's hourly rate, then turns it off. The list of types
//! stays fixed (`GpuTier::ALL`); the numbers shown for each come from here or
//! from pods the user runs.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use cm_colab::ColabAssignment;
use cm_core::budget::format_rate;
use cm_core::templates::gpu_is_eligible;
use cm_core::{
    CalibItem, CalibStep, CalibrationStatus, CmError, DEFAULT_ALLOC_TIMEOUT_SECS, EventKind,
    GpuMeasurement, GpuRate, GpuTier, MeasureSource, Result, parse_vm_probe,
};
use topcoat::context::{Cx, context};
use topcoat::runtime::{Signal, connected, procedure, shard, signal};
use topcoat::view::{View, component, emit, live, view};
use tracing::{info, warn};

use crate::manager::{ManagerState, VM_PROBE_SCRIPT};

/// Colab session names used by calibration VMs. Pods use `cm-<pod>`, and pod
/// ids cannot contain this prefix's double dash.
const CALIB_PREFIX: &str = "cm--calib-";
/// How long to wait for Colab to report the new VM's hourly rate.
const RATE_WAIT_SECS: u64 = 120;
const RATE_POLL_SECS: u64 = 10;

/// Order in which types are measured: cheapest first.
const CALIB_ORDER: [GpuTier; 8] = [
    GpuTier::Cpu,
    GpuTier::T4,
    GpuTier::L4,
    GpuTier::V5E1,
    GpuTier::V6E1,
    GpuTier::A100,
    GpuTier::G4,
    GpuTier::H100,
];

fn calib_session_name(gpu: GpuTier) -> String {
    format!("{CALIB_PREFIX}{}", gpu.as_str())
}

/// A failed `colab new` that means "no capacity right now" rather than a bug.
fn is_capacity_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    ["503", "rejected", "timed out", "unavailable", "quota", "capacity"]
        .iter()
        .any(|k| m.contains(k))
}

fn short_error(msg: &str) -> String {
    let m = msg.to_ascii_lowercase();
    if m.contains("timed out") {
        "Colab did not hand over a VM in time".to_owned()
    } else if m.contains("503") {
        "Colab has no capacity right now (HTTP 503)".to_owned()
    } else if m.contains("rejected") {
        "Colab rejected this accelerator for the account".to_owned()
    } else {
        let line = msg.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or(msg);
        line.chars().take(160).collect()
    }
}

impl ManagerState {
    pub fn calibration_status(&self) -> CalibrationStatus {
        self.calibration.lock().unwrap().clone()
    }

    /// Types a calibration measures by default: every fixed type the account
    /// may allocate.
    pub fn calibratable_gpus(&self) -> Vec<GpuTier> {
        let eligible = self.eligible_gpus_now();
        CALIB_ORDER
            .into_iter()
            .filter(|g| gpu_is_eligible(*g, eligible.as_deref()))
            .collect()
    }

    /// Calibratable types still missing their hardware or their cost.
    pub fn unmeasured_gpus(&self) -> Vec<GpuTier> {
        let measured = self.db.gpu_measurements().unwrap_or_default();
        let rates = self.db.gpu_rates().unwrap_or_default();
        self.calibratable_gpus()
            .into_iter()
            .filter(|g| {
                !measured.iter().any(|m| m.gpu == *g) || !rates.iter().any(|r| r.gpu == *g)
            })
            .collect()
    }

    pub fn dismiss_calibration_prompt(&self) -> Result<()> {
        self.db.set_calibration_prompt_dismissed(true)?;
        self.notify_ui();
        Ok(())
    }

    /// Start measuring `gpus` (all calibratable types when empty) in the
    /// background, one VM at a time.
    pub async fn start_calibration(self: &Arc<Self>, gpus: Vec<GpuTier>) -> Result<()> {
        let gpus = if gpus.is_empty() {
            self.calibratable_gpus()
        } else {
            CALIB_ORDER
                .into_iter()
                .filter(|g| gpus.contains(g))
                .collect()
        };
        if gpus.is_empty() {
            return Err(CmError::Validation("nothing to calibrate".to_owned()));
        }
        if self.calibration.lock().unwrap().running {
            return Err(CmError::Conflict("a calibration is already running".to_owned()));
        }
        if !self.colab.auth_status().await.authenticated {
            return Err(CmError::Validation(
                "sign in to Google Colab first".to_owned(),
            ));
        }
        if !self.db.active_sessions()?.is_empty() {
            return Err(CmError::Conflict(
                "turn off every pod first: the cost of each type can only be read while its VM is the only one running"
                    .to_owned(),
            ));
        }
        let usage = self.colab.get_usage().await?;
        if usage.assignments_count > 0 {
            return Err(CmError::Conflict(format!(
                "Colab has {} VM(s) running on this account; turn them off first so each cost can be read",
                usage.assignments_count
            )));
        }
        let limits = self.db.spending_limits()?;
        if usage.balance_cu < limits.min_balance_cu {
            return Err(CmError::Validation(format!(
                "balance {:.1} is below the minimum of {:.0} credits",
                usage.balance_cu, limits.min_balance_cu
            )));
        }

        {
            let mut cal = self.calibration.lock().unwrap();
            if cal.running {
                return Err(CmError::Conflict("a calibration is already running".to_owned()));
            }
            *cal = CalibrationStatus {
                running: true,
                cancel_requested: false,
                items: gpus
                    .iter()
                    .map(|g| CalibItem {
                        gpu: *g,
                        step: CalibStep::Waiting,
                        detail: String::new(),
                    })
                    .collect(),
                started_at: Some(Utc::now()),
                finished_at: None,
            };
        }
        let names = gpus
            .iter()
            .map(|g| g.display_name())
            .collect::<Vec<_>>()
            .join(", ");
        let _ = self.db.record_event(
            EventKind::You,
            None,
            "You started a hardware calibration.",
            &format!("One short VM each: {names}."),
        );
        self.notify_ui();

        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.run_calibration(gpus).await;
        });
        Ok(())
    }

    pub fn cancel_calibration(&self) -> Result<()> {
        let mut cal = self.calibration.lock().unwrap();
        if !cal.running {
            return Err(CmError::Conflict("no calibration is running".to_owned()));
        }
        cal.cancel_requested = true;
        drop(cal);
        self.notify_ui();
        Ok(())
    }

    fn set_calib_step(&self, gpu: GpuTier, step: CalibStep, detail: impl Into<String>) {
        {
            let mut cal = self.calibration.lock().unwrap();
            if let Some(item) = cal.items.iter_mut().find(|i| i.gpu == gpu) {
                item.step = step;
                item.detail = detail.into();
            }
        }
        self.notify_ui();
    }

    fn calib_cancelled(&self) -> bool {
        self.calibration.lock().unwrap().cancel_requested
    }

    async fn run_calibration(self: Arc<Self>, gpus: Vec<GpuTier>) {
        let alloc_timeout = Duration::from_secs(
            self.db
                .alloc_timeout_secs()
                .unwrap_or(DEFAULT_ALLOC_TIMEOUT_SECS),
        );
        let mut spent_cu = 0.0;
        for gpu in gpus {
            if self.calib_cancelled() {
                self.set_calib_step(gpu, CalibStep::Skipped, "Cancelled");
                continue;
            }
            spent_cu += self.calibrate_one(gpu, alloc_timeout).await;
        }

        let summary = {
            let mut cal = self.calibration.lock().unwrap();
            cal.running = false;
            cal.finished_at = Some(Utc::now());
            let count = |s: CalibStep| cal.items.iter().filter(|i| i.step == s).count();
            format!(
                "{} measured, {} unavailable, {} failed, {} skipped · about {:.1} credits.",
                count(CalibStep::Done),
                count(CalibStep::Unavailable),
                count(CalibStep::Failed),
                count(CalibStep::Skipped),
                spent_cu
            )
        };
        info!("calibration finished: {summary}");
        let _ = self.db.record_event(
            EventKind::System,
            None,
            "Hardware calibration finished.",
            &summary,
        );
        self.notify_ui();
    }

    /// Measures one type. Returns the credits its VM is estimated to have used.
    async fn calibrate_one(&self, gpu: GpuTier, alloc_timeout: Duration) -> f64 {
        let name = calib_session_name(gpu);
        self.set_calib_step(gpu, CalibStep::Allocating, "");
        // Billing is counted from the request, not from READY: the
        // allocation wait is part of what the VM costs.
        let requested_at = Utc::now();
        if let Err(e) = self
            .colab
            .new_session(&name, gpu, false, alloc_timeout)
            .await
        {
            let msg = e.to_string();
            warn!(gpu = %gpu.display_name(), "calibration allocation failed: {msg}");
            // A killed `colab new` may still have allocated the VM.
            let _ = self.colab.stop_session(&name).await;
            let step = if is_capacity_error(&msg) {
                CalibStep::Unavailable
            } else {
                CalibStep::Failed
            };
            self.set_calib_step(gpu, step, short_error(&msg));
            return 0.0;
        }

        self.set_calib_step(gpu, CalibStep::Probing, "");
        let mut notes: Vec<String> = Vec::new();
        let mut hw_ok = false;
        match self
            .colab
            .exec_bash_timeout(&name, VM_PROBE_SCRIPT, Duration::from_secs(60))
            .await
        {
            Ok(out) => match parse_vm_probe(&out, Utc::now()) {
                Some(usage) => {
                    let m = GpuMeasurement::from_usage(gpu, &usage, MeasureSource::Calibration);
                    hw_ok = self.db.upsert_gpu_measurement(&m).is_ok();
                }
                None => notes.push("hardware not readable".to_owned()),
            },
            Err(e) => notes.push(format!("hardware probe failed: {}", short_error(&e.to_string()))),
        }

        let mut rate = None;
        if !self.calib_cancelled() {
            self.set_calib_step(gpu, CalibStep::ReadingRate, "");
            rate = self.read_single_vm_rate().await;
            match rate {
                Some(r) => {
                    let _ = self
                        .db
                        .upsert_gpu_rate(gpu, r, MeasureSource::Calibration);
                }
                None => notes.push("cost not reported by Colab".to_owned()),
            }
        }

        self.set_calib_step(gpu, CalibStep::Stopping, "");
        if let Err(e) = self.colab.stop_session(&name).await {
            warn!(gpu = %gpu.display_name(), "calibration stop failed: {e}");
            notes.push("VM may still be running; it is retried automatically".to_owned());
        }
        let hours = (Utc::now() - requested_at).num_seconds().max(0) as f64 / 3600.0;
        let spent = rate.map(|r| r * hours).unwrap_or(0.0);

        let mut detail = match rate {
            Some(r) => format!("{} cr/h", format_rate(r)),
            None => String::new(),
        };
        if !notes.is_empty() {
            if !detail.is_empty() {
                detail.push_str(" · ");
            }
            detail.push_str(&notes.join(" · "));
        }
        let step = if hw_ok || rate.is_some() {
            CalibStep::Done
        } else {
            CalibStep::Failed
        };
        self.set_calib_step(gpu, step, detail);
        spent
    }

    /// Colab only reports the account's total rate; it is this VM's rate
    /// while it is the only one running.
    async fn read_single_vm_rate(&self) -> Option<f64> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(RATE_WAIT_SECS);
        loop {
            if let Ok(u) = self.colab.get_usage().await
                && u.assignments_count == 1
                && u.rate_cu_h > 0.0
            {
                return Some(u.rate_cu_h);
            }
            if tokio::time::Instant::now() >= deadline || self.calib_cancelled() {
                return None;
            }
            tokio::time::sleep(Duration::from_secs(RATE_POLL_SECS)).await;
        }
    }

    /// Turns off calibration VMs left behind by a crash or a failed stop.
    pub(crate) async fn stop_stray_calibration_vms(&self, remote: &[ColabAssignment]) {
        if self.calibration.lock().unwrap().running {
            return;
        }
        for a in remote.iter().filter(|a| a.name.starts_with(CALIB_PREFIX)) {
            warn!(session = %a.name, "stopping leftover calibration VM");
            let _ = self.colab.stop_session(&a.name).await;
        }
    }
}

// ---------------------------------------------------------------- UI

fn gb(mb: u64) -> String {
    format!("{:.0} GB", mb as f64 / 1024.0)
}

fn step_class(step: CalibStep) -> &'static str {
    match step {
        CalibStep::Done => "status on",
        CalibStep::Unavailable | CalibStep::Skipped | CalibStep::Waiting => "status off",
        CalibStep::Failed => "status err",
        _ => "status prep",
    }
}

#[component]
async fn progress_list(cx: &Cx, items: Vec<CalibItem>) -> topcoat::Result<impl View> {
    Ok(view! {
        <ul class="calib-list">
            #[key(item.gpu.as_str())]
            for item in &items {
                <li>
                    <b>(item.gpu.display_name())</b>
                    <span class=(step_class(item.step))><i></i>(item.step.label())</span>
                    if !item.detail.is_empty() {
                        <small>(item.detail.clone())</small>
                    }
                </li>
            }
        </ul>
    })
}

/// First-run prompt on the dashboard: shown after sign-in while nothing has
/// been measured, and as a progress dialog for a calibration started from it.
#[component]
pub async fn calibration_prompt(cx: &Cx) -> topcoat::Result<impl View> {
    let watching = signal(cx, || false);
    let toast = signal(cx, || None::<String>);
    Ok(view! {
        calibration_prompt_live(
            watching_val: $(watching.get()),
            toast_val: $(toast.get()),
            watching: watching.clone(),
            toast: toast.clone(),
        )
    })
}

#[shard]
async fn calibration_prompt_live(
    cx: &Cx,
    watching_val: bool,
    toast_val: Option<String>,
    watching: Signal<bool>,
    toast: Signal<Option<String>>,
) -> topcoat::Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx).clone();
    let mut rx = mgr.subscribe_ui();

    Ok(live! {
        loop {
            let watching = watching.clone();
            let toast = toast.clone();
            let snap = mgr.snapshot()?;
            let cal = snap.calibration.clone();
            let nothing_measured = snap.gpu_measurements.is_empty() && snap.gpu_rates.is_empty();
            let prompt = snap.auth_authenticated
                && nothing_measured
                && !snap.calibration_prompt_dismissed
                && !cal.running
                && cal.started_at.is_none()
                && !watching_val;
            let show_progress = watching_val && cal.started_at.is_some();
            let types = mgr
                .calibratable_gpus()
                .iter()
                .map(|g| g.display_name())
                .collect::<Vec<_>>()
                .join(", ");
            let busy = !snap.pods.iter().all(|pv| pv.active_session.is_none());

            let token = emit! {
                if prompt || show_progress {
                    <div class="modal-backdrop">
                        <div class="dlg" role="dialog" aria-modal="true" aria-labelledby="calib-h">
                            <h2 id="calib-h">
                                if show_progress { "Calibrating hardware" } else { "Measure Colab's hardware" }
                            </h2>
                            if prompt {
                                <p class="dlg-sub">"Nothing has been measured yet, so GPU memory, CPUs and cost per hour are unknown."</p>
                                <div class="dlg-body">
                                    <p>
                                        "colab-manager can start one short VM of each type, read its hardware and Colab's hourly rate, then turn it off: "
                                        <b>(types.clone())</b>
                                        "."
                                    </p>
                                    <p style="margin-top:8px">
                                        "VMs run one at a time, about 3–5 minutes each. Expect a few credits in total; G4, A100 and H100 cost the most. Types Colab has no capacity for are skipped. You can recalibrate any time in Settings."
                                    </p>
                                    if busy {
                                        <p style="margin-top:8px;color:var(--red)">"Turn off running pods first."</p>
                                    }
                                    if let Some(msg) = toast_val.clone() {
                                        <p style="margin-top:8px;color:var(--red)">(msg)</p>
                                    }
                                </div>
                                <div class="dlg-foot">
                                    <button
                                        type="button"
                                        class="btn soft"
                                        @click=$(async |_e| {
                                            let r = dismiss_calibration_prompt_proc().await;
                                            toast.set(r.err());
                                        })
                                    >
                                        "Not now"
                                    </button>
                                    <button
                                        type="button"
                                        class="btn"
                                        disabled=(busy)
                                        @click=$(async |_e| {
                                            let res = start_calibration_proc("".to_owned()).await;
                                            if res.is_ok() {
                                                toast.set(None);
                                                watching.set(true);
                                            } else {
                                                toast.set(Some(res.unwrap_err()));
                                            }
                                        })
                                    >
                                        "Calibrate now"
                                    </button>
                                </div>
                            } else {
                                <p class="dlg-sub">
                                    if cal.running {
                                        "One VM at a time. You can keep using the dashboard; starts wait until this ends."
                                    } else {
                                        "Done. The numbers now show when you pick a GPU, and in Settings."
                                    }
                                </p>
                                progress_list(items: cal.items.clone())
                                <div class="dlg-foot">
                                    if cal.running {
                                        <button
                                            type="button"
                                            class="btn quiet-danger"
                                            disabled=(cal.cancel_requested)
                                            @click=$(async |_e| {
                                                let r = cancel_calibration_proc().await;
                                                toast.set(r.err());
                                            })
                                        >
                                            if cal.cancel_requested { "Cancelling…" } else { "Cancel" }
                                        </button>
                                        <button type="button" class="btn soft" @click=$(|_e| watching.set(false))>
                                            "Run in background"
                                        </button>
                                    } else {
                                        <button type="button" class="btn" @click=$(|_e| watching.set(false))>
                                            "Close"
                                        </button>
                                    }
                                </div>
                            }
                        </div>
                    </div>
                }
            }?;

            if !connected(cx) {
                break Ok(token);
            }
            let _ = rx.recv().await;
        }
    })
}

/// Settings section: measured hardware per type, with calibration controls.
#[component]
pub async fn calibration_card(cx: &Cx) -> topcoat::Result<impl View> {
    let toast = signal(cx, || None::<String>);
    Ok(view! {
        calibration_card_live(toast_val: $(toast.get()), toast: toast.clone())
    })
}

fn measured_cells(
    gpu: GpuTier,
    measurements: &[GpuMeasurement],
    rates: &[GpuRate],
) -> (String, String, String, String, String, String, String) {
    let dash = || "—".to_owned();
    let m = measurements.iter().find(|m| m.gpu == gpu);
    let r = rates.iter().find(|r| r.gpu == gpu);
    let chip = m
        .map(|m| m.gpu_name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(dash);
    let vram = m.filter(|m| m.vram_mb > 0).map(|m| gb(m.vram_mb)).unwrap_or_else(dash);
    let ram = m.map(|m| gb(m.ram_mb)).unwrap_or_else(dash);
    let cpus = m.map(|m| m.vcpus.to_string()).unwrap_or_else(dash);
    let disk = m.map(|m| format!("{} GB", m.disk_gb)).unwrap_or_else(dash);
    let rate = r
        .map(|r| format!("{} cr/h", format_rate(r.rate_cu_h)))
        .unwrap_or_else(dash);
    let newest = match (m.map(|m| (m.measured_at, m.source)), r.map(|r| (r.measured_at, r.source))) {
        (Some(a), Some(b)) => Some(if a.0 >= b.0 { a } else { b }),
        (a, b) => a.or(b),
    };
    let when = newest
        .map(|(at, src)| {
            let by = match src {
                MeasureSource::Calibration => "calibration",
                MeasureSource::Run => "your run",
            };
            format!(
                "{} · {by}",
                at.with_timezone(&chrono::Local).format("%b %-d, %H:%M")
            )
        })
        .unwrap_or_else(|| "Not measured".to_owned());
    (chip, vram, ram, cpus, disk, rate, when)
}

#[shard]
async fn calibration_card_live(
    cx: &Cx,
    toast_val: Option<String>,
    toast: Signal<Option<String>>,
) -> topcoat::Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx).clone();
    let mut rx = mgr.subscribe_ui();

    Ok(live! {
        loop {
            let toast = toast.clone();
            let snap = mgr.snapshot()?;
            let cal = snap.calibration.clone();
            let eligible = snap.eligible_gpus.clone();
            let busy = snap.pods.iter().any(|pv| pv.active_session.is_some());
            let can_start = snap.auth_authenticated && !cal.running && !busy;
            let rows: Vec<(GpuTier, bool, Option<CalibItem>)> = CALIB_ORDER
                .into_iter()
                .map(|g| {
                    let item = cal.items.iter().find(|i| i.gpu == g).cloned();
                    (g, gpu_is_eligible(g, eligible.as_deref()), item)
                })
                .collect();

            let token = emit! {
                <section class="card side-card set-section" id="set-hardware">
                    <div class="card-head">
                        <h2>"Hardware"</h2>
                        if cal.running {
                            <span class="status prep"><i></i>"Calibrating"</span>
                        }
                    </div>
                    <p style="font-size:14px;color:var(--ink-2);padding:0 20px">
                        "What each Colab type offers and costs per hour, as last measured. Pods you run update these numbers too. Calibrating starts one short VM per type, one at a time."
                    </p>
                    <div class="hw-table-wrap">
                        <table class="hw-table">
                            <thead>
                                <tr>
                                    <th>"Type"</th>
                                    <th>"Chip"</th>
                                    <th>"VRAM"</th>
                                    <th>"RAM"</th>
                                    <th>"vCPUs"</th>
                                    <th>"Disk"</th>
                                    <th>"Cost"</th>
                                    <th>"Measured"</th>
                                    <th></th>
                                </tr>
                            </thead>
                            <tbody>
                                #[key(row.0.as_str())]
                                for row in rows {
                                    let (gpu, ok, item) = row;
                                    let (chip, vram, ram, cpus, disk, rate, when) =
                                        measured_cells(gpu, &snap.gpu_measurements, &snap.gpu_rates);
                                    let gpu_key = gpu.as_str().to_owned();
                                    let toast = toast.clone();
                                    <tr>
                                        <td><b>(gpu.display_name())</b></td>
                                        <td>(chip)</td>
                                        <td>(vram)</td>
                                        <td>(ram)</td>
                                        <td>(cpus)</td>
                                        <td>(disk)</td>
                                        <td>(rate)</td>
                                        <td class="muted">
                                            if let Some(ref it) = item && (cal.running || it.step != CalibStep::Done) {
                                                <span class=(step_class(it.step))><i></i>(it.step.label())</span>
                                                if !it.detail.is_empty() {
                                                    <small style="display:block">(it.detail.clone())</small>
                                                }
                                            } else if !ok {
                                                "Not available on this account"
                                            } else {
                                                (when)
                                            }
                                        </td>
                                        <td>
                                            if ok {
                                                <button
                                                    type="button"
                                                    class="btn small soft"
                                                    disabled=(!can_start)
                                                    @click=$(async |_e| {
                                                        let res = start_calibration_proc(gpu_key.clone()).await;
                                    if res.is_ok() { toast.set(Some(res.unwrap())); } else { toast.set(Some(res.unwrap_err())); }
                                                    })
                                                >
                                                    "Measure"
                                                </button>
                                            }
                                        </td>
                                    </tr>
                                }
                            </tbody>
                        </table>
                    </div>
                    <div class="save" style="padding:14px 20px 18px">
                        if cal.running {
                            <button
                                type="button"
                                class="btn quiet-danger"
                                disabled=(cal.cancel_requested)
                                @click=$(async |_e| {
                                    let r = cancel_calibration_proc().await;
                                                toast.set(r.err());
                                })
                            >
                                if cal.cancel_requested { "Cancelling…" } else { "Cancel calibration" }
                            </button>
                        } else {
                            <button
                                type="button"
                                class="btn"
                                id="calibrate-all"
                                disabled=(!can_start)
                                @click=$(async |_e| {
                                    let res = start_calibration_proc("".to_owned()).await;
                                    if res.is_ok() { toast.set(Some(res.unwrap())); } else { toast.set(Some(res.unwrap_err())); }
                                })
                            >
                                "Calibrate all"
                            </button>
                        }
                        <span class="state">
                            if busy && !cal.running {
                                "Turn off running pods to calibrate."
                            } else if !snap.auth_authenticated {
                                "Sign in to calibrate."
                            } else if let Some(msg) = toast_val.clone() {
                                (msg)
                            } else {
                                "About 3–5 minutes and a few credits per type."
                            }
                        </span>
                    </div>
                </section>
            }?;

            if !connected(cx) {
                break Ok(token);
            }
            let _ = rx.recv().await;
        }
    })
}

/// `gpu`: one type's id (e.g. `a100`), or empty for every calibratable type.
#[procedure]
pub async fn start_calibration_proc(cx: &Cx, gpu: String) -> topcoat::Result<std::result::Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx).clone();
    let gpus = match gpu.trim() {
        "" => Vec::new(),
        g => match GpuTier::parse(g) {
            Some(t) => vec![t],
            None => return Ok(Err(format!("Unknown type '{g}'."))),
        },
    };
    match mgr.start_calibration(gpus).await {
        Ok(()) => Ok(Ok("Calibration started.".to_owned())),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn cancel_calibration_proc(cx: &Cx) -> topcoat::Result<std::result::Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.cancel_calibration() {
        Ok(()) => Ok(Ok("Cancelling after the current VM is turned off.".to_owned())),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[procedure]
pub async fn dismiss_calibration_prompt_proc(cx: &Cx) -> topcoat::Result<std::result::Result<String, String>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    match mgr.dismiss_calibration_prompt() {
        Ok(()) => Ok(Ok(String::new())),
        Err(e) => Ok(Err(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cm_colab::MockColabClient;
    use cm_core::{AppPaths, Database};

    fn test_state(mock: Arc<MockColabClient>) -> Arc<ManagerState> {
        let root = std::env::temp_dir().join(format!("cm-calib-test-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths {
            config_dir: root.join("config"),
            templates_dir: root.join("config/templates"),
            data_dir: root.join("data"),
            userdata_dir: root.join("data/userdata"),
            db_path: root.join("data/state.db"),
            logs_dir: root.join("data/logs"),
            colab_adc_file: root.join("config/colab-adc.json"),
            colab_sessions_file: root.join("colab-sessions.json"),
            daemon_host: "127.0.0.1".to_owned(),
            daemon_port: 0,
            pod_port_range: None,
        };
        paths.ensure_dirs().unwrap();
        let db = Database::open(&paths.db_path).unwrap();
        ManagerState::new(paths, db, mock, false).unwrap()
    }

    #[tokio::test]
    async fn calibration_measures_each_type_and_stops_its_vm() {
        let mock = Arc::new(MockColabClient::default());
        {
            let mut st = mock.state.lock().unwrap();
            st.rate_cu_h = 2.7;
            st.fail_gpu = vec![GpuTier::G4];
            st.bash_outputs.push_back(Ok("gpu_name=NVIDIA L4\nvram_used_mb=0\nvram_total_mb=23034\n\
                 gpu_util=0\ncpu_util=1\nram_used_mb=900\nram_total_mb=54234\nvcpus=12\n\
                 disk_used_mb=40000\ndisk_total_mb=241000\n"
                .to_owned()));
        }
        let state = test_state(Arc::clone(&mock));
        state
            .start_calibration(vec![GpuTier::G4, GpuTier::L4])
            .await
            .unwrap();
        // Pods cannot start while it runs.
        assert!(state.ensure_not_calibrating_for_test().is_err());

        for _ in 0..200 {
            if !state.calibration_status().running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let cal = state.calibration_status();
        assert!(!cal.running);
        // Measured cheapest first.
        assert_eq!(
            cal.items.iter().map(|i| (i.gpu, i.step)).collect::<Vec<_>>(),
            vec![
                (GpuTier::L4, CalibStep::Done),
                (GpuTier::G4, CalibStep::Unavailable)
            ]
        );
        let m = state.db.gpu_measurements().unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].gpu, m[0].vram_mb, m[0].source), (GpuTier::L4, 23034, MeasureSource::Calibration));
        let r = state.db.gpu_rates().unwrap();
        assert_eq!((r[0].gpu, r[0].rate_cu_h, r[0].source), (GpuTier::L4, 2.7, MeasureSource::Calibration));
        assert!(mock.state.lock().unwrap().active.is_empty(), "calibration VMs must be stopped");
    }

    #[test]
    fn classifies_capacity_errors() {
        assert!(is_capacity_error("colab new -s x --gpu G4 timed out"));
        assert!(is_capacity_error("Backend returned HTTP 503 while allocating G4"));
        assert!(is_capacity_error("Backend rejected accelerator 'G4'."));
        assert!(!is_capacity_error("failed to run colab: No such file"));
    }

    #[test]
    fn calibration_names_cannot_clash_with_pods() {
        assert!(cm_core::validate_pod_id("-calib-a100").is_err());
        assert_eq!(calib_session_name(GpuTier::A100), "cm--calib-a100");
    }
}
