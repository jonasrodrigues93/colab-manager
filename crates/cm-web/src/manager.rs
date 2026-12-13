use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use cm_bridge::{BridgeManager, SshTunnel, check_http_health};
use cm_colab::{AuthMode, AuthStatus, ColabClient, PendingOAuthLogin};
use cm_core::budget::{
    accrue_cost, check_start_allowed, current_month_window, forecast_hours, format_duration_secs,
    prev_month_window, session_budget_exceeded,
};
use cm_core::models::{
    DEFAULT_ALLOC_TIMEOUT_SECS, GpuMeasurement, MAX_ALLOC_TIMEOUT_SECS, MIN_ALLOC_TIMEOUT_SECS,
    VmUsage, parse_vm_probe, rate_for,
};
use cm_core::secrets::{
    SecretInfo, delete_secret, format_secrets_env, get_secret, list_missing_secrets, list_secrets,
    redact, redact_credentials, set_secret,
};
use cm_core::templates::{
    ScriptKind, delete_template, load_all_templates, load_template, read_script, resolve_start_gpu,
    save_template, validate_template_id, write_script,
};
use cm_core::{
    AppPaths, CalibrationStatus, CmError, Database, EventKind, GpuTier, MeasureSource, HistorySnapshot, Lease, OnLost, PodRecord,
    PodView, Result, SessionRecord, SessionState, SetupPhase, SpendingLimits, StatusSnapshot,
    Template, TemplateView, WatchdogStatus, validate_pod_id,
};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

const WATCHDOG_TIMEOUT_SECS: u64 = 300;
const WATCHDOG_CHECK_SECS: u64 = 15;
const KEEPALIVE_INTERVAL_SECS: u64 = 60;
/// Prints the VM's resources as `key=value` lines (see `parse_vm_probe`).
/// GPU load is the highest of several samples over ~4 s, so short gaps
/// between steps of a job do not read as idle; CPU load is the average
/// over the same window, from `/proc/stat`.
pub(crate) const VM_PROBE_SCRIPT: &str = r#"cpu_ticks() { awk '/^cpu / {t=0; for (i=2; i<=NF; i++) t+=$i; print t, $5+$6}' /proc/stat; }
read t1 i1 <<< "$(cpu_ticks)"
nvidia-smi --query-gpu=name,memory.used,memory.total --format=csv,noheader,nounits 2>/dev/null | head -1 | awk -F', ' '{print "gpu_name=" $1; print "vram_used_mb=" $2; print "vram_total_mb=" $3}'
g=""
for n in 1 2 3 4 5; do
  u=$(nvidia-smi --query-gpu=utilization.gpu --format=csv,noheader,nounits 2>/dev/null | head -1 | tr -dc '0-9')
  if [ -n "$u" ] && { [ -z "$g" ] || [ "$u" -gt "$g" ]; }; then g=$u; fi
  sleep 0.8
done
[ -n "$g" ] && echo "gpu_util=$g"
read t2 i2 <<< "$(cpu_ticks)"
dt=$((t2 - t1)); [ "$dt" -gt 0 ] && echo "cpu_util=$(( 100 * (dt - (i2 - i1)) / dt ))"
awk '/^MemTotal:/ {t=$2} /^MemAvailable:/ {a=$2} END {print "ram_total_mb=" int(t/1024); print "ram_used_mb=" int((t-a)/1024)}' /proc/meminfo
echo "vcpus=$(nproc)"
df -BM --output=used,size /content | tail -1 | tr -d 'M' | awk '{print "disk_used_mb=" $1; print "disk_total_mb=" $2}'
"#;
/// GPU load (%) at or above which a running job counts as use of the pod.
const GPU_BUSY_PCT: u32 = 10;
/// How often running VMs are probed for the usage bars.
const VM_PROBE_INTERVAL_SECS: u64 = 60;
/// Attempts to reopen a ready pod's tunnel after a daemon restart.
const REATTACH_ATTEMPTS: u32 = 5;
const USAGE_SAMPLE_INTERVAL_SECS: u64 = 180;
const SUPERVISOR_TICK_SECS: u64 = 5;
const USERDATA_BACKUP_INTERVAL_SECS: u64 = 600;
const USERDATA_MAX_BYTES: u64 = 200 * 1024 * 1024;
const USERDATA_REMOTE_ARCHIVE: &str = "/content/cm/userdata.tar.gz";
const USERDATA_REMOTE_REL: &str = "content/cm/userdata.tar.gz";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupTrigger {
    Stop,
    Periodic,
    Manual,
}

impl BackupTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Periodic => "periodic",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PullResult {
    pub kind: &'static str,
    pub local_path: String,
    pub size_bytes: u64,
}

/// Log lines kept in memory per template.
const LOG_LINES_KEPT: usize = 250;
/// A template log file above this size is rotated to `<id>.log.1`.
const TEMPLATE_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone)]
struct LogChannel {
    lines: Vec<String>,
    tx: broadcast::Sender<String>,
}

impl Default for LogChannel {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            tx: broadcast::channel(128).0,
        }
    }
}

pub struct ManagerState {
    pub paths: AppPaths,
    pub db: Database,
    pub colab: Arc<dyn ColabClient>,
    pub bridges: BridgeManager,
    tunnels: Mutex<HashMap<String, SshTunnel>>,
    logs: Mutex<HashMap<String, LogChannel>>,
    backup_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    failed_keepalives: Mutex<HashSet<String>>,
    /// Latest resource reading per session id.
    vm_usage: Mutex<HashMap<String, VmUsage>>,
    watchdog: Mutex<WatchdogStatus>,
    auth_status: Mutex<AuthStatus>,
    pending_login: Mutex<Option<PendingOAuthLogin>>,
    last_usage_error: Mutex<Option<String>>,
    eligible_gpus: Mutex<Option<Vec<GpuTier>>>,
    /// Hardware calibration progress (see `calibration.rs`).
    pub(crate) calibration: Mutex<CalibrationStatus>,
    last_tick: Mutex<DateTime<Utc>>,
    ui_events: broadcast::Sender<()>,
    pub enable_tunnels: bool,
}

impl ManagerState {
    pub fn new(
        paths: AppPaths,
        db: Database,
        colab: Arc<dyn ColabClient>,
        enable_tunnels: bool,
    ) -> Result<Arc<Self>> {
        paths.ensure_dirs()?;
        remove_stale_ssh_keys(&paths, &db);
        // Bridges follow the daemon's listen address (CM_BRIDGE_HOST
        // overrides it): on a headless server bound to 0.0.0.0, pod ports
        // are reachable from the LAN like the dashboard.
        let bridge_host = std::env::var("CM_BRIDGE_HOST")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or_else(|| paths.daemon_host.clone());

        let (ui_events, _) = broadcast::channel(64);
        Ok(Arc::new(Self {
            paths,
            db,
            colab,
            bridges: BridgeManager::with_bind_host(bridge_host),
            tunnels: Mutex::new(HashMap::new()),
            logs: Mutex::new(HashMap::new()),
            backup_locks: Mutex::new(HashMap::new()),
            failed_keepalives: Mutex::new(HashSet::new()),
            watchdog: Mutex::new(WatchdogStatus {
                connected: true,
                last_heartbeat_at: None,
                last_error: None,
                timeout_secs: WATCHDOG_TIMEOUT_SECS,
            }),
            auth_status: Mutex::new(AuthStatus {
                authenticated: false,
                mode: AuthMode::None,
                email: None,
                detail: None,
            }),
            pending_login: Mutex::new(None),
            vm_usage: Mutex::new(HashMap::new()),
            last_usage_error: Mutex::new(None),
            eligible_gpus: Mutex::new(None),
            calibration: Mutex::new(CalibrationStatus::default()),
            last_tick: Mutex::new(Utc::now()),
            ui_events,
            enable_tunnels,
        }))
    }

    /// GPUs the account can allocate, as last reported by Colab.
    pub(crate) fn eligible_gpus_now(&self) -> Option<Vec<GpuTier>> {
        self.eligible_gpus.lock().unwrap().clone()
    }

