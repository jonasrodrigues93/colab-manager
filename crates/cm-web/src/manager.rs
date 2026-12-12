use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use cm_bridge::{BridgeManager, SshTunnel, check_http_health};
use cm_colab::{AuthMode, AuthStatus, ColabClient, PendingOAuthLogin};
use cm_core::budget::{
    accrue_cost, check_start_allowed, forecast_hours, format_duration_secs, session_budget_exceeded,
};
use cm_core::profiles::{
    delete_profile, load_all_profiles, load_profile, save_profile, validate_profile_id,
};
use cm_core::{
    AppPaths, CmError, Database, EventKind, GpuTier, HistorySnapshot, Lease, Profile, ProfileView,
    Result, SessionRecord, SessionState, SetupPhase, SpendingLimits, StatusSnapshot,
    WatchdogStatus,
};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

const WATCHDOG_TIMEOUT_SECS: u64 = 300;
const WATCHDOG_CHECK_SECS: u64 = 15;
const KEEPALIVE_INTERVAL_SECS: u64 = 60;
const USAGE_SAMPLE_INTERVAL_SECS: u64 = 180;
const SUPERVISOR_TICK_SECS: u64 = 5;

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
    watchdog: Mutex<WatchdogStatus>,
    auth_status: Mutex<AuthStatus>,
    pending_login: Mutex<Option<PendingOAuthLogin>>,
    last_usage_error: Mutex<Option<String>>,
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

    pub fn append_log(&self, profile_id: &str, line: impl Into<String>) {
        let entry = format!("{}  {}", Utc::now().format("%H:%M:%S"), line.into());
        let mut logs = self.logs.lock().unwrap();
        let chan = logs.entry(profile_id.to_owned()).or_default();
        if chan.lines.len() >= 250 {
            chan.lines.remove(0);
        }
        chan.lines.push(entry.clone());
        let _ = chan.tx.send(entry);
        drop(logs);
        self.notify_ui();
    }

    pub fn recent_logs(&self, profile_id: &str, tail: usize) -> Vec<String> {
        let logs = self.logs.lock().unwrap();
        let Some(chan) = logs.get(profile_id) else {
            return Vec::new();
        };
        let start = chan.lines.len().saturating_sub(tail);
        chan.lines[start..].to_vec()
    }

    pub fn subscribe_logs(&self, profile_id: &str) -> (Vec<String>, broadcast::Receiver<String>) {
        let mut logs = self.logs.lock().unwrap();
        let chan = logs.entry(profile_id.to_owned()).or_default();
        (chan.lines.clone(), chan.tx.subscribe())
    }

    pub fn list_profiles(&self) -> Result<Vec<Profile>> {
        load_all_profiles(&self.paths.profiles_dir)
    }

    pub fn get_profile(&self, id: &str) -> Result<Profile> {
        load_profile(&self.paths.profiles_dir, id)
    }

    pub fn upsert_profile(&self, profile: Profile) -> Result<Profile> {
        save_profile(&self.paths.profiles_dir, &profile)?;
        self.notify_ui();
        Ok(profile)
    }

    pub fn remove_profile(&self, id: &str) -> Result<()> {
        let active = self.db.active_sessions()?;
        if active.iter().any(|s| s.profile_id == id) {
            return Err(CmError::SessionAlreadyActive(id.to_owned()));
        }
        delete_profile(&self.paths.profiles_dir, id)?;
        self.notify_ui();
        Ok(())
    }

    pub fn save_setup_script(&self, profile_id: &str, content: &str) -> Result<std::path::PathBuf> {
        let profile = self.get_profile(profile_id)?;
        let script_path = if std::path::Path::new(&profile.setup).is_absolute() {
            std::path::PathBuf::from(&profile.setup)
        } else {
            self.paths.config_dir.join(&profile.setup)
        };
        if let Some(parent) = script_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&script_path, content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755));
        }
        self.notify_ui();
        Ok(script_path)
    }

    pub fn read_setup_script(&self, profile_id: &str) -> Result<Option<String>> {
        let profile = self.get_profile(profile_id)?;
        let script_path = if std::path::Path::new(&profile.setup).is_absolute() {
            std::path::PathBuf::from(&profile.setup)
        } else {
            self.paths.config_dir.join(&profile.setup)
        };
        if !script_path.exists() {
            return Ok(None);
        }
        Ok(Some(std::fs::read_to_string(script_path)?))
    }

    pub fn set_limits(&self, limits: SpendingLimits) -> Result<SpendingLimits> {
        if limits.min_balance_cu < 0.0 || limits.daily_limit_cu <= 0.0 {
            return Err(CmError::Validation(
                "min_balance_cu must be >= 0 and daily_limit_cu must be > 0".to_owned(),
            ));
        }
        self.db.set_spending_limits(limits)?;
        self.notify_ui();
        Ok(limits)
    }

    pub fn snapshot(&self) -> Result<StatusSnapshot> {
        let now = Utc::now();
        let profiles = self.list_profiles()?;
        let active_sessions = self.db.active_sessions()?;
        let leases = self.db.active_leases()?;
        let limits = self.db.spending_limits()?;
        let latest_usage = self.db.latest_usage_sample()?;
        let today_spent_cu = self.db.spend_today_cu()?;
        let month_spent_cu = self.db.spend_month_cu()?;

        let mut live_rate_cu_h = 0.0;
        let mut profile_views = Vec::with_capacity(profiles.len());

        for p in profiles {
            let active_session = active_sessions
                .iter()
                .find(|s| s.profile_id == p.id)
                .cloned();
            if let Some(ref sess) = active_session
                && sess.state != SessionState::Stopping
            {
                live_rate_cu_h += sess.gpu.rate_cu_per_hour();
            }

            let prof_leases: Vec<Lease> = leases
                .iter()
                .filter(|l| l.profile_id == p.id)
                .cloned()
                .collect();

            let last_used_label = match self.db.last_finished_session(&p.id)? {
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

            let typical_phases_secs = self.db.typical_phases_for_profile(&p)?;
            let recent_logs = self.recent_logs(&p.id, 12);

            profile_views.push(ProfileView {
                profile: p,
                active_session,
                leases: prof_leases,
                last_used_label,
                recent_logs,
                typical_phases_secs,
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
            forecast_hours,
            limits,
            watchdog,
            profiles: profile_views,
        })
    }

    pub fn history_snapshot(&self) -> Result<HistorySnapshot> {
        let profiles = self.list_profiles()?;
        let month_spent_cu = self.db.spend_month_cu()?;
        let daily_by_profile = self.db.daily_spend_last_30_days()?;
        let profile_summaries = self.db.month_spend_by_profile(&profiles)?;
        let usage_samples = self.db.recent_usage_samples(30)?;
        let events = self.db.recent_events(60)?;
        let limits = self.db.spending_limits()?;

        Ok(HistorySnapshot {
            month_spent_cu,
            daily_by_profile,
            profile_summaries,
            usage_samples,
            events,
            limits,
        })
    }

    /// Start a profile session asynchronously and begin setup phases.
    pub async fn start_profile(
        self: &Arc<Self>,
        profile_id: &str,
        initiator: &str,
        lease_owner: Option<String>,
        lease_ttl_secs: u64,
    ) -> Result<SessionRecord> {
        validate_profile_id(profile_id)?;
        let profile = self.get_profile(profile_id)?;

        if self
            .db
            .active_sessions()?
            .iter()
            .any(|s| s.profile_id == profile_id)
        {
            return Err(CmError::SessionAlreadyActive(profile_id.to_owned()));
        }

        let limits = self.db.spending_limits()?;
        let today_spent = self.db.spend_today_cu()?;
        let balance = self.db.latest_usage_sample()?.map(|u| u.balance_cu);
        check_start_allowed(balance, today_spent, limits)?;

        let now = Utc::now();
        let session_id = uuid::Uuid::new_v4().to_string();
        let colab_session_name = format!("cm-{profile_id}");
        let gpu = profile.primary_gpu();

        let session = SessionRecord {
            id: session_id.clone(),
            profile_id: profile.id.clone(),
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
                profile_id: profile.id.clone(),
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
            format!("You started {}.", profile.name)
        } else {
            format!("{initiator} started {}.", profile.name)
        };
        self.db.record_event(
            kind,
            Some(&profile.id),
            &title,
            &format!(
                "{}, {:.1} credits/h.",
                gpu.friendly_label(),
                gpu.rate_cu_per_hour()
            ),
        )?;

        self.append_log(
            &profile.id,
            format!("starting session {}", session.colab_session_name),
        );
        self.notify_ui();

        let state = Arc::clone(self);
        let prof_clone = profile.clone();
        let sess_clone = session.clone();
        tokio::spawn(async move {
            state.run_setup_pipeline(prof_clone, sess_clone).await;
        });

        Ok(session)
    }

    async fn run_setup_pipeline(self: Arc<Self>, profile: Profile, mut session: SessionRecord) {
        // Phase 0: Allocation with GPU fallback list
        let p0_start = Utc::now();
        let mut allocated: Option<(GpuTier, String)> = None;
        let mut last_err = String::new();

        for (idx, gpu) in profile.gpu.iter().copied().enumerate() {
            self.append_log(
                &profile.id,
                format!(
                    "allocating {} ({})...",
                    gpu.display_name(),
                    gpu.friendly_label()
                ),
            );
            match self
                .colab
                .new_session(&session.colab_session_name, gpu, profile.high_mem)
                .await
            {
                Ok(endpoint) => {
                    if idx > 0 {
                        let _ = self.db.record_event(
                            EventKind::Err,
                            Some(&profile.id),
                            &format!(
                                "No {} was free for {}.",
                                profile.gpu[0].friendly_label().to_lowercase(),
                                profile.name
                            ),
                            &format!(
                                "{} ({}) was used instead.",
                                gpu.friendly_label(),
                                gpu.display_name()
                            ),
                        );
                    }
                    allocated = Some((gpu, endpoint));
                    break;
                }
                Err(e) => {
                    warn!(profile = %profile.id, gpu = %gpu.display_name(), "allocation failed: {e}");
                    self.append_log(
                        &profile.id,
                        format!("{} unavailable: {e}", gpu.display_name()),
                    );
                    last_err = e.to_string();
                }
            }
        }

        let Some((chosen_gpu, endpoint)) = allocated else {
            self.fail_session(
                &mut session,
                &profile,
                format!("allocation failed: {last_err}"),
            )
            .await;
            return;
        };

        let p0_secs = (Utc::now() - p0_start).num_seconds().max(1) as u64;
        let _ =
            self.db
                .record_setup_phase(&session.id, &profile.id, SetupPhase::Allocation, p0_secs);

        session.gpu = chosen_gpu;
        session.endpoint = Some(endpoint.clone());
        session.state = SessionState::Setup;
        session.current_phase = Some(SetupPhase::SetupScript);
        session.phase_started_at = Some(Utc::now());
        let _ = self.db.update_session(&session);
        self.notify_ui();

        // Phase 1: Watchdog bootstrap + setup script
        let p1_start = Utc::now();
        self.append_log(
            &profile.id,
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
                &profile,
                format!("watchdog bootstrap failed: {e}"),
            )
            .await;
            return;
        }

        let script_path = if std::path::Path::new(&profile.setup).is_absolute() {
            std::path::PathBuf::from(&profile.setup)
        } else {
            self.paths.config_dir.join(&profile.setup)
        };
        if script_path.exists() {
            self.append_log(
                &profile.id,
                format!("running setup script {}", profile.setup),
            );
            match std::fs::read_to_string(&script_path) {
                Ok(script) => {
                    if let Err(e) = self
                        .colab
                        .exec_bash(&session.colab_session_name, &script)
                        .await
                    {
                        self.fail_session(
                            &mut session,
                            &profile,
                            format!("setup script failed: {e}"),
                        )
                        .await;
                        return;
                    }
                }
                Err(e) => {
                    self.fail_session(
                        &mut session,
                        &profile,
                        format!("failed reading setup script: {e}"),
                    )
                    .await;
                    return;
                }
            }
        } else {
            self.append_log(
                &profile.id,
                format!(
                    "setup script {} not found locally; skipping",
                    script_path.display()
                ),
            );
        }

        let p1_secs = (Utc::now() - p1_start).num_seconds().max(1) as u64;
        let _ =
            self.db
                .record_setup_phase(&session.id, &profile.id, SetupPhase::SetupScript, p1_secs);

        // Phase 2: Model download / warm step (when typical > 0)
        session.current_phase = Some(SetupPhase::ModelDownload);
        session.phase_started_at = Some(Utc::now());
        let _ = self.db.update_session(&session);
        self.notify_ui();

        let p2_start = Utc::now();
        let p2_secs = (Utc::now() - p2_start).num_seconds().max(1) as u64;
        if profile.typical_phases_secs[2] > 0 {
            let _ = self.db.record_setup_phase(
                &session.id,
                &profile.id,
                SetupPhase::ModelDownload,
                p2_secs,
            );
        }

        // Phase 3: Tunnel + Bridge + Health Check
        session.current_phase = Some(SetupPhase::HealthCheck);
        session.phase_started_at = Some(Utc::now());
        let _ = self.db.update_session(&session);
        self.notify_ui();

        let p3_start = Utc::now();
        if let (Some(local_port), Some(vm_port)) =
            (profile.contract.local_port, profile.contract.vm_port)
        {
            if self.enable_tunnels {
                self.append_log(
                    &profile.id,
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
                            .insert(profile.id.clone(), tunnel);
                        let state_cb = Arc::clone(&self);
                        let cb = Arc::new(move |pid: &str, note: &str| {
                            state_cb.record_bridge_activity(pid, note);
                        });
                        if let Err(e) = self
                            .bridges
                            .start_bridge(profile.id.clone(), local_port, upstream, cb)
                            .await
                        {
                            self.fail_session(&mut session, &profile, format!("bridge error: {e}"))
                                .await;
                            return;
                        }
                    }
                    Err(e) => {
                        self.fail_session(&mut session, &profile, format!("tunnel failed: {e}"))
                            .await;
                        return;
                    }
                }
            }

            if self.enable_tunnels
                && let Some(ref health_path) = profile.contract.health
            {
                self.append_log(
                    &profile.id,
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
                        &profile,
                        format!("health check {health_path} did not pass in time"),
                    )
                    .await;
                    return;
                }
            }
        }

        if let Some(ref on_ready) = profile.on_ready {
            self.append_log(&profile.id, format!("running on_ready hook: {on_ready}"));
            let _ = self
                .colab
                .exec_bash(&session.colab_session_name, on_ready)
                .await;
        }

        let p3_secs = (Utc::now() - p3_start).num_seconds().max(1) as u64;
        let _ =
            self.db
                .record_setup_phase(&session.id, &profile.id, SetupPhase::HealthCheck, p3_secs);

        let now = Utc::now();
        session.state = SessionState::Ready;
        session.current_phase = None;
        session.phase_started_at = None;
        session.ready_at = Some(now);
        session.last_use_at = now;
        let _ = self.db.update_session(&session);

        let ready_secs = (now - session.started_at).num_seconds();
        let detail = profile
            .contract
            .local_port
            .map(|p| format!("Open it at localhost:{p}."))
            .unwrap_or_else(|| format!("Took {}.", format_duration_secs(ready_secs)));
        let _ = self.db.record_event(
            EventKind::System,
            Some(&profile.id),
            &format!("{} is ready.", profile.name),
            &detail,
        );
        self.append_log(
            &profile.id,
            format!("ready in {}", format_duration_secs(ready_secs)),
        );
        self.notify_ui();
    }

    async fn fail_session(&self, session: &mut SessionRecord, profile: &Profile, reason: String) {
        error!(profile = %profile.id, "session failed: {reason}");
        self.append_log(&profile.id, format!("ERROR: {reason}"));
        let _ = self.colab.stop_session(&session.colab_session_name).await;
        self.bridges.stop_bridge(&profile.id);
        let tunnel = { self.tunnels.lock().unwrap().remove(&profile.id) };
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
            Some(&profile.id),
            &format!("{} failed to start.", profile.name),
            &reason,
        );
        self.notify_ui();
    }

    pub async fn stop_profile(
        &self,
        profile_id: &str,
        reason: &str,
        kind: EventKind,
    ) -> Result<SessionRecord> {
        let profile = self.get_profile(profile_id)?;
        let mut session = self
            .db
            .active_sessions()?
            .into_iter()
            .find(|s| s.profile_id == profile_id)
            .ok_or_else(|| CmError::SessionNotActive(profile_id.to_owned()))?;

        session.state = SessionState::Stopping;
        self.db.update_session(&session)?;
        self.append_log(&profile.id, format!("stopping ({reason})"));
        self.notify_ui();

        if let Some(ref pre_stop) = profile.pre_stop {
            self.append_log(&profile.id, "running pre_stop hook");
            let _ = self
                .colab
                .exec_bash(&session.colab_session_name, pre_stop)
                .await;
        }

        self.bridges.stop_bridge(&profile.id);
        let tunnel = { self.tunnels.lock().unwrap().remove(&profile.id) };
        if let Some(t) = tunnel {
            t.stop().await;
        }
        if let Err(e) = self.colab.stop_session(&session.colab_session_name).await {
            warn!(profile = %profile.id, "colab stop warning: {e}");
        }
        self.db.release_session_leases(&session.id)?;

        let now = Utc::now();
        session.state = SessionState::Stopped;
        session.stopped_at = Some(now);
        session.stop_reason = Some(reason.to_owned());
        self.db.update_session(&session)?;

        let dur = (now - session.started_at).num_seconds();
        let title = match kind {
            EventKind::Auto => format!("{} turned itself off.", profile.name),
            _ => format!("You turned off {}.", profile.name),
        };
        let detail = format!(
            "{reason} ({:.1} credits in {}).",
            session.spent_cu,
            format_duration_secs(dur)
        );
        self.db
            .record_event(kind, Some(&profile.id), &title, &detail)?;
        self.append_log(&profile.id, "stopped");
        self.notify_ui();
        Ok(session)
    }

    pub fn extend_session(&self, profile_id: &str, minutes: i64) -> Result<SessionRecord> {
        let profile = self.get_profile(profile_id)?;
        let mut session = self
            .db
            .active_sessions()?
            .into_iter()
            .find(|s| s.profile_id == profile_id)
            .ok_or_else(|| CmError::SessionNotActive(profile_id.to_owned()))?;
        let now = Utc::now();
        let base = session.extended_until.filter(|t| *t > now).unwrap_or(now);
        session.extended_until = Some(base + chrono::Duration::minutes(minutes));
        session.last_use_at = now;
        session.state = SessionState::Ready;
        self.db.update_session(&session)?;
        self.db.record_event(
            EventKind::You,
            Some(profile_id),
            &format!("Kept {} on for {} more min.", profile.name, minutes),
            "",
        )?;
        self.notify_ui();
        Ok(session)
    }

    pub fn acquire_lease(&self, profile_id: &str, owner: String, ttl_secs: u64) -> Result<Lease> {
        let session = self
            .db
            .active_sessions()?
            .into_iter()
            .find(|s| s.profile_id == profile_id)
            .ok_or_else(|| CmError::SessionNotActive(profile_id.to_owned()))?;
        let now = Utc::now();
        let lease = Lease {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session.id.clone(),
            profile_id: profile_id.to_owned(),
            owner: owner.clone(),
            acquired_at: now,
            expires_at: now + chrono::Duration::seconds(ttl_secs as i64),
        };
        self.db.acquire_lease(&lease)?;
        self.append_log(
            profile_id,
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

    pub fn record_bridge_activity(&self, profile_id: &str, note: &str) {
        if let Ok(active) = self.db.active_sessions()
            && let Some(mut session) = active.into_iter().find(|s| s.profile_id == profile_id)
        {
            session.last_use_at = Utc::now();
            if session.state == SessionState::Idle {
                session.state = SessionState::Ready;
            }
            let _ = self.db.update_session(&session);
        }
        if note != "traffic" {
            self.append_log(profile_id, format!("bridge: {note}"));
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

        for mut sess in sessions {
            if sess.state == SessionState::Stopping {
                continue;
            }
            let delta_cu = accrue_cost(sess.gpu, elapsed_secs);
            sess.spent_cu += delta_cu;
            today_spent += delta_cu;
            let _ = self.db.update_session(&sess);

            let Ok(profile) = self.get_profile(&sess.profile_id) else {
                continue;
            };

            if let Some(reason) = session_budget_exceeded(&sess, &profile, today_spent, limits) {
                let _ = self
                    .stop_profile(&profile.id, &reason, EventKind::Auto)
                    .await;
                continue;
            }

            if sess.state.is_running_or_ready() {
                let has_lease = leases.iter().any(|l| l.session_id == sess.id);
                let extended = sess.extended_until.is_some_and(|t| t > now);
                let idle_secs = (now - sess.last_use_at).num_seconds();
                let limit_secs = (profile.idle_minutes as i64) * 60;

                if !has_lease && !extended && idle_secs >= limit_secs {
                    let reason = format!("Nobody used it for {} minutes", profile.idle_minutes);
                    let _ = self
                        .stop_profile(&profile.id, &reason, EventKind::Auto)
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
                Ok(()) => {}
                Err(e) => {
                    all_ok = false;
                    last_err = Some(e.to_string());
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

    pub async fn reconcile_sessions(&self) {
        let Ok(remote) = self.colab.list_sessions().await else {
            return;
        };
        let Ok(active) = self.db.active_sessions() else {
            return;
        };
        for mut sess in active {
            if sess.state == SessionState::Creating {
                continue;
            }
            let still_exists = remote.iter().any(|r| {
                r.name == sess.colab_session_name
                    || sess.endpoint.as_deref() == Some(r.endpoint.as_str())
            });
            if !still_exists {
                warn!(session = %sess.colab_session_name, "session vanished on Colab backend");
                self.bridges.stop_bridge(&sess.profile_id);
                let tunnel = { self.tunnels.lock().unwrap().remove(&sess.profile_id) };
                if let Some(t) = tunnel {
                    t.stop().await;
                }
                let _ = self.db.release_session_leases(&sess.id);
                sess.state = SessionState::Stopped;
                sess.stopped_at = Some(Utc::now());
                sess.stop_reason = Some("Ended remotely on Colab".to_owned());
                let _ = self.db.update_session(&sess);
                let _ = self.db.record_event(
                    EventKind::Auto,
                    Some(&sess.profile_id),
                    &format!("{} ended on Colab.", sess.profile_id),
                    "Session was no longer listed by `colab sessions`.",
                );
                self.notify_ui();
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
}
