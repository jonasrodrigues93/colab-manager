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
    session_budget_exceeded,
};
use cm_core::secrets::{
    SecretInfo, delete_secret, format_secrets_env, get_secret, list_secrets, redact, set_secret,
};
use cm_core::templates::{
    ScriptKind, delete_template, load_all_templates, load_template, read_script, resolve_start_gpu,
    save_template, validate_template_id, write_script,
};
use cm_core::{
    AppPaths, CmError, Database, EventKind, GpuTier, HistorySnapshot, Lease, OnLost, Result,
    SessionRecord, SessionState, SetupPhase, SpendingLimits, StatusSnapshot, Template,
    TemplateView, WatchdogStatus,
};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

const WATCHDOG_TIMEOUT_SECS: u64 = 300;
const WATCHDOG_CHECK_SECS: u64 = 15;
const KEEPALIVE_INTERVAL_SECS: u64 = 60;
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
    watchdog: Mutex<WatchdogStatus>,
    auth_status: Mutex<AuthStatus>,
    pending_login: Mutex<Option<PendingOAuthLogin>>,
    last_usage_error: Mutex<Option<String>>,
    eligible_gpus: Mutex<Option<Vec<GpuTier>>>,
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

        let (ui_events, _) = broadcast::channel(64);
        Ok(Arc::new(Self {
            paths,
            db,
            colab,
            bridges: BridgeManager::new(),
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
            last_usage_error: Mutex::new(None),
            eligible_gpus: Mutex::new(None),
            last_tick: Mutex::new(Utc::now()),
            ui_events,
            enable_tunnels,
        }))
    }

    pub fn subscribe_ui(&self) -> broadcast::Receiver<()> {
        self.ui_events.subscribe()
    }

    pub fn notify_ui(&self) {
        let _ = self.ui_events.send(());
    }

    pub fn append_log(&self, template_id: &str, line: impl Into<String>) {
        let now = Utc::now();
        let line = line.into();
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

    pub fn set_secret(&self, name: &str, value: &str) -> Result<()> {
        set_secret(&self.paths.config_dir, name, value)?;
        self.notify_ui();
        Ok(())
    }

    pub fn delete_secret(&self, name: &str) -> Result<()> {
        delete_secret(&self.paths.config_dir, name)?;
        self.notify_ui();
        Ok(())
    }

    pub fn snapshot(&self) -> Result<StatusSnapshot> {
        let now = Utc::now();
        let templates = self.list_templates()?;
        let active_sessions = self.db.active_sessions()?;
        let leases = self.db.active_leases()?;
        let limits = self.db.spending_limits()?;
        let latest_usage = self.db.latest_usage_sample()?;
        let today_spent_cu = self.db.spend_today_cu()?;
        let (win_start, win_end) = current_month_window(now, limits.month_start_day);
        let month_spent_cu = self.db.spend_between_cu(win_start, win_end)?;

        let mut live_rate_cu_h = 0.0;
        let mut template_views = Vec::with_capacity(templates.len());

        for t in templates {
            let active_session = active_sessions
                .iter()
                .find(|s| s.template_id == t.id)
                .cloned();
            if let Some(ref sess) = active_session
                && sess.state != SessionState::Stopping
            {
                live_rate_cu_h += sess.gpu.rate_cu_per_hour();
            }

            let tpl_leases: Vec<Lease> = leases
                .iter()
                .filter(|l| l.template_id == t.id)
                .cloned()
                .collect();

            let prev_finished = self.db.last_finished_session(&t.id)?;
            let last_outcome = prev_finished.as_ref().map(|p| p.state);
            let last_stop_reason = prev_finished.as_ref().and_then(|p| p.stop_reason.clone());
            let last_used_label = match prev_finished {
                Some(prev) => {
                    let dur = prev
                        .stopped_at
                        .map(|t| (t - prev.started_at).num_seconds())
                        .unwrap_or(0);
                    let day_label = if prev.started_at.date_naive() == now.date_naive() {
                        "today".to_owned()
                    } else if prev.started_at.date_naive()
                        == (now - chrono::Duration::days(1)).date_naive()
                    {
                        "yesterday".to_owned()
                    } else {
                        prev.started_at.format("%b %-d").to_string()
                    };
                    Some(format!("{day_label}, {}", format_duration_secs(dur)))
                }
                None => None,
            };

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
            limits,
            watchdog,
            templates: template_views,
        })
    }

    pub fn history_snapshot(&self) -> Result<HistorySnapshot> {
        let templates = self.list_templates()?;
        let limits = self.db.spending_limits()?;
        let (win_start, win_end) = current_month_window(Utc::now(), limits.month_start_day);
        let month_spent_cu = self.db.spend_between_cu(win_start, win_end)?;
        let daily_by_template = self.db.daily_spend_last_30_days()?;
        let template_summaries = self
            .db
            .month_spend_by_template(&templates, win_start, win_end)?;
        let usage_samples = self.db.recent_usage_samples(30)?;
        let events = self.db.recent_events(60)?;

        Ok(HistorySnapshot {
            month_spent_cu,
            daily_by_template,
            template_summaries,
            usage_samples,
            events,
            limits,
        })
    }

    /// Start a template session asynchronously and begin setup phases.
    ///
    /// `gpu` picks one of the template's supported GPUs; it may be omitted
    /// only when the template supports exactly one. There is no fallback:
    /// if Colab cannot allocate it, the session fails.
    pub async fn start_template(
        self: &Arc<Self>,
        template_id: &str,
        initiator: &str,
        gpu: Option<GpuTier>,
        lease_owner: Option<String>,
        lease_ttl_secs: u64,
        no_restore: bool,
    ) -> Result<SessionRecord> {
        validate_template_id(template_id)?;
        let template = self.get_template(template_id)?;

        if self
            .db
            .active_sessions()?
            .iter()
            .any(|s| s.template_id == template_id)
        {
            return Err(CmError::SessionAlreadyActive(template_id.to_owned()));
        }

        let eligible = self.eligible_gpus.lock().unwrap().clone();
        let gpu = resolve_start_gpu(&template, gpu, eligible.as_deref())?;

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

        let now = Utc::now();
        let session_id = uuid::Uuid::new_v4().to_string();
        let colab_session_name = format!("cm-{template_id}");

        let session = SessionRecord {
            id: session_id.clone(),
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
                template_id: template.id.clone(),
                owner,
                acquired_at: now,
                expires_at: now + chrono::Duration::seconds(lease_ttl_secs as i64),
            };
            self.db.acquire_lease(&lease)?;
        }

        let kind = if initiator == "you" {
            EventKind::You
        } else {
            EventKind::Agent
        };
        let title = if initiator == "you" {
            format!("You started {}.", template.name)
        } else {
            format!("{initiator} started {}.", template.name)
        };
        self.db.record_event(
            kind,
            Some(&template.id),
            &title,
            &format!(
                "{}, {:.1} credits/h.",
                gpu.friendly_label(),
                gpu.rate_cu_per_hour()
            ),
        )?;

        self.append_log(
            &template.id,
            format!("starting session {}", session.colab_session_name),
        );
        self.notify_ui();

        let state = Arc::clone(self);
        let tpl_clone = template.clone();
        let sess_clone = session.clone();
        tokio::spawn(async move {
            state
                .run_setup_pipeline(tpl_clone, sess_clone, no_restore, resolved_secrets)
                .await;
        });

        Ok(session)
    }

    async fn run_setup_pipeline(
        self: Arc<Self>,
        template: Template,
        mut session: SessionRecord,
        no_restore: bool,
        resolved_secrets: Vec<(String, String)>,
    ) {
        let secret_values: Vec<String> = resolved_secrets.iter().map(|(_, v)| v.clone()).collect();
        let has_secrets = !resolved_secrets.is_empty();
        // Phase 0: Allocation of the GPU chosen at start. No fallback.
        let p0_start = Utc::now();
        let gpu = session.gpu;
        self.append_log(
            &template.id,
            format!(
                "allocating {} ({})...",
                gpu.display_name(),
                gpu.friendly_label()
            ),
        );
        let endpoint = match self
            .colab
            .new_session(&session.colab_session_name, gpu, template.high_mem)
            .await
        {
            Ok(endpoint) => endpoint,
            Err(e) => {
                warn!(template = %template.id, gpu = %gpu.display_name(), "allocation failed: {e}");
                self.append_log(
                    &template.id,
                    format!("{} unavailable: {e}", gpu.display_name()),
                );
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
            &template.id,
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
            self.append_log(&template.id, "injecting template secrets");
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
                self.append_log(&template.id, "running install.sh");
                if let Err(e) = self
                    .run_script(
                        &template.id,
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
                self.append_log(&template.id, "no install.sh; skipping");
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
                self.append_log(&template.id, "running start.sh");
                if let Err(e) = self
                    .run_script(
                        &template.id,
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
                self.append_log(&template.id, "no start.sh; skipping");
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
        if let (Some(local_port), Some(vm_port)) =
            (template.contract.local_port, template.contract.vm_port)
        {
            if self.enable_tunnels {
                self.append_log(
                    &template.id,
                    format!("opening tunnel localhost:{local_port} -> VM :{vm_port}"),
                );
                let (auth_flags, env_vars) = self.colab.colab_cli_auth_env();
                match SshTunnel::start(
                    self.colab.colab_bin(),
                    &auth_flags,
                    &env_vars,
                    &session.colab_session_name,
                    vm_port,
                )
                .await
                {
                    Ok(tunnel) => {
                        let upstream = tunnel.upstream_addr();
                        self.tunnels
                            .lock()
                            .unwrap()
                            .insert(template.id.clone(), tunnel);
                        let state_cb = Arc::clone(&self);
                        let cb = Arc::new(move |tid: &str, note: &str| {
                            state_cb.record_bridge_activity(tid, note);
                        });
                        if let Err(e) = self
                            .bridges
                            .start_bridge(template.id.clone(), local_port, upstream, cb)
                            .await
                        {
                            self.fail_session(
                                &mut session,
                                &template,
                                format!("bridge error: {e}"),
                            )
                            .await;
                            return;
                        }
                    }
                    Err(e) => {
                        self.fail_session(&mut session, &template, format!("tunnel failed: {e}"))
                            .await;
                        return;
                    }
                }
            }

            if self.enable_tunnels
                && let Some(ref health_path) = template.contract.health
            {
                self.append_log(
                    &template.id,
                    format!("waiting for health check {health_path}"),
                );
                let mut healthy = false;
                for _ in 0..60 {
                    if check_http_health(local_port, health_path).await {
                        healthy = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                if !healthy {
                    self.fail_session(
                        &mut session,
                        &template,
                        format!("health check {health_path} did not pass in time"),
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
        let detail = template
            .contract
            .local_port
            .map(|p| format!("Open it at localhost:{p}."))
            .unwrap_or_else(|| format!("Took {}.", format_duration_secs(ready_secs)));
        let _ = self.db.record_event(
            EventKind::System,
            Some(&template.id),
            &format!("{} is ready.", template.name),
            &detail,
        );
        self.append_log(
            &template.id,
            format!("ready in {}", format_duration_secs(ready_secs)),
        );
        self.notify_ui();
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

        let lock = self.template_lock(&template.id);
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
            self.append_log(&template.id, "backup: no user folders exist yet; skipping");
            return Ok(None);
        };

        if size > USERDATA_MAX_BYTES {
            return Err(CmError::Colab(format!(
                "backup too large: {size} bytes (limit 200 MiB)"
            )));
        }

        let dir = self.paths.userdata_dir.join(&template.id);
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
            &template.id,
            format!("backup saved ({}, {actual_size} bytes)", trigger.as_str()),
        );
        self.notify_ui();
        Ok(Some(actual_size))
    }

    pub async fn manual_backup(&self, template_id: &str) -> Result<Option<u64>> {
        let template = self.get_template(template_id)?;
        let session = self
            .db
            .active_sessions()?
            .into_iter()
            .find(|s| s.template_id == template_id && s.state.is_running_or_ready())
            .ok_or_else(|| {
                CmError::Conflict(format!(
                    "template '{template_id}' has no active session in ready or idle state"
                ))
            })?;
        self.backup_user_folders(&template, &session, BackupTrigger::Manual)
            .await
    }

    pub async fn pull(
        &self,
        template_id: &str,
        remote_path: &str,
        local_path: &Path,
    ) -> Result<PullResult> {
        let _template = self.get_template(template_id)?;
        let remote = validate_pull_paths(remote_path, local_path)?;
        let session = self
            .db
            .active_sessions()?
            .into_iter()
            .find(|s| s.template_id == template_id && s.state.is_running_or_ready())
            .ok_or_else(|| {
                CmError::Conflict(format!(
                    "template '{template_id}' has no active session in ready or idle state"
                ))
            })?;

        let lock = self.template_lock(template_id);
        let _guard = lock.lock().await;

        self.record_bridge_activity(template_id, "pull");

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
                    template_id,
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
                    template_id,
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

        self.record_bridge_activity(template_id, "pull");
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
                warn!(template = %template.id, "periodic backup failed: {e}");
                self.append_log(&template.id, format!("periodic backup failed: {e}"));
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
        let latest = self
            .paths
            .userdata_dir
            .join(&template.id)
            .join("latest.tar.gz");
        if !latest.exists() {
            return Ok(());
        }
        if no_restore {
            self.append_log(&template.id, "restore skipped by request");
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

    async fn fail_session(&self, session: &mut SessionRecord, template: &Template, reason: String) {
        error!(template = %template.id, "session failed: {reason}");
        self.append_log(&template.id, format!("ERROR: {reason}"));
        let _ = self.colab.stop_session(&session.colab_session_name).await;
        self.bridges.stop_bridge(&template.id);
        let tunnel = { self.tunnels.lock().unwrap().remove(&template.id) };
        if let Some(t) = tunnel {
            t.stop().await;
        }
        let _ = self.db.release_session_leases(&session.id);

        session.state = SessionState::Failed;
        session.stopped_at = Some(Utc::now());
        session.error_message = Some(reason.clone());
        let _ = self.db.update_session(session);
        let _ = self.db.record_event(
            EventKind::Err,
            Some(&template.id),
            &format!("{} failed to start.", template.name),
            &reason,
        );
        self.notify_ui();
    }

    pub async fn stop_template(
        &self,
        template_id: &str,
        reason: &str,
        kind: EventKind,
    ) -> Result<SessionRecord> {
        let template = self.get_template(template_id)?;
        let mut session = self
            .db
            .active_sessions()?
            .into_iter()
            .find(|s| s.template_id == template_id)
            .ok_or_else(|| CmError::SessionNotActive(template_id.to_owned()))?;

        session.state = SessionState::Stopping;
        self.db.update_session(&session)?;
        self.append_log(&template.id, format!("stopping ({reason})"));
        self.notify_ui();

        if let Err(e) = self
            .backup_user_folders(&template, &session, BackupTrigger::Stop)
            .await
        {
            warn!(template = %template.id, "stop backup failed: {e}");
            self.append_log(&template.id, format!("backup failed: {e}"));
            let _ = self.db.record_event(
                EventKind::Err,
                Some(&template.id),
                "Backup failed",
                &e.to_string(),
            );
        }

        self.bridges.stop_bridge(&template.id);
        let tunnel = { self.tunnels.lock().unwrap().remove(&template.id) };
        if let Some(t) = tunnel {
            t.stop().await;
        }
        if let Err(e) = self.colab.stop_session(&session.colab_session_name).await {
            warn!(template = %template.id, "colab stop warning: {e}");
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
            EventKind::Auto => format!("{} turned itself off.", template.name),
            _ => format!("You turned off {}.", template.name),
        };
        let detail = format!(
            "{reason} ({:.1} credits in {}).",
            session.spent_cu,
            format_duration_secs(dur)
        );
        self.db
            .record_event(kind, Some(&template.id), &title, &detail)?;
        self.append_log(&template.id, "stopped");
        self.notify_ui();
        Ok(session)
    }

    pub fn extend_session(&self, template_id: &str, minutes: i64) -> Result<SessionRecord> {
        let template = self.get_template(template_id)?;
        let mut session = self
            .db
            .active_sessions()?
            .into_iter()
            .find(|s| s.template_id == template_id)
            .ok_or_else(|| CmError::SessionNotActive(template_id.to_owned()))?;
        let now = Utc::now();
        let base = session.extended_until.filter(|t| *t > now).unwrap_or(now);
        session.extended_until = Some(base + chrono::Duration::minutes(minutes));
        session.last_use_at = now;
        session.state = SessionState::Ready;
        self.db.update_session(&session)?;
        self.db.record_event(
            EventKind::You,
            Some(template_id),
            &format!("Kept {} on for {} more min.", template.name, minutes),
            "",
        )?;
        self.notify_ui();
        Ok(session)
    }

    pub fn acquire_lease(&self, template_id: &str, owner: String, ttl_secs: u64) -> Result<Lease> {
        let session = self
            .db
            .active_sessions()?
            .into_iter()
            .find(|s| s.template_id == template_id)
            .ok_or_else(|| CmError::SessionNotActive(template_id.to_owned()))?;
        let now = Utc::now();
        let lease = Lease {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session.id.clone(),
            template_id: template_id.to_owned(),
            owner: owner.clone(),
            acquired_at: now,
            expires_at: now + chrono::Duration::seconds(ttl_secs as i64),
        };
        self.db.acquire_lease(&lease)?;
        self.append_log(
            template_id,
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

    pub fn record_bridge_activity(&self, template_id: &str, note: &str) {
        if let Ok(active) = self.db.active_sessions()
            && let Some(mut session) = active.into_iter().find(|s| s.template_id == template_id)
        {
            session.last_use_at = Utc::now();
            if session.state == SessionState::Idle {
                session.state = SessionState::Ready;
            }
            let _ = self.db.update_session(&session);
        }
        if note != "traffic" {
            self.append_log(template_id, format!("bridge: {note}"));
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

        for mut sess in sessions {
            if sess.state == SessionState::Stopping {
                continue;
            }
            let delta_cu = accrue_cost(sess.gpu, elapsed_secs);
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
                let _ = self
                    .stop_template(&template.id, &reason, EventKind::Auto)
                    .await;
                continue;
            }

            if sess.state.is_running_or_ready() {
                let has_lease = leases.iter().any(|l| l.session_id == sess.id);
                let extended = sess.extended_until.is_some_and(|t| t > now);
                let idle_secs = (now - sess.last_use_at).num_seconds();
                let limit_secs = (template.idle_minutes as i64) * 60;

                if !has_lease && !extended && idle_secs >= limit_secs {
                    let reason = format!("Nobody used it for {} minutes", template.idle_minutes);
                    let _ = self
                        .stop_template(&template.id, &reason, EventKind::Auto)
                        .await;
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
                    last_err = Some(e.to_string());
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
            self.bridges.stop_bridge(&sess.template_id);
            let tunnel = { self.tunnels.lock().unwrap().remove(&sess.template_id) };
            if let Some(t) = tunnel {
                t.stop().await;
            }
            let _ = self.db.release_session_leases(&sess.id);
            self.failed_keepalives.lock().unwrap().remove(&sess.id);

            let now = Utc::now();
            sess.state = SessionState::Lost;
            sess.stopped_at = Some(now);
            sess.stop_reason = Some("Ended remotely on Colab".to_owned());
            let _ = self.db.update_session(&sess);

            let template = self.get_template(&sess.template_id).ok();
            let display_name = template
                .as_ref()
                .map(|t| t.name.as_str())
                .unwrap_or(&sess.template_id);
            let _ = self.db.record_event(
                EventKind::Err,
                Some(&sess.template_id),
                &format!("{display_name} was ended by Colab"),
                "Session was no longer listed on Colab.",
            );
            self.append_log(&sess.template_id, "session lost: ended by Colab");
            self.notify_ui();

            if let Some(tpl) = template
                && tpl.on_lost == OnLost::Recreate
            {
                let since = now - chrono::Duration::minutes(60);
                let recent_losses = self
                    .db
                    .count_recent_lost_sessions(&tpl.id, since)
                    .unwrap_or(0);
                if recent_losses >= 2 {
                    let _ = self.db.record_event(
                        EventKind::Err,
                        Some(&tpl.id),
                        &format!("{} was lost twice within an hour; not recreating", tpl.name),
                        "Automatic recovery paused to avoid repeated loss.",
                    );
                    self.notify_ui();
                } else if let Err(e) = self
                    .start_template(&tpl.id, "recovery", Some(sess.gpu), None, 3600, false)
                    .await
                {
                    let _ = self.db.record_event(
                        EventKind::Err,
                        Some(&tpl.id),
                        &format!("{} recovery start failed", tpl.name),
                        &e.to_string(),
                    );
                    self.notify_ui();
                }
            }
        }
    }
}

pub fn spawn_background_loops(state: Arc<ManagerState>) {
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