    /// Starts are refused while a calibration runs: its cost reading needs
    /// its VM to be the only one on the account.
    fn ensure_not_calibrating(&self) -> Result<()> {
        if self.calibration.lock().unwrap().running {
            return Err(CmError::Conflict(
                "hardware calibration is running; wait for it to finish or cancel it in Settings"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn ensure_not_calibrating_for_test(&self) -> Result<()> {
        self.ensure_not_calibrating()
    }

    pub fn subscribe_ui(&self) -> broadcast::Receiver<()> {
        self.ui_events.subscribe()
    }

    pub fn notify_ui(&self) {
        let _ = self.ui_events.send(());
    }

    pub fn append_log(&self, template_id: &str, line: impl Into<String>) {
        let now = Utc::now();
        let line = redact_credentials(&line.into());
        let entry = format!("{}  {}", now.format("%H:%M:%S"), line);
        let mut logs = self.logs.lock().unwrap();
        // Seed the channel from the file before this line is written to it.
        let chan = self.log_channel(&mut logs, template_id);
        self.persist_log_line(
            template_id,
            &format!("{}  {}", now.format("%Y-%m-%d %H:%M:%S"), line),
        );
        if chan.lines.len() >= LOG_LINES_KEPT {
            chan.lines.remove(0);
        }
        chan.lines.push(entry.clone());
        let _ = chan.tx.send(entry);
        drop(logs);
        self.notify_ui();
    }

    pub fn recent_logs(&self, template_id: &str, tail: usize) -> Vec<String> {
        let mut logs = self.logs.lock().unwrap();
        let chan = self.log_channel(&mut logs, template_id);
        let start = chan.lines.len().saturating_sub(tail);
        chan.lines[start..].to_vec()
    }

    pub fn subscribe_logs(&self, template_id: &str) -> (Vec<String>, broadcast::Receiver<String>) {
        let mut logs = self.logs.lock().unwrap();
        let chan = self.log_channel(&mut logs, template_id);
        (chan.lines.clone(), chan.tx.subscribe())
    }

    /// `<data>/logs/templates/<id>.log`: template logs survive daemon restarts.
    fn template_log_path(&self, template_id: &str) -> Option<std::path::PathBuf> {
        validate_template_id(template_id).ok()?;
        Some(
            self.paths
                .logs_dir
                .join("templates")
                .join(format!("{template_id}.log")),
        )
    }

    fn persist_log_line(&self, template_id: &str, line: &str) {
        use std::io::Write;
        let Some(path) = self.template_log_path(template_id) else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > TEMPLATE_LOG_MAX_BYTES) {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(f, "{line}");
        }
    }

    /// The in-memory channel for a template, seeded from its log file the
    /// first time it is used after a daemon start.
    fn log_channel<'a>(
        &self,
        logs: &'a mut HashMap<String, LogChannel>,
        template_id: &str,
    ) -> &'a mut LogChannel {
        logs.entry(template_id.to_owned()).or_insert_with(|| {
            let mut chan = LogChannel::default();
            if let Some(raw) = self
                .template_log_path(template_id)
                .and_then(|p| std::fs::read_to_string(p).ok())
            {
                let lines: Vec<&str> = raw.lines().collect();
                let start = lines.len().saturating_sub(LOG_LINES_KEPT);
                chan.lines = lines[start..]
                    .iter()
                    // Stored as "YYYY-MM-DD HH:MM:SS  msg"; memory keeps "HH:MM:SS  msg".
                    .map(|l| l.get(11..).unwrap_or(l).to_owned())
                    .collect();
            }
            chan
        })
    }

    pub fn list_templates(&self) -> Result<Vec<Template>> {
        load_all_templates(&self.paths.templates_dir)
    }

    pub fn get_template(&self, id: &str) -> Result<Template> {
        load_template(&self.paths.templates_dir, id)
    }

    pub fn upsert_template(&self, template: Template) -> Result<Template> {
        save_template(&self.paths.templates_dir, &template)?;
        self.notify_ui();
        Ok(template)
    }

    pub fn remove_template(&self, id: &str) -> Result<()> {
        let pods = self.db.list_pods_for_template(id)?;
        if !pods.is_empty() {
            let names: Vec<&str> = pods.iter().map(|p| p.id.as_str()).collect();
            return Err(CmError::Conflict(format!(
                "delete its pod(s) first: {}",
                names.join(", ")
            )));
        }
        let active = self.db.active_sessions()?;
        if active.iter().any(|s| s.template_id == id) {
            return Err(CmError::SessionAlreadyActive(id.to_owned()));
        }
        delete_template(&self.paths.templates_dir, id)?;
        self.notify_ui();
        Ok(())
    }

    pub fn write_script(
        &self,
        template_id: &str,
        kind: ScriptKind,
        content: &str,
    ) -> Result<std::path::PathBuf> {
        let path = write_script(&self.paths.templates_dir, template_id, kind, content)?;
        self.notify_ui();
        Ok(path)
    }

    pub fn read_script(&self, template_id: &str, kind: ScriptKind) -> Result<Option<String>> {
        read_script(&self.paths.templates_dir, template_id, kind)
    }

    pub fn alloc_timeout_secs(&self) -> Result<u64> {
        self.db.alloc_timeout_secs()
    }

    pub fn set_alloc_timeout_secs(&self, secs: u64) -> Result<u64> {
        if !(MIN_ALLOC_TIMEOUT_SECS..=MAX_ALLOC_TIMEOUT_SECS).contains(&secs) {
            return Err(CmError::Validation(format!(
                "alloc_timeout_secs must be between {MIN_ALLOC_TIMEOUT_SECS} and {MAX_ALLOC_TIMEOUT_SECS}"
            )));
        }
        self.db.set_alloc_timeout_secs(secs)?;
        self.notify_ui();
        Ok(secs)
    }

    pub fn set_limits(&self, limits: SpendingLimits) -> Result<SpendingLimits> {
        if limits.min_balance_cu < 0.0 || limits.daily_limit_cu <= 0.0 {
            return Err(CmError::Validation(
                "min_balance_cu must be >= 0 and daily_limit_cu must be > 0".to_owned(),
            ));
        }
        if let Some(m) = limits.monthly_limit_cu
            && (!m.is_finite() || m <= 0.0)
        {
            return Err(CmError::Validation(
                "monthly_limit_cu must be greater than 0".to_owned(),
            ));
        }
        if !(1..=28).contains(&limits.month_start_day) {
            return Err(CmError::Validation(
                "month_start_day must be between 1 and 28".to_owned(),
            ));
        }
        self.db.set_spending_limits(limits)?;
        self.notify_ui();
        Ok(limits)
    }

    pub fn list_secrets(&self) -> Result<Vec<SecretInfo>> {
        let templates = self.list_templates()?;
        list_secrets(&self.paths.config_dir, &templates)
    }

    pub fn list_missing_secrets(&self) -> Result<Vec<SecretInfo>> {
        let templates = self.list_templates()?;
        list_missing_secrets(&self.paths.config_dir, &templates)
    }

    pub fn set_secret(&self, name: &str, value: &str) -> Result<()> {
        self.set_secret_with_templates(name, value, None)
    }

    pub fn set_secret_with_templates(
        &self,
        name: &str,
        value: &str,
        template_ids: Option<Vec<String>>,
    ) -> Result<()> {
        set_secret(&self.paths.config_dir, name, value)?;
        if let Some(selected) = template_ids {
            let templates = self.list_templates()?;
            for mut t in templates {
                let want = selected.iter().any(|id| id == &t.id);
                let has = t.secrets.iter().any(|s| s == name);
                if want && !has {
                    t.secrets.push(name.to_owned());
                    save_template(&self.paths.templates_dir, &t)?;
                } else if !want && has {
                    t.secrets.retain(|s| s != name);
                    save_template(&self.paths.templates_dir, &t)?;
                }
            }
        }
        self.notify_ui();
        Ok(())
    }

    pub fn delete_secret(&self, name: &str) -> Result<()> {
        delete_secret(&self.paths.config_dir, name)?;
        self.notify_ui();
        Ok(())
    }

    pub fn list_pods(&self) -> Result<Vec<PodRecord>> {
        self.db.list_pods()
    }

    pub fn get_pod(&self, pod_id: &str) -> Result<PodRecord> {
        self.db
            .get_pod(pod_id)?
            .ok_or_else(|| CmError::PodNotFound(pod_id.to_owned()))
    }

    pub fn suggest_pod_name(&self, template_id: &str) -> Result<String> {
        let existing = self.db.list_pods()?;
        if !existing.iter().any(|p| p.id == template_id) {
            return Ok(template_id.to_owned());
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{template_id}-{n}");
            if !existing.iter().any(|p| p.id == candidate) {
                return Ok(candidate);
            }
            n += 1;
        }
    }

    /// Pick a bridge port for a pod of `template`, ignoring the port held by
    /// `for_pod` (the pod being re-assigned).
    pub fn allocate_local_port(
        &self,
        template: &Template,
        for_pod: Option<&str>,
    ) -> Result<Option<u16>> {
        let Some(base) = template.contract.local_port else {
            return Ok(None);
        };
        let used: HashSet<u16> = self
            .db
            .list_pods()?
            .into_iter()
            .filter(|p| for_pod != Some(p.id.as_str()))
            .filter_map(|p| p.local_port)
            .collect();
        pick_local_port(base, &used, self.paths.pod_port_range).map(Some)
    }

    /// Whether a pod's saved port must be replaced: outside the configured
    /// range (e.g. created before `CM_PORT_RANGE` was set).
    fn port_outside_range(&self, port: u16) -> bool {
        self.paths
            .pod_port_range
            .is_some_and(|(lo, hi)| !(lo..=hi).contains(&port))
    }

    pub fn create_pod(
        &self,
        template_id: &str,
        pod_name: Option<&str>,
        gpu: Option<GpuTier>,
    ) -> Result<PodRecord> {
        validate_template_id(template_id)?;
        let template = self.get_template(template_id)?;
        let pod_id = match pod_name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => {
                validate_pod_id(name)?;
                name.to_owned()
            }
            None => self.suggest_pod_name(template_id)?,
        };
        if self.db.get_pod(&pod_id)?.is_some() {
            return Err(CmError::PodAlreadyExists(pod_id));
        }

        let eligible = self.eligible_gpus.lock().unwrap().clone();
        let preferred_gpu = resolve_start_gpu(&template, gpu, eligible.as_deref())?;
        let local_port = self.allocate_local_port(&template, None)?;
        let pod = PodRecord {
            id: pod_id,
            template_id: template.id.clone(),
            preferred_gpu,
            local_port,
            created_at: Utc::now(),
            total_spent_cu: 0.0,
        };
        self.db.insert_pod(&pod)?;
        self.notify_ui();
        Ok(pod)
    }

    pub fn delete_pod(&self, pod_id: &str) -> Result<()> {
        validate_pod_id(pod_id)?;
        let pod = self.get_pod(pod_id)?;
        if self
            .db
            .active_sessions()?
            .iter()
            .any(|s| s.pod_id == pod.id)
        {
            return Err(CmError::Conflict(format!(
                "pod '{}' is active; turn it off before deleting",
                pod.id
            )));
        }
        let (_, backup_bytes) = self.backup_metadata(&pod.id);
        self.db.delete_pod(&pod.id)?;

        let backup_dir = self.paths.userdata_dir.join(&pod.id);
        if backup_dir.exists() {
            let _ = std::fs::remove_dir_all(&backup_dir);
        }
        if let Some(log_path) = self.template_log_path(&pod.id) {
            let _ = std::fs::remove_file(&log_path);
            let _ = std::fs::remove_file(log_path.with_extension("log.1"));
        }
        self.logs.lock().unwrap().remove(&pod.id);

        let detail = backup_bytes
            .map(|b| format!("{} of saved files removed.", format_bytes_short(b)))
            .unwrap_or_else(|| "No local backup files.".to_owned());
        let _ = self.db.record_event(
            EventKind::You,
            Some(&pod.template_id),
            &format!("Deleted pod {}.", pod.id),
            &detail,
        );
        self.notify_ui();
        Ok(())
    }

    pub fn snapshot(&self) -> Result<StatusSnapshot> {
        let now = Utc::now();
        let templates = self.list_templates()?;
        let pods = self.db.list_pods()?;
        let active_sessions = self.db.active_sessions()?;
        let leases = self.db.active_leases()?;
        let limits = self.db.spending_limits()?;
        let latest_usage = self.db.latest_usage_sample()?;
        let today_spent_cu = self.db.spend_today_cu()?;
        let (win_start, win_end) = current_month_window(now, limits.month_start_day);
        let month_spent_cu = self.db.spend_between_cu(win_start, win_end)?;
        let stored_secrets = list_secrets(&self.paths.config_dir, &templates).unwrap_or_default();
        let missing_sec =
            list_missing_secrets(&self.paths.config_dir, &templates).unwrap_or_default();

        let session_rates = self.session_rates(&active_sessions);
        let live_rate_cu_h: f64 = session_rates.values().sum();
        let vm_usage = self.vm_usage.lock().unwrap().clone();

        let format_last_used = |prev: &SessionRecord| -> String {
            let dur = prev
                .stopped_at
                .map(|t| (t - prev.started_at).num_seconds())
                .unwrap_or(0);
            let day_label = if prev.started_at.date_naive() == now.date_naive() {
                "today".to_owned()
            } else if prev.started_at.date_naive() == (now - chrono::Duration::days(1)).date_naive()
            {
                "yesterday".to_owned()
            } else {
                prev.started_at.format("%b %-d").to_string()
            };
            format!("{day_label}, {}", format_duration_secs(dur))
        };

        let mut pod_views = Vec::with_capacity(pods.len());
        for pod in &pods {
            let Some(tpl) = templates.iter().find(|t| t.id == pod.template_id).cloned() else {
                continue;
            };
            let active_session = active_sessions.iter().find(|s| s.pod_id == pod.id).cloned();
            let pod_leases: Vec<Lease> = leases
                .iter()
                .filter(|l| l.pod_id == pod.id)
                .cloned()
                .collect();
            let prev_finished = self.db.last_finished_session_for_pod(&pod.id)?;
            let last_outcome = prev_finished.as_ref().map(|p| p.state);
            let last_stop_reason = prev_finished.as_ref().and_then(|p| p.stop_reason.clone());
            let last_used_label = prev_finished.as_ref().map(format_last_used);
            let typical_phases_secs = self.db.typical_phases_for_template(&tpl)?;
            let recent_logs = self.recent_logs(&pod.id, 12);
            let (last_backup_at, last_backup_bytes) = self.backup_metadata(&pod.id);

            let usage = active_session
                .as_ref()
                .and_then(|s| vm_usage.get(&s.id).cloned());
            let rate_cu_h = active_session
                .as_ref()
                .and_then(|s| session_rates.get(&s.id).copied());
            pod_views.push(PodView {
                pod: pod.clone(),
                usage,
                rate_cu_h,
                template: tpl,
                active_session,
                leases: pod_leases,
                last_used_label,
                recent_logs,
                typical_phases_secs,
                last_backup_at,
                last_backup_bytes,
                last_outcome,
                last_stop_reason,
            });
        }

        let mut template_views = Vec::with_capacity(templates.len());
        for t in templates {
            let tpl_pods: Vec<&PodView> = pod_views
                .iter()
                .filter(|pv| pv.pod.template_id == t.id)
                .collect();
            let pod_count = tpl_pods.len();
            let running_pod_count = tpl_pods
                .iter()
                .filter(|pv| pv.active_session.is_some())
                .count();

            let active_session = active_sessions
                .iter()
                .find(|s| s.pod_id == t.id)
                .or_else(|| active_sessions.iter().find(|s| s.template_id == t.id))
                .cloned();

            let tpl_leases: Vec<Lease> = leases
                .iter()
                .filter(|l| l.template_id == t.id)
                .cloned()
                .collect();

            let prev_finished = self.db.last_finished_session(&t.id)?;
            let last_outcome = prev_finished.as_ref().map(|p| p.state);
            let last_stop_reason = prev_finished.as_ref().and_then(|p| p.stop_reason.clone());
            let last_used_label = prev_finished.as_ref().map(format_last_used);

            let typical_phases_secs = self.db.typical_phases_for_template(&t)?;
            let recent_logs = self.recent_logs(&t.id, 12);
            let (last_backup_at, last_backup_bytes) = self.backup_metadata(&t.id);

            template_views.push(TemplateView {
                template: t,
                active_session,
                leases: tpl_leases,
                last_used_label,
                recent_logs,
                typical_phases_secs,
                last_backup_at,
                last_backup_bytes,
                last_outcome,
                last_stop_reason,
                pod_count,
                running_pod_count,
            });
        }

        let balance_cu = latest_usage.as_ref().map(|u| u.balance_cu);
        let colab_rate_cu_h = latest_usage.as_ref().map(|u| u.burn_rate_cu_h);
        let usage_error = self.last_usage_error.lock().unwrap().clone();
        let auth = self.auth_status.lock().unwrap().clone();
        let forecast_hours = balance_cu.and_then(|b| forecast_hours(b, live_rate_cu_h));
        let watchdog = self.watchdog.lock().unwrap().clone();

        Ok(StatusSnapshot {
            now,
            auth_authenticated: auth.authenticated,
            auth_email: auth.email,
            balance_cu,
            colab_rate_cu_h,
            usage_error,
            live_rate_cu_h,
            today_spent_cu,
            month_spent_cu,
            monthly_limit_cu: limits.monthly_limit_cu,
            forecast_hours,
            eligible_gpus: self.eligible_gpus.lock().unwrap().clone(),
            gpu_measurements: self.db.gpu_measurements().unwrap_or_default(),
            gpu_rates: self.db.gpu_rates().unwrap_or_default(),
            calibration: self.calibration.lock().unwrap().clone(),
            calibration_prompt_dismissed: self.db.calibration_prompt_dismissed().unwrap_or(false),
            limits,
            watchdog,
            pods: pod_views,
            templates: template_views,
            secrets_count: stored_secrets.len(),
            missing_secrets: missing_sec.into_iter().map(|s| s.name).collect(),
        })
    }

    pub fn history_snapshot(&self) -> Result<HistorySnapshot> {
        let templates = self.list_templates()?;
        let limits = self.db.spending_limits()?;
        let now = Utc::now();
        let (win_start, win_end) = current_month_window(now, limits.month_start_day);
        let month_spent_cu = self.db.spend_between_cu(win_start, win_end)?;
        let (prev_start, prev_end) = prev_month_window(win_start, win_end);
        let prev_month_spent_cu = self.db.spend_between_cu(prev_start, prev_end)?;
        let yesterday_spent_cu = {
            use chrono::TimeZone;
            let today = now.date_naive();
            let start_today =
                Utc.from_utc_datetime(&today.and_hms_opt(0, 0, 0).unwrap_or_default());
            let start_yesterday = start_today - chrono::Duration::days(1);
            self.db.spend_between_cu(start_yesterday, start_today)?
        };
        let daily_by_template = self.db.daily_spend_last_30_days()?;
        let template_summaries = self
            .db
            .month_spend_by_template(&templates, win_start, win_end)?;
        let usage_samples = self.db.recent_usage_samples(30)?;
        let events = self.db.recent_events(60)?;

        Ok(HistorySnapshot {
            month_spent_cu,
            prev_month_spent_cu,
            yesterday_spent_cu,
            daily_by_template,
            template_summaries,
            usage_samples,
            events,
            limits,
        })
    }

    /// Deploy a new pod from a template and immediately start it.
    #[allow(clippy::too_many_arguments)]
    pub async fn deploy_pod(
        self: &Arc<Self>,
        template_id: &str,
        pod_name: Option<&str>,
        gpu: Option<GpuTier>,
        initiator: &str,
        lease_owner: Option<String>,
        lease_ttl_secs: u64,
        no_restore: bool,
    ) -> Result<(PodRecord, SessionRecord)> {
        self.ensure_not_calibrating()?;
        let pod = self.create_pod(template_id, pod_name, gpu)?;
        let template = self.get_template(&pod.template_id)?;
        let res = self
            .start_pod(
                &pod.id,
                initiator,
                Some(pod.preferred_gpu),
                lease_owner,
                lease_ttl_secs,
                no_restore,
            )
            .await;
        match res {
            Ok(session) => {
                let _ = self.db.record_event(
                    if initiator.eq_ignore_ascii_case("you") {
                        EventKind::You
                    } else {
                        EventKind::Agent
                    },
                    Some(&template.id),
                    &format!("Deployed pod {} from {}.", pod.id, template.name),
                    &format!("{}.", pod.preferred_gpu.display_name()),
                );
                self.notify_ui();
                Ok((pod, session))
            }
            Err(e) => {
                let _ = self.db.delete_pod(&pod.id);
                self.notify_ui();
                Err(e)
            }
        }
    }

    /// Start (or restart) an existing pod asynchronously and begin setup phases.
    ///
    /// `gpu` picks one of the template's supported GPUs; when omitted, the pod's
    /// preferred GPU is used if still supported by the template. There is no fallback:
    /// if Colab cannot allocate it, the session fails.
    pub async fn start_pod(
        self: &Arc<Self>,
        pod_id: &str,
        initiator: &str,
        gpu: Option<GpuTier>,
        lease_owner: Option<String>,
        lease_ttl_secs: u64,
        no_restore: bool,
    ) -> Result<SessionRecord> {
        validate_pod_id(pod_id)?;
        self.ensure_not_calibrating()?;
        let mut pod = self.get_pod(pod_id)?;
        let template = self.get_template(&pod.template_id)?;

        if self
            .db
            .active_sessions()?
            .iter()
            .any(|s| s.pod_id == pod.id)
        {
            return Err(CmError::SessionAlreadyActive(pod.id.clone()));
        }

        let eligible = self.eligible_gpus.lock().unwrap().clone();
        let requested_gpu = gpu.or_else(|| {
            if template.hardware.contains(&pod.preferred_gpu) {
                Some(pod.preferred_gpu)
            } else {
                None
            }
        });
        let gpu = resolve_start_gpu(&template, requested_gpu, eligible.as_deref())?;

        let limits = self.db.spending_limits()?;
        let today_spent = self.db.spend_today_cu()?;
        let (win_start, win_end) = current_month_window(Utc::now(), limits.month_start_day);
        let month_spent = self.db.spend_between_cu(win_start, win_end)?;
        let balance = self.db.latest_usage_sample()?.map(|u| u.balance_cu);
        check_start_allowed(balance, today_spent, month_spent, limits)?;

        let mut resolved_secrets: Vec<(String, String)> =
            Vec::with_capacity(template.secrets.len());
        for sec_name in &template.secrets {
            let val = get_secret(sec_name)?;
            resolved_secrets.push((sec_name.clone(), val));
        }

        let needs_port = template.contract.local_port.is_some()
            && pod
                .local_port
                .is_none_or(|p| self.port_outside_range(p));
        if pod.preferred_gpu != gpu || needs_port {
            pod.preferred_gpu = gpu;
            if needs_port {
                pod.local_port = self.allocate_local_port(&template, Some(&pod.id))?;
            }
            self.db.update_pod(&pod)?;
        }

        let now = Utc::now();
        let session_id = uuid::Uuid::new_v4().to_string();
        let colab_session_name = format!("cm-{}", pod.id);

        let session = SessionRecord {
            id: session_id.clone(),
            pod_id: pod.id.clone(),
            template_id: template.id.clone(),
            colab_session_name,
            endpoint: None,
            gpu,
            state: SessionState::Creating,
            current_phase: Some(SetupPhase::Allocation),
            phase_started_at: Some(now),
            started_at: now,
            ready_at: None,
            stopped_at: None,
            last_use_at: now,
            extended_until: None,
            spent_cu: 0.0,
            stop_reason: None,
            error_message: None,
            initiator: initiator.to_owned(),
        };

        self.db.insert_session(&session)?;

        if let Some(owner) = lease_owner {
            let lease = Lease {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: session.id.clone(),
                pod_id: pod.id.clone(),
                template_id: template.id.clone(),
                owner,
                acquired_at: now,
                expires_at: now + chrono::Duration::seconds(lease_ttl_secs as i64),
            };
            self.db.acquire_lease(&lease)?;
        }

        let kind = if initiator.eq_ignore_ascii_case("you") {
            EventKind::You
        } else {
            EventKind::Agent
        };
        let title = if initiator.eq_ignore_ascii_case("you") {
            format!("You started {}.", pod.id)
        } else {
            format!("{initiator} started {}.", pod.id)
        };
        self.db.record_event(
            kind,
            Some(&template.id),
            &title,
            &format!("{} template · {}.", template.name, gpu.display_name()),
        )?;

        self.append_log(
            &pod.id,
            format!("starting session {}", session.colab_session_name),
        );
        self.notify_ui();

        let state = Arc::clone(self);
        let pod_clone = pod.clone();
        let tpl_clone = template.clone();
        let sess_clone = session.clone();
        tokio::spawn(async move {
            state
                .run_setup_pipeline(
                    pod_clone,
                    tpl_clone,
                    sess_clone,
                    no_restore,
                    resolved_secrets,
                )
                .await;
        });

        Ok(session)
    }

    /// Start a pod or template by ID (backward-compatible entry point for `/sessions/{id}/up`
    /// and `cm up <id>`). If a pod with `id` exists, starts that pod; otherwise creates a
    /// default pod named after the template and starts it.
    pub async fn start_template(
        self: &Arc<Self>,
        id: &str,
        initiator: &str,
        gpu: Option<GpuTier>,
        lease_owner: Option<String>,
        lease_ttl_secs: u64,
        no_restore: bool,
    ) -> Result<SessionRecord> {
        if self.db.get_pod(id)?.is_some() {
            return self
                .start_pod(id, initiator, gpu, lease_owner, lease_ttl_secs, no_restore)
                .await;
        }
        validate_template_id(id)?;
        let (_pod, session) = self
            .deploy_pod(
                id,
                Some(id),
                gpu,
                initiator,
                lease_owner,
                lease_ttl_secs,
                no_restore,
            )
            .await?;
        Ok(session)
    }

    async fn run_setup_pipeline(
        self: Arc<Self>,
        pod: PodRecord,
        template: Template,
        mut session: SessionRecord,
        no_restore: bool,
        resolved_secrets: Vec<(String, String)>,
    ) {
        let pod_id = pod.id.clone();
        let secret_values: Vec<String> = resolved_secrets.iter().map(|(_, v)| v.clone()).collect();
        let has_secrets = !resolved_secrets.is_empty();
        // Phase 0: Allocation of the GPU chosen at start. No fallback.
        let p0_start = Utc::now();
        let gpu = session.gpu;
        self.append_log(
            &pod_id,
            format!(
                "allocating {} ({}){}...",
                gpu.display_name(),
                gpu.friendly_label(),
                if template.high_mem && gpu.offers_high_mem() {
                    ", High-RAM"
                } else {
                    ""
                }
            ),
        );
        let alloc_timeout = Duration::from_secs(
            self.db
                .alloc_timeout_secs()
                .unwrap_or(DEFAULT_ALLOC_TIMEOUT_SECS),
        );
        let endpoint = match self
            .colab
            .new_session(
                &session.colab_session_name,
                gpu,
                template.high_mem,
                alloc_timeout,
            )
            .await
        {
            Ok(endpoint) => endpoint,
            Err(e) => {
                warn!(pod = %pod_id, template = %template.id, gpu = %gpu.display_name(), "allocation failed: {e}");
                self.append_log(&pod_id, format!("{} unavailable: {e}", gpu.display_name()));
                self.fail_session(
                    &mut session,
                    &template,
                    format!("allocation failed: {} unavailable: {e}", gpu.display_name()),
                )
                .await;
                return;
            }
        };

        let p0_secs = (Utc::now() - p0_start).num_seconds().max(1) as u64;
        let _ =
            self.db
                .record_setup_phase(&session.id, &template.id, SetupPhase::Allocation, p0_secs);

        session.endpoint = Some(endpoint.clone());
        session.state = SessionState::Setup;
        session.current_phase = Some(SetupPhase::Install);
        session.phase_started_at = Some(Utc::now());
        let _ = self.db.update_session(&session);
        self.notify_ui();

        // Watchdog bootstrap
        self.append_log(
            &pod_id,
            "uploading heartbeat & starting VM watchdog (5m timeout)",
        );
        if let Err(e) = self
            .colab
            .bootstrap_watchdog(
                &session.colab_session_name,
                &endpoint,
                WATCHDOG_TIMEOUT_SECS,
                WATCHDOG_CHECK_SECS,
            )
            .await
        {
            self.fail_session(
                &mut session,
                &template,
                format!("watchdog bootstrap failed: {e}"),
            )
            .await;
            return;
        }

        if has_secrets {
            self.append_log(&pod_id, "injecting template secrets");
            if let Err(e) = self
                .upload_secrets(&session.colab_session_name, &resolved_secrets)
                .await
            {
                let msg = redact(&format!("secret injection failed: {e}"), &secret_values);
                self.fail_session(&mut session, &template, msg).await;
                return;
            }
        }

        // Phase 1: Install
        let p1_start = Utc::now();
        match self.read_script(&template.id, ScriptKind::Install) {
            Ok(Some(script)) => {
                self.append_log(&pod_id, "running install.sh");
                if let Err(e) = self
                    .run_script(
                        &pod_id,
                        &session.colab_session_name,
                        "install",
                        &script,
                        Duration::from_secs(template.install_timeout_secs),
                        has_secrets,
                        &secret_values,
                    )
                    .await
                {
                    let msg = redact(&e.to_string(), &secret_values);
                    self.fail_session(&mut session, &template, msg).await;
                    return;
                }
            }
            Ok(None) => {
                self.append_log(&pod_id, "no install.sh; skipping");
            }
            Err(e) => {
                self.fail_session(
                    &mut session,
                    &template,
                    format!("failed reading install.sh: {e}"),
                )
                .await;
                return;
            }
        }

        let p1_secs = (Utc::now() - p1_start).num_seconds().max(1) as u64;
        let _ = self
            .db
            .record_setup_phase(&session.id, &template.id, SetupPhase::Install, p1_secs);

        // Phase 2: Restore user folders
        session.current_phase = Some(SetupPhase::Restore);
        session.phase_started_at = Some(Utc::now());
        let _ = self.db.update_session(&session);
        self.notify_ui();

        let p2_start = Utc::now();
        if let Err(e) = self
            .restore_user_folders(&template, &session, no_restore)
            .await
        {
            self.fail_session(&mut session, &template, e.to_string())
                .await;
            return;
        }
        let p2_secs = (Utc::now() - p2_start).num_seconds().max(1) as u64;
        if !template.user_folders.is_empty() {
            let _ =
                self.db
                    .record_setup_phase(&session.id, &template.id, SetupPhase::Restore, p2_secs);
        }

        // Phase 3: Start script + Tunnel + Bridge + Health Check
        session.current_phase = Some(SetupPhase::HealthCheck);
        session.phase_started_at = Some(Utc::now());
        let _ = self.db.update_session(&session);
        self.notify_ui();

        let p3_start = Utc::now();
        match self.read_script(&template.id, ScriptKind::Start) {
            Ok(Some(script)) => {
                self.append_log(&pod_id, "running start.sh");
                if let Err(e) = self
                    .run_script(
                        &pod_id,
                        &session.colab_session_name,
                        "start",
                        &script,
                        Duration::from_secs(120),
                        has_secrets,
                        &secret_values,
                    )
                    .await
                {
                    let msg = redact(&e.to_string(), &secret_values);
                    self.fail_session(&mut session, &template, msg).await;
                    return;
                }
            }
            Ok(None) => {
                self.append_log(&pod_id, "no start.sh; skipping");
            }
            Err(e) => {
                self.fail_session(
                    &mut session,
                    &template,
                    format!("failed reading start.sh: {e}"),
                )
                .await;
                return;
            }
        }
        let effective_local_port = pod.local_port.or(template.contract.local_port);
        if let (Some(local_port), Some(vm_port)) = (effective_local_port, template.contract.vm_port)
        {
            if self.enable_tunnels {
                self.append_log(
                    &pod_id,
                    format!("opening tunnel localhost:{local_port} -> VM :{vm_port}"),
                );
                let opened = match self
                    .paths
                    .create_session_ssh_key(&session.colab_session_name)
                {
                    Ok(key) => {
                        self.open_tunnel_and_bridge(
                            &pod_id,
                            &session.colab_session_name,
                            local_port,
                            vm_port,
                            &key,
                        )
                        .await
                    }
                    Err(e) => Err(e),
                };
                if let Err(e) = opened {
                    self.fail_session(&mut session, &template, format!("tunnel failed: {e}"))
                        .await;
                    return;
                }
            }

            if self.enable_tunnels
                && let Some(ref health_path) = template.contract.health
            {
                self.append_log(&pod_id, format!("waiting for health check {health_path}"));
                let timeout = Duration::from_secs(template.health_timeout_secs);
                let deadline = tokio::time::Instant::now() + timeout;
                let mut healthy = false;
                loop {
                    if check_http_health(local_port, health_path).await {
                        healthy = true;
                        break;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                if !healthy {
                    self.fail_session(
                        &mut session,
                        &template,
                        format!(
                            "health check {health_path} did not pass within {}s (health_timeout_secs)",
                            template.health_timeout_secs
                        ),
                    )
                    .await;
                    return;
                }
            }
        }

        let p3_secs = (Utc::now() - p3_start).num_seconds().max(1) as u64;
        let _ =
            self.db
                .record_setup_phase(&session.id, &template.id, SetupPhase::HealthCheck, p3_secs);

        let now = Utc::now();
        session.state = SessionState::Ready;
        session.current_phase = None;
        session.phase_started_at = None;
        session.ready_at = Some(now);
        session.last_use_at = now;
        let _ = self.db.update_session(&session);

        let ready_secs = (now - session.started_at).num_seconds();
        let detail = effective_local_port
            .map(|p| format!("Open it at 127.0.0.1:{p}."))
            .unwrap_or_else(|| format!("Took {}.", format_duration_secs(ready_secs)));
        let _ = self.db.record_event(
            EventKind::System,
            Some(&template.id),
            &format!("{pod_id} is ready."),
            &detail,
        );
        self.append_log(
            &pod_id,
            format!("ready in {}", format_duration_secs(ready_secs)),
        );
        self.notify_ui();
        self.probe_vm(&session).await;
    }

    /// Reads a running VM's resources: feeds the usage bars and the
    /// hardware shown when choosing a GPU.
    async fn probe_vm(&self, sess: &SessionRecord) {
        match self
            .colab
            .exec_bash_timeout(
                &sess.colab_session_name,
                VM_PROBE_SCRIPT,
                Duration::from_secs(30),
            )
            .await
        {
            Ok(out) => match parse_vm_probe(&out, Utc::now()) {
                Some(usage) => {
                    let _ = self
                        .db
                        .upsert_gpu_measurement(&GpuMeasurement::from_usage(
                            sess.gpu,
                            &usage,
                            MeasureSource::Run,
                        ));
                    // Work on the GPU counts as use, like traffic on the bridge.
                    if usage.gpu_util_pct.is_some_and(|u| u >= GPU_BUSY_PCT) {
                        self.mark_session_used(&sess.id);
                    }
                    self.vm_usage.lock().unwrap().insert(sess.id.clone(), usage);
                    self.notify_ui();
                }
                None => warn!(session = %sess.colab_session_name, "VM probe returned no data"),
            },
            Err(e) => warn!(
                session = %sess.colab_session_name,
                "VM probe failed: {}",
                redact_credentials(&e.to_string())
            ),
        }
    }

    /// Probes every ready VM (see [`Self::probe_vm`]).
    pub async fn probe_all_vms(&self) {
        let Ok(sessions) = self.db.active_sessions() else {
            return;
        };
        let live: HashSet<String> = sessions.iter().map(|s| s.id.clone()).collect();
        self.vm_usage
            .lock()
            .unwrap()
            .retain(|id, _| live.contains(id));
        for sess in sessions
            .iter()
            .filter(|s| matches!(s.state, SessionState::Ready | SessionState::Idle))
        {
            self.probe_vm(sess).await;
        }
    }

    /// Hourly rate of each running session (by session id): the measured
    /// rate of its GPU, else Colab's live rate minus the known ones, shared
    /// among the sessions without a measured rate. Absent when unknown.
    fn session_rates(&self, sessions: &[SessionRecord]) -> HashMap<String, f64> {
        let rates = self.db.gpu_rates().unwrap_or_default();
        let colab_rate = self
            .db
            .latest_usage_sample()
            .ok()
            .flatten()
            .map(|u| u.burn_rate_cu_h);
        let running: Vec<&SessionRecord> = sessions
            .iter()
            .filter(|s| s.state != SessionState::Stopping)
            .collect();
        let mut out = HashMap::new();
        let mut known_sum = 0.0;
        let mut unknown = Vec::new();
        for s in &running {
            match rate_for(&rates, s.gpu) {
                Some(r) => {
                    known_sum += r;
                    out.insert(s.id.clone(), r);
                }
                None => unknown.push(s.id.clone()),
            }
        }
        if let Some(total) = colab_rate
            && !unknown.is_empty()
        {
            let share = (total - known_sum).max(0.0) / unknown.len() as f64;
            if share > 0.0 {
                for id in unknown {
                    out.insert(id, share);
                }
            }
        }
        out
    }

    async fn upload_secrets(&self, session: &str, pairs: &[(String, String)]) -> Result<()> {
        let env_body = format_secrets_env(pairs);
        let tmp_path =
            std::env::temp_dir().join(format!("cm-secrets-{}.env", uuid::Uuid::new_v4()));
        {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp_path)?;
            f.write_all(env_body.as_bytes())?;
        }

        let upload_res = self
            .colab
            .upload_file(session, &tmp_path, "content/cm/secrets.env")
            .await;
        let _ = std::fs::remove_file(&tmp_path);
        upload_res?;

        self.colab
            .exec_bash(session, "chmod 600 /content/cm/secrets.env")
            .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_script(
        &self,
        template_id: &str,
        session: &str,
        name: &str,
        body: &str,
        timeout: Duration,
        has_secrets: bool,
        secret_values: &[String],
    ) -> Result<()> {
        if body
            .lines()
            .any(|line| line.trim_end_matches('\r') == "__CM_EOF__")
        {
            return Err(CmError::Validation(format!(
                "{name} script cannot contain a line equal to __CM_EOF__"
            )));
        }

        let exec_line = if has_secrets {
            format!(
                "( set -a; . /content/cm/secrets.env; set +a; /content/cm/{name}.sh ) > /content/cm/{name}.log 2>&1"
            )
        } else {
            format!("/content/cm/{name}.sh > /content/cm/{name}.log 2>&1")
        };
        let wrapper = format!(
            "cat > /content/cm/{name}.sh <<'__CM_EOF__'\n{body}\n__CM_EOF__\nchmod +x /content/cm/{name}.sh\nset +e\n{exec_line}\necho \"__CM_EXIT=$?\"\ntail -n 50 /content/cm/{name}.log"
        );
        let raw = self
            .colab
            .exec_bash_timeout(session, &wrapper, timeout)
            .await
            .map_err(|e| CmError::Colab(redact(&e.to_string(), secret_values)))?;
        let (res, tail_lines) = parse_script_output(name, &raw);
        for line in tail_lines {
            let safe_line = redact(&line, secret_values);
            self.append_log(template_id, format!("{name}: {safe_line}"));
        }
        res.map_err(|e| CmError::Colab(redact(&e.to_string(), secret_values)))
    }

    pub fn template_lock(&self, template_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.backup_locks.lock().unwrap();
        locks
            .entry(template_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn backup_metadata(&self, template_id: &str) -> (Option<DateTime<Utc>>, Option<u64>) {
        let latest = self
            .paths
            .userdata_dir
            .join(template_id)
            .join("latest.tar.gz");
        let Ok(meta) = std::fs::metadata(latest) else {
            return (None, None);
        };
        let modified = meta.modified().ok().map(DateTime::<Utc>::from);
        (modified, Some(meta.len()))
    }

    pub async fn backup_user_folders(
        &self,
        template: &Template,
        session: &SessionRecord,
        trigger: BackupTrigger,
    ) -> Result<Option<u64>> {
        if template.user_folders.is_empty() {
            return Ok(None);
        }

        let pod_id = &session.pod_id;
        let lock = self.template_lock(pod_id);
        let _guard = if trigger == BackupTrigger::Periodic {
            match lock.try_lock() {
                Ok(g) => g,
                Err(_) => return Ok(None),
            }
        } else {
            lock.lock().await
        };

        let joined = template.user_folders.join(" ");
        let script = format!(
            "set -e\npaths=()\nfor p in {joined}; do [ -e \"$p\" ] && paths+=(\"${{p#/}}\"); done\nif [ ${{#paths[@]}} -eq 0 ]; then echo \"__CM_BACKUP=empty\"; exit 0; fi\ntar -czf {USERDATA_REMOTE_ARCHIVE} -C / \"${{paths[@]}}\"\necho \"__CM_BACKUP=$(stat -c %s {USERDATA_REMOTE_ARCHIVE})\""
        );
        let raw = self
            .colab
            .exec_bash(&session.colab_session_name, &script)
            .await?;

        let Some(size) = parse_backup_marker(&raw)? else {
            self.append_log(pod_id, "backup: no user folders exist yet; skipping");
            return Ok(None);
        };

        if size > USERDATA_MAX_BYTES {
            return Err(CmError::Colab(format!(
                "backup too large: {size} bytes (limit 200 MiB)"
            )));
        }

        let dir = self.paths.userdata_dir.join(pod_id);
        std::fs::create_dir_all(&dir)?;
        let tmp_path = dir.join("latest.tar.gz.tmp");

        if let Err(e) = self
            .colab
            .download_file(&session.colab_session_name, USERDATA_REMOTE_REL, &tmp_path)
            .await
        {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }

        let actual_size = finalize_backup_archive(&dir, &tmp_path)?;
        self.append_log(
            pod_id,
            format!("backup saved ({}, {actual_size} bytes)", trigger.as_str()),
        );
        self.notify_ui();
        Ok(Some(actual_size))
    }

    pub async fn manual_backup(&self, id: &str) -> Result<Option<u64>> {
        let active = self.db.active_sessions()?;
        let session = active
            .iter()
            .find(|s| s.pod_id == id && s.state.is_running_or_ready())
            .or_else(|| {
                active
                    .iter()
                    .find(|s| s.template_id == id && s.state.is_running_or_ready())
            })
            .cloned()
            .ok_or_else(|| {
                CmError::Conflict(format!(
                    "'{id}' has no active session in ready or idle state"
                ))
            })?;
        let template = self.get_template(&session.template_id)?;
        self.backup_user_folders(&template, &session, BackupTrigger::Manual)
            .await
    }

    pub async fn pull(&self, id: &str, remote_path: &str, local_path: &Path) -> Result<PullResult> {
        let remote = validate_pull_paths(remote_path, local_path)?;
        let active = self.db.active_sessions()?;
        let session = active
            .iter()
            .find(|s| s.pod_id == id && s.state.is_running_or_ready())
            .or_else(|| {
                active
                    .iter()
                    .find(|s| s.template_id == id && s.state.is_running_or_ready())
            })
            .cloned();
        let session = match session {
            Some(s) => s,
            None => {
                // Distinguish nonexistent template/pod from inactive one.
                if self.db.get_pod(id)?.is_none() && self.get_template(id).is_err() {
                    return Err(CmError::TemplateNotFound(id.to_owned()));
                }
                return Err(CmError::Conflict(format!(
                    "'{id}' has no active session in ready or idle state"
                )));
            }
        };
        let pod_id = session.pod_id.clone();

        let lock = self.template_lock(&pod_id);
        let _guard = lock.lock().await;

        self.record_bridge_activity(&pod_id, "pull");

        let probe_script = format!(
            "p='{remote}'\nif [ -d \"$p\" ]; then\n  tar -czf /content/cm/pull.tar.gz -C \"$(dirname \"$p\")\" \"$(basename \"$p\")\"\n  echo \"__CM_PULL=dir $(stat -c %s /content/cm/pull.tar.gz)\"\nelif [ -f \"$p\" ]; then\n  echo \"__CM_PULL=file $(stat -c %s \"$p\")\"\nelse\n  echo \"__CM_PULL=missing\"\nfi"
        );
        let raw = self
            .colab
            .exec_bash(&session.colab_session_name, &probe_script)
            .await?;

        let result = match parse_pull_marker(&raw)? {
            PullProbe::Missing => {
                return Err(CmError::NotFound("remote path not found".to_owned()));
            }
            PullProbe::File(size_bytes) => {
                self.append_log(
                    &pod_id,
                    format!("pulling file {remote} ({size_bytes} bytes)"),
                );
                if let Some(parent) = local_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let rel = remote.trim_start_matches('/');
                self.colab
                    .download_file(&session.colab_session_name, rel, local_path)
                    .await?;
                PullResult {
                    kind: "file",
                    local_path: local_path.to_string_lossy().to_string(),
                    size_bytes,
                }
            }
            PullProbe::Dir(size_bytes) => {
                self.append_log(
                    &pod_id,
                    format!("pulling directory {remote} ({size_bytes} bytes archive)"),
                );
                std::fs::create_dir_all(&self.paths.data_dir)?;
                let tmp_tar = self
                    .paths
                    .data_dir
                    .join(format!("pull-{}.tar.gz", uuid::Uuid::new_v4()));
                let dl_res = self
                    .colab
                    .download_file(
                        &session.colab_session_name,
                        "content/cm/pull.tar.gz",
                        &tmp_tar,
                    )
                    .await;
                let extract_res = match dl_res {
                    Ok(()) => {
                        let tar_clone = tmp_tar.clone();
                        let dest_clone = local_path.to_path_buf();
                        tokio::task::spawn_blocking(move || {
                            extract_pull_archive(&tar_clone, &dest_clone)
                        })
                        .await
                        .map_err(|e| CmError::Colab(format!("extract task failed: {e}")))?
                    }
                    Err(e) => Err(e),
                };
                let _ = std::fs::remove_file(&tmp_tar);
                let _ = self
                    .colab
                    .exec_bash(&session.colab_session_name, "rm -f /content/cm/pull.tar.gz")
                    .await;
                extract_res?;
                PullResult {
                    kind: "dir",
                    local_path: local_path.to_string_lossy().to_string(),
                    size_bytes,
                }
            }
        };

        self.record_bridge_activity(&pod_id, "pull");
        Ok(result)
    }

    pub async fn periodic_backup_tick(&self) {
        let Ok(sessions) = self.db.active_sessions() else {
            return;
        };
        for sess in sessions {
            if !sess.state.is_running_or_ready() {
                continue;
            }
            let Ok(template) = self.get_template(&sess.template_id) else {
                continue;
            };
            if template.user_folders.is_empty() {
                continue;
            }
            if let Err(e) = self
                .backup_user_folders(&template, &sess, BackupTrigger::Periodic)
                .await
            {
                warn!(pod = %sess.pod_id, template = %template.id, "periodic backup failed: {e}");
                self.append_log(&sess.pod_id, format!("periodic backup failed: {e}"));
            }
        }
    }

    async fn restore_user_folders(
        &self,
        template: &Template,
        session: &SessionRecord,
        no_restore: bool,
    ) -> Result<()> {
        if template.user_folders.is_empty() {
            return Ok(());
        }
        let pod_id = &session.pod_id;
        let latest = self.paths.userdata_dir.join(pod_id).join("latest.tar.gz");
        if !latest.exists() {
            return Ok(());
        }
        if no_restore {
            self.append_log(pod_id, "restore skipped by request");
            return Ok(());
        }

        let res = async {
            self.colab
                .upload_file(&session.colab_session_name, &latest, USERDATA_REMOTE_REL)
                .await?;
            let out = self
                .colab
                .exec_bash(
                    &session.colab_session_name,
                    "tar -xzf /content/cm/userdata.tar.gz -C / && rm -f /content/cm/userdata.tar.gz && echo __CM_RESTORE=ok",
                )
                .await?;
            let ok = out
                .lines()
                .map(|l| strip_ansi(l).trim_end_matches('\r').to_owned())
                .any(|l| l == "__CM_RESTORE=ok");
            if !ok {
                return Err(CmError::Colab(
                    "restore command did not emit __CM_RESTORE=ok".to_owned(),
                ));
            }
            Ok::<(), CmError>(())
        }
        .await;

        res.map_err(|e| {
            CmError::Colab(format!(
                "restore failed: {e}. Retry with --no-restore to start without your files."
            ))
        })
    }

    /// Open the SSH tunnel to the VM port and the local bridge on
    /// `local_port` for a pod, using the session's key.
    async fn open_tunnel_and_bridge(
        self: &Arc<Self>,
        pod_id: &str,
        colab_session_name: &str,
        local_port: u16,
        vm_port: u16,
        key: &Path,
    ) -> Result<()> {
        let (auth_flags, env_vars) = self.colab.colab_cli_auth_env();
        let tunnel = SshTunnel::start(
            self.colab.colab_bin(),
            &auth_flags,
            &env_vars,
            colab_session_name,
            vm_port,
            key,
            &self.paths.ssh_control_path(colab_session_name),
        )
        .await?;
        let upstream = tunnel.upstream_addr();
        self.tunnels
            .lock()
            .unwrap()
            .insert(pod_id.to_owned(), tunnel);
        let state_cb = Arc::clone(self);
        let cb = Arc::new(move |pid: &str, note: &str| {
            state_cb.record_bridge_activity(pid, note);
        });
        self.bridges
            .start_bridge(pod_id.to_owned(), local_port, upstream, cb)
            .await
            .map_err(|e| CmError::Bridge(format!("bridge error: {e}")))
    }

    /// After a daemon restart, reopen tunnels and bridges of pods that are
    /// still ready on Colab (they were children of the previous daemon).
    pub async fn reattach_active_tunnels(self: &Arc<Self>) {
        if !self.enable_tunnels {
            return;
        }
        let Ok(sessions) = self.db.active_sessions() else {
            return;
        };
        for sess in sessions {
            if !matches!(sess.state, SessionState::Ready | SessionState::Idle) {
                continue;
            }
            let (Ok(pod), Ok(template)) = (
                self.get_pod(&sess.pod_id),
                self.get_template(&sess.template_id),
            ) else {
                continue;
            };
            let (Some(local_port), Some(vm_port)) = (
                pod.local_port.or(template.contract.local_port),
                template.contract.vm_port,
            ) else {
                continue;
            };
            let key = self.paths.ssh_key_path(&sess.colab_session_name);
            if !key.exists() {
                self.append_log(
                    &sess.pod_id,
                    "cannot reopen tunnel after restart: session SSH key is missing",
                );
                continue;
            }
            self.append_log(
                &sess.pod_id,
                format!("reopening tunnel 127.0.0.1:{local_port} -> VM :{vm_port} after restart"),
            );
            // Colab takes a few seconds to free the SSH slot of the previous
            // daemon's tunnel (HTTP 429 until then): retry.
            let mut last_err = None;
            for attempt in 1..=REATTACH_ATTEMPTS {
                match self
                    .open_tunnel_and_bridge(
                        &sess.pod_id,
                        &sess.colab_session_name,
                        local_port,
                        vm_port,
                        &key,
                    )
                    .await
                {
                    Ok(()) => {
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        warn!(pod = %sess.pod_id, attempt, "reopening tunnel failed: {e}");
                        last_err = Some(e);
                        if attempt < REATTACH_ATTEMPTS {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        }
                    }
                }
            }
            if let Some(e) = last_err {
                self.append_log(&sess.pod_id, format!("ERROR: could not reopen tunnel: {e}"));
            } else {
                self.append_log(&sess.pod_id, "tunnel reopened");
            }
        }
        self.notify_ui();
    }

    async fn fail_session(&self, session: &mut SessionRecord, template: &Template, reason: String) {
        let reason = redact_credentials(&reason);
        let pod_id = session.pod_id.clone();
        error!(pod = %pod_id, template = %template.id, "session failed: {reason}");
        self.append_log(&pod_id, format!("ERROR: {reason}"));
        let _ = self.colab.stop_session(&session.colab_session_name).await;
        self.bridges.stop_bridge(&pod_id);
        let tunnel = { self.tunnels.lock().unwrap().remove(&pod_id) };
        if let Some(t) = tunnel {
            t.stop().await;
        }
        self.paths
            .remove_session_ssh_key(&session.colab_session_name);
        let _ = self.db.release_session_leases(&session.id);

        session.state = SessionState::Failed;
        session.stopped_at = Some(Utc::now());
        session.error_message = Some(reason.clone());
        let _ = self.db.update_session(session);
        let _ = self.db.record_event(
            EventKind::Err,
            Some(&template.id),
            &format!("{pod_id} failed to start."),
            &reason,
        );
        self.notify_ui();
    }

    pub async fn stop_pod(&self, id: &str, reason: &str, kind: EventKind) -> Result<SessionRecord> {
        let active = self.db.active_sessions()?;
        let mut session = active
            .iter()
            .find(|s| s.pod_id == id)
            .or_else(|| active.iter().find(|s| s.template_id == id))
            .cloned()
            .ok_or_else(|| CmError::SessionNotActive(id.to_owned()))?;
        let template = self.get_template(&session.template_id)?;
        let pod_id = session.pod_id.clone();

        session.state = SessionState::Stopping;
        self.db.update_session(&session)?;
        self.append_log(&pod_id, format!("stopping ({reason})"));
        self.notify_ui();

        if let Err(e) = self
            .backup_user_folders(&template, &session, BackupTrigger::Stop)
            .await
        {
            warn!(pod = %pod_id, template = %template.id, "stop backup failed: {e}");
            self.append_log(&pod_id, format!("backup failed: {e}"));
            let _ = self.db.record_event(
                EventKind::Err,
                Some(&template.id),
                "Backup failed",
                &e.to_string(),
            );
        }

        self.bridges.stop_bridge(&pod_id);
        let tunnel = { self.tunnels.lock().unwrap().remove(&pod_id) };
        if let Some(t) = tunnel {
            t.stop().await;
        }
        self.paths
            .remove_session_ssh_key(&session.colab_session_name);
        if let Err(e) = self.colab.stop_session(&session.colab_session_name).await {
            warn!(pod = %pod_id, template = %template.id, "colab stop warning: {e}");
        }
        self.db.release_session_leases(&session.id)?;
        self.failed_keepalives.lock().unwrap().remove(&session.id);

        let now = Utc::now();
        session.state = SessionState::Stopped;
        session.stopped_at = Some(now);
        session.stop_reason = Some(reason.to_owned());
        self.db.update_session(&session)?;

        let dur = (now - session.started_at).num_seconds();
        let title = match kind {
            EventKind::Auto => format!("{pod_id} turned itself off."),
            _ => format!("You turned off {pod_id}."),
        };
        let detail = format!(
            "{reason} ({:.1} credits in {}).",
            session.spent_cu,
            format_duration_secs(dur)
        );
        self.db
            .record_event(kind, Some(&template.id), &title, &detail)?;
        self.append_log(&pod_id, "stopped");
        self.notify_ui();
        Ok(session)
    }

    pub async fn stop_template(
        &self,
        id: &str,
        reason: &str,
        kind: EventKind,
    ) -> Result<SessionRecord> {
        self.stop_pod(id, reason, kind).await
    }

    pub fn extend_session(&self, id: &str, minutes: i64) -> Result<SessionRecord> {
        let active = self.db.active_sessions()?;
        let mut session = active
            .iter()
            .find(|s| s.pod_id == id)
            .or_else(|| active.iter().find(|s| s.template_id == id))
            .cloned()
            .ok_or_else(|| CmError::SessionNotActive(id.to_owned()))?;
        let now = Utc::now();
        let base = session.extended_until.filter(|t| *t > now).unwrap_or(now);
        session.extended_until = Some(base + chrono::Duration::minutes(minutes));
        session.last_use_at = now;
        session.state = SessionState::Ready;
        self.db.update_session(&session)?;
        self.db.record_event(
            EventKind::You,
            Some(&session.template_id),
            &format!("Kept {} on for {} more min.", session.pod_id, minutes),
            "",
        )?;
        self.notify_ui();
        Ok(session)
    }

    pub fn acquire_lease(&self, id: &str, owner: String, ttl_secs: u64) -> Result<Lease> {
        let active = self.db.active_sessions()?;
        let session = active
            .iter()
            .find(|s| s.pod_id == id)
            .or_else(|| active.iter().find(|s| s.template_id == id))
            .cloned()
            .ok_or_else(|| CmError::SessionNotActive(id.to_owned()))?;
        let now = Utc::now();
        let lease = Lease {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session.id.clone(),
            pod_id: session.pod_id.clone(),
            template_id: session.template_id.clone(),
            owner: owner.clone(),
            acquired_at: now,
            expires_at: now + chrono::Duration::seconds(ttl_secs as i64),
        };
        self.db.acquire_lease(&lease)?;
        self.append_log(
            &session.pod_id,
            format!("lease acquired by {owner} ({ttl_secs}s)"),
        );
        self.notify_ui();
        Ok(lease)
    }

    pub fn release_lease(&self, lease_id: &str) -> Result<bool> {
        let removed = self.db.release_lease(lease_id)?;
        if removed {
            self.notify_ui();
        }
        Ok(removed)
    }

    pub fn renew_lease(&self, lease_id: &str, ttl_secs: u64) -> Result<Lease> {
        if ttl_secs == 0 {
            return Err(CmError::Validation("ttl_secs must be positive".to_owned()));
        }
        let expires_at = Utc::now() + chrono::Duration::seconds(ttl_secs as i64);
        let lease = self
            .db
            .renew_lease(lease_id, expires_at)?
            .ok_or_else(|| CmError::NotFound(format!("lease '{lease_id}' not found or expired")))?;
        self.notify_ui();
        Ok(lease)
    }

    /// Resets a session's idle timer (it was used just now).
    fn mark_session_used(&self, session_id: &str) {
        if let Ok(active) = self.db.active_sessions()
            && let Some(mut session) = active.into_iter().find(|s| s.id == session_id)
        {
            session.last_use_at = Utc::now();
            if session.state == SessionState::Idle {
                session.state = SessionState::Ready;
            }
            let _ = self.db.update_session(&session);
        }
    }

    pub fn record_bridge_activity(&self, pod_id: &str, note: &str) {
        if let Ok(active) = self.db.active_sessions()
            && let Some(mut session) = active
                .iter()
                .find(|s| s.pod_id == pod_id)
                .or_else(|| active.iter().find(|s| s.template_id == pod_id))
                .cloned()
        {
            session.last_use_at = Utc::now();
            if session.state == SessionState::Idle {
                session.state = SessionState::Ready;
            }
            let _ = self.db.update_session(&session);
        }
        if note != "traffic" {
            self.append_log(pod_id, format!("bridge: {note}"));
        } else {
            self.notify_ui();
        }
    }

    /// Periodic tick: accrue CU costs, check session/daily budget, check idle timeouts.
    pub async fn supervisor_tick(&self) {
        let now = Utc::now();
        let elapsed_secs = {
            let mut last = self.last_tick.lock().unwrap();
            let secs = (now - *last).num_milliseconds() as f64 / 1000.0;
            *last = now;
            secs.max(0.0)
        };

        let Ok(sessions) = self.db.active_sessions() else {
            return;
        };
        let Ok(leases) = self.db.active_leases() else {
            return;
        };
        let Ok(limits) = self.db.spending_limits() else {
            return;
        };
        let mut today_spent = self.db.spend_today_cu().unwrap_or(0.0);
        let (win_start, win_end) = current_month_window(now, limits.month_start_day);
        let mut month_spent = self.db.spend_between_cu(win_start, win_end).unwrap_or(0.0);

        let session_rates = self.session_rates(&sessions);
        for mut sess in sessions {
            if sess.state == SessionState::Stopping {
                continue;
            }
            let rate = session_rates.get(&sess.id).copied().unwrap_or(0.0);
            let delta_cu = accrue_cost(rate, elapsed_secs);
            sess.spent_cu += delta_cu;
            today_spent += delta_cu;
            month_spent += delta_cu;
            let _ = self.db.update_session(&sess);

            let Ok(template) = self.get_template(&sess.template_id) else {
                continue;
            };

            if let Some(reason) =
                session_budget_exceeded(&sess, &template, today_spent, month_spent, limits)
            {
                let _ = self.stop_pod(&sess.pod_id, &reason, EventKind::Auto).await;
                continue;
            }

            if sess.state.is_running_or_ready() {
                let has_lease = leases.iter().any(|l| l.session_id == sess.id);
                let extended = sess.extended_until.is_some_and(|t| t > now);
                let idle_secs = (now - sess.last_use_at).num_seconds();
                let limit_secs = (template.idle_minutes as i64) * 60;

                if !has_lease && !extended && idle_secs >= limit_secs {
                    let reason = format!("Nobody used it for {} minutes", template.idle_minutes);
                    let _ = self.stop_pod(&sess.pod_id, &reason, EventKind::Auto).await;
                }
            }
        }
        self.notify_ui();
    }

    pub async fn send_all_keepalives(&self) {
        let Ok(sessions) = self.db.active_sessions() else {
            return;
        };
        let targets: Vec<SessionRecord> = sessions
            .into_iter()
            .filter(|s| {
                s.endpoint.is_some()
                    && s.state != SessionState::Creating
                    && s.state != SessionState::Stopping
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let mut all_ok = true;
        let mut last_err = None;
        for sess in targets {
            let Some(ep) = sess.endpoint.as_deref() else {
                continue;
            };
            match self
                .colab
                .send_keepalive(&sess.colab_session_name, ep)
                .await
            {
                Ok(()) => {
                    self.failed_keepalives.lock().unwrap().remove(&sess.id);
                }
                Err(e) => {
                    all_ok = false;
                    let e = redact_credentials(&e.to_string());
                    last_err = Some(e.clone());
                    self.failed_keepalives
                        .lock()
                        .unwrap()
                        .insert(sess.id.clone());
                    warn!(session = %sess.colab_session_name, "keepalive failed: {e}");
                }
            }
        }
        let mut wd = self.watchdog.lock().unwrap();
        wd.connected = all_ok;
        if all_ok {
            wd.last_heartbeat_at = Some(Utc::now());
            wd.last_error = None;
        } else {
            wd.last_error = last_err;
        }
        drop(wd);
        self.notify_ui();
    }

    pub async fn sample_usage(&self) {
        let auth = self.colab.auth_status().await;
        *self.auth_status.lock().unwrap() = auth.clone();
        if !auth.authenticated {
            *self.last_usage_error.lock().unwrap() =
                Some("Not signed in to Google Colab".to_owned());
            self.notify_ui();
            return;
        }
        match self.colab.get_usage().await {
            Ok(usage) => {
                *self.last_usage_error.lock().unwrap() = None;
                *self.eligible_gpus.lock().unwrap() = usage.eligible_gpus.clone();
                // With a single VM running, Colab's rate is that GPU's rate.
                if usage.assignments_count == 1
                    && usage.rate_cu_h > 0.0
                    && let Ok(active) = self.db.active_sessions()
                    && let [only] = active.as_slice()
                    && matches!(only.state, SessionState::Ready | SessionState::Idle)
                {
                    let _ = self
                        .db
                        .upsert_gpu_rate(only.gpu, usage.rate_cu_h, MeasureSource::Run);
                }
                let _ = self.db.record_usage_sample(
                    usage.balance_cu,
                    usage.rate_cu_h,
                    usage.assignments_count,
                );
                self.notify_ui();
            }
            Err(e) => {
                info!("usage sampling skipped/failed: {e}");
                *self.last_usage_error.lock().unwrap() = Some(e.to_string());
                self.notify_ui();
            }
        }
    }

    pub async fn begin_login(&self, redirect_uri: Option<&str>) -> Result<String> {
        let pending = self.colab.begin_login(redirect_uri).await?;
        let url = pending.auth_url.clone();
        *self.pending_login.lock().unwrap() = Some(pending);
        Ok(url)
    }

    pub async fn complete_login(
        &self,
        code: &str,
        expected_state: Option<&str>,
    ) -> Result<Option<String>> {
        let pending = { self.pending_login.lock().unwrap().clone() };
        if let Some(st) = expected_state {
            let matches = pending.as_ref().is_some_and(|p| p.state == st);
            if !matches {
                return Err(CmError::Validation(
                    "OAuth state mismatch; please try signing in again".to_owned(),
                ));
            }
        }
        let verifier = pending
            .as_ref()
            .map(|p| p.code_verifier.as_str())
            .unwrap_or("");
        let redirect_uri = pending
            .as_ref()
            .map(|p| p.redirect_uri.as_str())
            .unwrap_or("https://sdk.cloud.google.com/applicationdefaultauthcode.html");
        let completed = self
            .colab
            .complete_login(code, verifier, redirect_uri)
            .await?;
        *self.pending_login.lock().unwrap() = None;
        *self.auth_status.lock().unwrap() = AuthStatus {
            authenticated: true,
            mode: AuthMode::ManagedAdc,
            email: completed.email.clone(),
            detail: None,
        };
        *self.last_usage_error.lock().unwrap() = None;
        self.sample_usage().await;
        Ok(completed.email)
    }

    pub async fn import_credentials(&self, raw_json: &str) -> Result<Option<String>> {
        let completed = self.colab.import_credentials(raw_json).await?;
        *self.auth_status.lock().unwrap() = AuthStatus {
            authenticated: true,
            mode: AuthMode::ManagedAdc,
            email: completed.email.clone(),
            detail: None,
        };
        *self.last_usage_error.lock().unwrap() = None;
        self.sample_usage().await;
        Ok(completed.email)
    }

    pub async fn logout(&self) -> Result<()> {
        self.colab.logout().await?;
        *self.pending_login.lock().unwrap() = None;
        *self.auth_status.lock().unwrap() = AuthStatus {
            authenticated: false,
            mode: AuthMode::None,
            email: None,
            detail: None,
        };
        *self.last_usage_error.lock().unwrap() = Some("Signed out".to_owned());
        self.notify_ui();
        Ok(())
    }

    pub async fn reconcile_sessions(self: &Arc<Self>) {
        let Ok(remote) = self.colab.list_sessions().await else {
            return;
        };
        self.stop_stray_calibration_vms(&remote).await;
        let Ok(active) = self.db.active_sessions() else {
            return;
        };
        for mut sess in active {
            if sess.state == SessionState::Creating || sess.state == SessionState::Stopping {
                continue;
            }
            let still_exists = remote.iter().any(|r| {
                r.name == sess.colab_session_name
                    || sess.endpoint.as_deref() == Some(r.endpoint.as_str())
            });
            if still_exists {
                continue;
            }
            let keepalive_failed = self.failed_keepalives.lock().unwrap().contains(&sess.id);
            // Outage guard: if Colab returns an empty list, require a failed keepalive too.
            if remote.is_empty() && !keepalive_failed {
                warn!(
                    session = %sess.colab_session_name,
                    "session missing from empty remote list without keepalive failure; skipping loss detection"
                );
                continue;
            }

            warn!(session = %sess.colab_session_name, "session vanished on Colab backend");
            let pod_id = sess.pod_id.clone();
            self.bridges.stop_bridge(&pod_id);
            let tunnel = { self.tunnels.lock().unwrap().remove(&pod_id) };
            if let Some(t) = tunnel {
                t.stop().await;
            }
            self.paths.remove_session_ssh_key(&sess.colab_session_name);
            let _ = self.db.release_session_leases(&sess.id);
            self.failed_keepalives.lock().unwrap().remove(&sess.id);

            let now = Utc::now();
            sess.state = SessionState::Lost;
            sess.stopped_at = Some(now);
            sess.stop_reason = Some("Ended remotely on Colab".to_owned());
            let _ = self.db.update_session(&sess);

            let template = self.get_template(&sess.template_id).ok();
            let _ = self.db.record_event(
                EventKind::Err,
                Some(&sess.template_id),
                &format!("{pod_id} was ended by Colab"),
                "Session was no longer listed on Colab.",
            );
            self.append_log(&pod_id, "session lost: ended by Colab");
            self.notify_ui();

            if let Some(tpl) = template
                && tpl.on_lost == OnLost::Recreate
            {
                let since = now - chrono::Duration::minutes(60);
                let recent_losses = self
                    .db
                    .count_recent_lost_sessions_for_pod(&pod_id, since)
                    .unwrap_or(0);
                if recent_losses >= 2 {
                    let _ = self.db.record_event(
                        EventKind::Err,
                        Some(&tpl.id),
                        &format!("{pod_id} was lost twice within an hour; not recreating"),
                        "Automatic recovery paused to avoid repeated loss.",
                    );
                    self.notify_ui();
                } else if let Err(e) = self
                    .start_pod(&pod_id, "recovery", Some(sess.gpu), None, 3600, false)
                    .await
                {
                    let _ = self.db.record_event(
                        EventKind::Err,
                        Some(&tpl.id),
                        &format!("{pod_id} recovery start failed"),
                        &e.to_string(),
                    );
                    self.notify_ui();
                }
            }
        }
    }
}

pub fn format_bytes_short(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Delete SSH material of sessions that are no longer active (left over by
/// a daemon that stopped before tearing a session down), including the
/// former shared key files directly under `ssh/`.
fn remove_stale_ssh_keys(paths: &AppPaths, db: &Database) {
    let active: HashSet<String> = db
        .active_sessions()
        .map(|v| v.into_iter().map(|s| s.colab_session_name).collect())
        .unwrap_or_default();
    let Ok(entries) = std::fs::read_dir(paths.data_dir.join("ssh")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if path.is_dir() {
            if !active.contains(&name) {
                let _ = std::fs::remove_dir_all(&path);
            }
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

pub fn spawn_background_loops(state: Arc<ManagerState>) {
    let s0 = Arc::clone(&state);
    tokio::spawn(async move {
        s0.reattach_active_tunnels().await;
    });

    let s1 = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(SUPERVISOR_TICK_SECS));
        loop {
            interval.tick().await;
            s1.supervisor_tick().await;
        }
    });

    let s2 = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(KEEPALIVE_INTERVAL_SECS));
        loop {
            interval.tick().await;
            s2.send_all_keepalives().await;
        }
    });

    let s_probe = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(VM_PROBE_INTERVAL_SECS));
        loop {
            interval.tick().await;
            s_probe.probe_all_vms().await;
        }
    });

    let s3 = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(USAGE_SAMPLE_INTERVAL_SECS));
        loop {
            interval.tick().await;
            s3.sample_usage().await;
        }
    });

    let s4 = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            s4.reconcile_sessions().await;
        }
    });

    let s5 = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(Duration::from_secs(USERDATA_BACKUP_INTERVAL_SECS));
        interval.tick().await;
        loop {
            interval.tick().await;
            s5.periodic_backup_tick().await;
        }
    });
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_script_output(name: &str, output: &str) -> (Result<()>, Vec<String>) {
    let mut exit_code: Option<i32> = None;
    let mut tail_lines = Vec::new();
    for raw_line in output.lines() {
        let cleaned = strip_ansi(raw_line).trim_end_matches('\r').to_owned();
        if exit_code.is_some() {
            tail_lines.push(cleaned);
            continue;
        }
        if let Some(rest) = cleaned.strip_prefix("__CM_EXIT=")
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
            && let Ok(code) = rest.parse::<i32>()
        {
            exit_code = Some(code);
        }
    }

    let res = match exit_code {
        None => Err(CmError::Colab(format!("{name} produced no exit status"))),
        Some(0) => Ok(()),
        Some(code) => Err(CmError::Colab(format!("{name} exited with code {code}"))),
    };
    (res, tail_lines)
}

fn parse_backup_marker(output: &str) -> Result<Option<u64>> {
    for raw_line in output.lines() {
        let cleaned = strip_ansi(raw_line).trim_end_matches('\r').to_owned();
        if let Some(rest) = cleaned.strip_prefix("__CM_BACKUP=") {
            if rest == "empty" {
                return Ok(None);
            }
            if !rest.is_empty()
                && rest.chars().all(|c| c.is_ascii_digit())
                && let Ok(size) = rest.parse::<u64>()
            {
                return Ok(Some(size));
            }
        }
    }
    Err(CmError::Colab(
        "backup produced no status marker".to_owned(),
    ))
}

fn finalize_backup_archive(dir: &Path, tmp_path: &Path) -> Result<u64> {
    let verify = (|| -> Result<u64> {
        let meta = std::fs::metadata(tmp_path)?;
        let len = meta.len();
        if len == 0 || len > USERDATA_MAX_BYTES {
            return Err(CmError::Colab(format!(
                "invalid backup archive size: {len} bytes"
            )));
        }
        let mut f = std::fs::File::open(tmp_path)?;
        let mut magic = [0u8; 2];
        f.read_exact(&mut magic)
            .map_err(|_| CmError::Colab("backup archive is shorter than 2 bytes".to_owned()))?;
        if magic != [0x1f, 0x8b] {
            return Err(CmError::Colab(
                "downloaded backup is not a valid gzip archive".to_owned(),
            ));
        }
        Ok(len)
    })();

    let len = match verify {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(tmp_path);
            return Err(e);
        }
    };

    let latest = dir.join("latest.tar.gz");
    let previous = dir.join("previous.tar.gz");
    if latest.exists() {
        std::fs::rename(&latest, &previous)?;
    }
    std::fs::rename(tmp_path, &latest)?;
    Ok(len)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PullProbe {
    Missing,
    File(u64),
    Dir(u64),
}

fn validate_pull_paths(remote_path: &str, local_path: &Path) -> Result<String> {
    if !remote_path.starts_with("/content/") || remote_path.contains("..") {
        return Err(CmError::Validation(format!(
            "remote_path '{remote_path}' must start with /content/ and contain no '..'"
        )));
    }
    if remote_path.contains('\'') {
        return Err(CmError::Validation(format!(
            "remote_path '{remote_path}' must not contain single quotes"
        )));
    }
    let normalized = remote_path.trim_end_matches('/');
    if normalized == "/content" || normalized.is_empty() {
        return Err(CmError::Validation(format!(
            "remote_path '{remote_path}' must point to a file or directory inside /content/"
        )));
    }
    if !local_path.is_absolute() {
        return Err(CmError::Validation(format!(
            "local_path '{}' must be absolute",
            local_path.display()
        )));
    }
    if local_path.exists() {
        if local_path.is_dir() {
            if std::fs::read_dir(local_path)?.next().is_some() {
                return Err(CmError::Validation(format!(
                    "local_path '{}' is a non-empty directory",
                    local_path.display()
                )));
            }
        } else {
            return Err(CmError::Validation("local_path exists".to_owned()));
        }
    }
    Ok(normalized.to_owned())
}

fn parse_pull_marker(output: &str) -> Result<PullProbe> {
    for raw_line in output.lines() {
        let cleaned = strip_ansi(raw_line).trim_end_matches('\r').to_owned();
        if let Some(rest) = cleaned.strip_prefix("__CM_PULL=") {
            if rest == "missing" {
                return Ok(PullProbe::Missing);
            }
            if let Some(sz) = rest.strip_prefix("file ")
                && let Ok(n) = sz.trim().parse::<u64>()
            {
                return Ok(PullProbe::File(n));
            }
            if let Some(sz) = rest.strip_prefix("dir ")
                && let Ok(n) = sz.trim().parse::<u64>()
            {
                return Ok(PullProbe::Dir(n));
            }
        }
    }
    Err(CmError::Colab("pull produced no status marker".to_owned()))
}

fn extract_pull_archive(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    let file = std::fs::File::open(archive_path)?;
    let dec = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(dec);
    std::fs::create_dir_all(dest_dir)?;

    for entry_res in archive.entries()? {
        let mut entry = entry_res?;
        let raw_path = entry.path()?.into_owned();
        if raw_path.is_absolute() {
            return Err(CmError::Validation(format!(
                "archive entry '{}' has an absolute path",
                raw_path.display()
            )));
        }
        let mut comps = raw_path.components();
        for c in raw_path.components() {
            if matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                return Err(CmError::Validation(format!(
                    "archive entry '{}' contains invalid path component",
                    raw_path.display()
                )));
            }
        }
        // Strip top-level directory
        let _first = comps.next();
        let rel: PathBuf = comps.collect();
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = dest_dir.join(&rel);
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            std::fs::create_dir_all(&target)?;
        } else if entry_type.is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            entry.unpack(&target)?;
        }
    }
    Ok(())
}

/// Choose a bridge port. Without a range: `preferred`, or the next free port
/// above it. With a range: `preferred` if it is inside and free, otherwise
/// the first free port of the range.
fn pick_local_port(
    preferred: u16,
    used: &HashSet<u16>,
    range: Option<(u16, u16)>,
) -> Result<u16> {
    match range {
        None => {
            let mut port = preferred;
            while used.contains(&port) {
                port = port
                    .checked_add(1)
                    .ok_or_else(|| CmError::Validation("no available local port".to_owned()))?;
            }
            Ok(port)
        }
        Some((lo, hi)) => {
            if (lo..=hi).contains(&preferred) && !used.contains(&preferred) {
                return Ok(preferred);
            }
            (lo..=hi).find(|p| !used.contains(p)).ok_or_else(|| {
                CmError::Validation(format!(
                    "no free port in {lo}-{hi} (CM_PORT_RANGE): delete a pod or widen the range"
                ))
            })
        }
    }
}

#[cfg(test)]
mod port_tests {
    use super::pick_local_port;
    use std::collections::HashSet;

    #[test]
    fn picks_ports_with_and_without_range() {
        let used: HashSet<u16> = [18082, 18000].into_iter().collect();
        assert_eq!(pick_local_port(18082, &used, None).unwrap(), 18083);
        assert_eq!(pick_local_port(18005, &used, Some((18000, 18019))).unwrap(), 18005);
        assert_eq!(pick_local_port(18082, &used, Some((18000, 18019))).unwrap(), 18001);
        let full: HashSet<u16> = (18000..=18001).collect();
        assert!(pick_local_port(18000, &full, Some((18000, 18001))).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cm_colab::MockColabClient;

    #[test]
    fn parses_script_exit_markers_with_ansi_and_cr() {
        let (res, lines) = parse_script_output(
            "install",
            "preamble\r\n\x1b[32m__CM_EXIT=0\x1b[0m\r\nline1\r\nline2\n",
        );
        assert!(res.is_ok());
        assert_eq!(lines, vec!["line1", "line2"]);

        let (res, lines) = parse_script_output("install", "__CM_EXIT=3\nerr line\n");
        let msg = res.unwrap_err().to_string();
        assert!(msg.contains("install exited with code 3"));
        assert_eq!(lines, vec!["err line"]);

        let (res, lines) = parse_script_output("start", "no marker here\n");
        let msg = res.unwrap_err().to_string();
        assert!(msg.contains("start produced no exit status"));
        assert!(lines.is_empty());
    }

    #[test]
    fn parses_backup_markers_and_finalizes_archive() {
        assert_eq!(parse_backup_marker("__CM_BACKUP=empty\n").unwrap(), None);
        assert_eq!(
            parse_backup_marker("log\n__CM_BACKUP=1234\n").unwrap(),
            Some(1234)
        );
        assert!(parse_backup_marker("no marker").is_err());

        let dir = std::env::temp_dir().join(format!("cm-bk-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Bad magic cleans up tmp and leaves latest untouched
        let bad_tmp = dir.join("latest.tar.gz.tmp");
        std::fs::write(&bad_tmp, b"not-gzip").unwrap();
        assert!(finalize_backup_archive(&dir, &bad_tmp).is_err());
        assert!(!bad_tmp.exists());

        // First valid archive -> latest.tar.gz
        let tmp1 = dir.join("latest.tar.gz.tmp");
        std::fs::write(&tmp1, [0x1f, 0x8b, 0x08, 0x00, 0x01]).unwrap();
        assert_eq!(finalize_backup_archive(&dir, &tmp1).unwrap(), 5);
        assert!(dir.join("latest.tar.gz").exists());
        assert!(!dir.join("previous.tar.gz").exists());

        // Second valid archive rotates first to previous.tar.gz
        let tmp2 = dir.join("latest.tar.gz.tmp");
        std::fs::write(&tmp2, [0x1f, 0x8b, 0x08, 0x00, 0x02, 0x03]).unwrap();
        assert_eq!(finalize_backup_archive(&dir, &tmp2).unwrap(), 6);
        assert_eq!(std::fs::read(dir.join("previous.tar.gz")).unwrap().len(), 5);
        assert_eq!(std::fs::read(dir.join("latest.tar.gz")).unwrap().len(), 6);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pull_path_validation_and_archive_safety() {
        let tmp = std::env::temp_dir().join(format!("cm-pull-val-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        // Invalid remote paths
        assert!(validate_pull_paths("/etc/passwd", &tmp.join("a")).is_err());
        assert!(validate_pull_paths("/content/../etc/passwd", &tmp.join("a")).is_err());
        assert!(validate_pull_paths("/content/a'b", &tmp.join("a")).is_err());
        assert!(validate_pull_paths("/content/", &tmp.join("a")).is_err());

        // Relative local path
        assert!(validate_pull_paths("/content/work/a.txt", Path::new("rel/a.txt")).is_err());

        // Existing file local path
        let existing_file = tmp.join("existing.txt");
        std::fs::write(&existing_file, b"hi").unwrap();
        assert!(validate_pull_paths("/content/work/a.txt", &existing_file).is_err());

        // Non-empty directory
        assert!(validate_pull_paths("/content/work", &tmp).is_err());

        // Empty directory is valid
        let empty_dir = tmp.join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        assert_eq!(
            validate_pull_paths("/content/work/", &empty_dir).unwrap(),
            "/content/work"
        );

        // Archive with .. entry is rejected
        let build_raw_tar_gz = |entry_name: &str, out_path: &Path| {
            let mut header = tar::Header::new_gnu();
            let raw = header.as_mut_bytes();
            let name_bytes = entry_name.as_bytes();
            raw[..100].fill(0);
            raw[..name_bytes.len()].copy_from_slice(name_bytes);
            header.set_size(2);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();

            let mut tar_buf = Vec::new();
            tar_buf.extend_from_slice(header.as_bytes());
            let mut data_block = [0u8; 512];
            data_block[..2].copy_from_slice(b"hi");
            tar_buf.extend_from_slice(&data_block);
            tar_buf.extend_from_slice(&[0u8; 1024]);

            let f = std::fs::File::create(out_path).unwrap();
            let mut enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
            std::io::Write::write_all(&mut enc, &tar_buf).unwrap();
            enc.finish().unwrap();
        };

        let dotdot_tar = tmp.join("dotdot.tar.gz");
        build_raw_tar_gz("work/../evil.txt", &dotdot_tar);
        assert!(extract_pull_archive(&dotdot_tar, &tmp.join("out1")).is_err());

        let abs_tar = tmp.join("abs.tar.gz");
        build_raw_tar_gz("/etc/evil.txt", &abs_tar);
        assert!(extract_pull_archive(&abs_tar, &tmp.join("out2")).is_err());

        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn template_logs_survive_restart() {
        let root = std::env::temp_dir().join(format!("cm-mgr-test-{}", uuid::Uuid::new_v4()));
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
        {
            let db = Database::open(&paths.db_path).unwrap();
            let state = ManagerState::new(
                paths.clone(),
                db,
                Arc::new(MockColabClient::default()),
                false,
            )
            .unwrap();
            state.append_log("workbench", "first line");
            state.append_log("workbench", "second line");
            assert_eq!(state.recent_logs("workbench", 10).len(), 2);
        }
        let db = Database::open(&paths.db_path).unwrap();
        let state = ManagerState::new(
            paths.clone(),
            db,
            Arc::new(MockColabClient::default()),
            false,
        )
        .unwrap();
        state.append_log("workbench", "third line");
        let lines = state.recent_logs("workbench", 10);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].ends_with("  first line"), "{lines:?}");
        assert_eq!(lines[1].len(), "HH:MM:SS  second line".len(), "{lines:?}");
        assert!(state.recent_logs("unknown-tpl", 10).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn session_rates_use_measured_rates_then_colab_share() {
        let root = std::env::temp_dir().join(format!("cm-mgr-test-{}", uuid::Uuid::new_v4()));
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
        let db = Database::open(&paths.db_path).unwrap();
        let state =
            ManagerState::new(paths, db, Arc::new(MockColabClient::default()), false).unwrap();
        let sess = |id: &str, gpu: GpuTier| SessionRecord {
            id: id.to_owned(),
            pod_id: id.to_owned(),
            template_id: id.to_owned(),
            colab_session_name: format!("cm-{id}"),
            endpoint: None,
            gpu,
            state: SessionState::Ready,
            current_phase: None,
            phase_started_at: None,
            started_at: Utc::now(),
            ready_at: None,
            stopped_at: None,
            last_use_at: Utc::now(),
            extended_until: None,
            spent_cu: 0.0,
            stop_reason: None,
            error_message: None,
            initiator: "cli".to_owned(),
        };
        let sessions = vec![
            sess("a", GpuTier::L4),
            sess("b", GpuTier::G4),
            sess("c", GpuTier::T4),
        ];

        // Nothing known: no rate at all.
        assert!(state.session_rates(&sessions).is_empty());

        // Colab's total is shared among GPUs without a measured rate.
        state
            .db
            .upsert_gpu_rate(GpuTier::L4, 4.8, MeasureSource::Run)
            .unwrap();
        state.db.record_usage_sample(300.0, 10.0, 3).unwrap();
        let rates = state.session_rates(&sessions);
        assert_eq!(rates.get("a"), Some(&4.8));
        assert!((rates["b"] - 2.6).abs() < 1e-9 && (rates["c"] - 2.6).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn run_script_rejects_heredoc_marker_in_body() {
        let root = std::env::temp_dir().join(format!("cm-mgr-test-{}", uuid::Uuid::new_v4()));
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
        let db = Database::open(&paths.db_path).unwrap();
        let mock = Arc::new(MockColabClient::default());
        let state = ManagerState::new(paths, db, mock.clone(), false).unwrap();

        let err = state
            .run_script(
                "workbench",
                "cm-workbench",
                "install",
                "echo hi\n__CM_EOF__\necho bye\n",
                Duration::from_secs(60),
                false,
                &[],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CmError::Validation(_)));
        assert!(mock.state.lock().unwrap().recorded_bash.is_empty());

        let _ = std::fs::remove_dir_all(root);
    }
}
