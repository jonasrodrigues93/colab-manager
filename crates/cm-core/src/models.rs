use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Hardware tier supported by Colab CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuTier {
    T4,
    L4,
    G4,
    A100,
    H100,
    Cpu,
}

impl GpuTier {
    pub const ALL: [GpuTier; 6] = [
        GpuTier::T4,
        GpuTier::L4,
        GpuTier::G4,
        GpuTier::A100,
        GpuTier::H100,
        GpuTier::Cpu,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            GpuTier::T4 => "t4",
            GpuTier::L4 => "l4",
            GpuTier::G4 => "g4",
            GpuTier::A100 => "a100",
            GpuTier::H100 => "h100",
            GpuTier::Cpu => "cpu",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            GpuTier::T4 => "T4",
            GpuTier::L4 => "L4",
            GpuTier::G4 => "G4",
            GpuTier::A100 => "A100",
            GpuTier::H100 => "H100",
            GpuTier::Cpu => "CPU",
        }
    }

    pub fn friendly_label(self) -> &'static str {
        match self {
            GpuTier::T4 => "Basic GPU",
            GpuTier::L4 => "Good GPU",
            GpuTier::G4 => "Mid GPU",
            GpuTier::A100 => "Strong GPU",
            GpuTier::H100 => "Strongest GPU",
            GpuTier::Cpu => "No GPU",
        }
    }

    /// Estimated Colab compute units per hour.
    pub fn rate_cu_per_hour(self) -> f64 {
        match self {
            GpuTier::T4 => 1.8,
            GpuTier::L4 => 4.8,
            GpuTier::G4 => 4.8,
            GpuTier::A100 => 11.8,
            GpuTier::H100 => 18.0,
            GpuTier::Cpu => 0.08,
        }
    }

    /// Flag value passed to `colab new --gpu ...`, or `None` for CPU.
    pub fn colab_gpu_flag(self) -> Option<&'static str> {
        match self {
            GpuTier::T4 => Some("T4"),
            GpuTier::L4 => Some("L4"),
            GpuTier::G4 => Some("G4"),
            GpuTier::A100 => Some("A100"),
            GpuTier::H100 => Some("H100"),
            GpuTier::Cpu => None,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "t4" => Some(Self::T4),
            "l4" => Some(Self::L4),
            "g4" => Some(Self::G4),
            "a100" => Some(Self::A100),
            "h100" => Some(Self::H100),
            "cpu" | "none" => Some(Self::Cpu),
            _ => None,
        }
    }
}

/// Service protocol exposed over the local bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceKind {
    Comfyui,
    Openai,
    Shell,
}

impl ServiceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Comfyui => "comfyui",
            Self::Openai => "openai",
            Self::Shell => "shell",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "comfyui" => Some(Self::Comfyui),
            "openai" | "llama" | "llamacpp" => Some(Self::Openai),
            "shell" | "terminal" => Some(Self::Shell),
            _ => None,
        }
    }
}

/// Communication contract between local clients and the remote Colab VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceContract {
    pub service: ServiceKind,
    pub local_port: Option<u16>,
    pub vm_port: Option<u16>,
    pub health: Option<String>,
}

/// Action to take when Colab terminates a session externally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnLost {
    #[default]
    Notify,
    Recreate,
}

impl OnLost {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Notify => "notify",
            Self::Recreate => "recreate",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "notify" => Some(Self::Notify),
            "recreate" => Some(Self::Recreate),
            _ => None,
        }
    }
}

/// Declarative machine recipe stored in `~/.config/colab-manager/templates/<id>/template.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Template {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default = "default_icon")]
    pub icon: String,
    #[serde(default = "default_tint")]
    pub tint: String,
    pub hardware: Vec<GpuTier>,
    #[serde(default)]
    pub high_mem: bool,
    #[serde(default)]
    pub user_folders: Vec<String>,
    #[serde(default)]
    pub secrets: Vec<String>,
    pub contract: ServiceContract,
    pub idle_minutes: u32,
    pub budget_per_session: f64,
    #[serde(default = "default_install_timeout")]
    pub install_timeout_secs: u64,
    #[serde(default)]
    pub on_lost: OnLost,
    #[serde(default = "default_typical_phases")]
    pub typical_phases_secs: [u64; 4],
}

fn default_icon() -> String {
    "term".to_owned()
}

fn default_tint() -> String {
    "sage".to_owned()
}

fn default_install_timeout() -> u64 {
    1800
}

fn default_typical_phases() -> [u64; 4] {
    [10, 60, 0, 10]
}

impl Template {
    pub fn primary_hardware(&self) -> GpuTier {
        self.hardware.first().copied().unwrap_or(GpuTier::Cpu)
    }

    pub fn typical_ready_minutes(&self) -> u64 {
        let total: u64 = self.typical_phases_secs.iter().sum();
        (total.saturating_add(30) / 60).max(1)
    }

    pub fn endpoint_url(&self) -> Option<String> {
        self.contract
            .local_port
            .map(|p| format!("http://127.0.0.1:{p}"))
    }
}

/// Lifecycle state of a VM session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    Creating,
    Setup,
    Ready,
    Idle,
    Stopping,
    Stopped,
    Failed,
    Lost,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Creating => "creating",
            Self::Setup => "setup",
            Self::Ready => "ready",
            Self::Idle => "idle",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Lost => "lost",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Creating | Self::Setup | Self::Ready | Self::Idle | Self::Stopping
        )
    }

    pub fn is_running_or_ready(self) -> bool {
        matches!(self, Self::Ready | Self::Idle)
    }

    pub fn is_preparing(self) -> bool {
        matches!(self, Self::Creating | Self::Setup)
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "creating" => Self::Creating,
            "setup" => Self::Setup,
            "ready" => Self::Ready,
            "idle" => Self::Idle,
            "stopping" => Self::Stopping,
            "failed" => Self::Failed,
            "lost" => Self::Lost,
            _ => Self::Stopped,
        }
    }
}

/// Four setup phases tracked for ETA prediction and UI display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupPhase {
    Allocation = 0,
    Install = 1,
    Restore = 2,
    HealthCheck = 3,
}

impl SetupPhase {
    pub const ALL: [SetupPhase; 4] = [
        Self::Allocation,
        Self::Install,
        Self::Restore,
        Self::HealthCheck,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allocation => "allocation",
            Self::Install => "install",
            Self::Restore => "restore",
            Self::HealthCheck => "health_check",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Allocation => "Finding a machine",
            Self::Install => "Installing",
            Self::Restore => "Restoring your files",
            Self::HealthCheck => "Starting the service",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "allocation" => Some(Self::Allocation),
            "install" | "setup_script" => Some(Self::Install),
            "restore" | "model_download" => Some(Self::Restore),
            "health_check" => Some(Self::HealthCheck),
            _ => None,
        }
    }
}

/// Validate a pod ID slug (`^[a-z0-9][a-z0-9-]{0,39}$`).
pub fn validate_pod_id(id: &str) -> crate::Result<()> {
    let valid = !id.is_empty()
        && id.len() <= 40
        && id
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !valid {
        return Err(crate::CmError::InvalidPodId(id.to_owned()));
    }
    Ok(())
}

/// Persistent pod instance deployed from a [`Template`].
///
/// While off, no Colab VM exists and no credits are spent, but the pod's
/// local backup folder, preferred GPU, and allocated local port persist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodRecord {
    pub id: String,
    pub template_id: String,
    pub preferred_gpu: GpuTier,
    pub local_port: Option<u16>,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub total_spent_cu: f64,
}

/// Persistent session record stored in SQLite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    #[serde(default)]
    pub pod_id: String,
    pub template_id: String,
    pub colab_session_name: String,
    pub endpoint: Option<String>,
    pub gpu: GpuTier,
    pub state: SessionState,
    pub current_phase: Option<SetupPhase>,
    pub phase_started_at: Option<DateTime<Utc>>,
    pub started_at: DateTime<Utc>,
    pub ready_at: Option<DateTime<Utc>>,
    pub stopped_at: Option<DateTime<Utc>>,
    pub last_use_at: DateTime<Utc>,
    pub extended_until: Option<DateTime<Utc>>,
    pub spent_cu: f64,
    pub stop_reason: Option<String>,
    pub error_message: Option<String>,
    pub initiator: String,
}

/// Agent/client lease preventing idle auto-shutdown while work is in progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    pub session_id: String,
    #[serde(default)]
    pub pod_id: String,
    pub template_id: String,
    pub owner: String,
    pub acquired_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Sample from `colab usage`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSample {
    pub id: i64,
    pub sampled_at: DateTime<Utc>,
    pub balance_cu: f64,
    pub burn_rate_cu_h: f64,
    pub assignments_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventKind {
    You,
    Agent,
    System,
    Auto,
    Err,
}

impl EventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::You => "you",
            Self::Agent => "agent",
            Self::System => "system",
            Self::Auto => "auto",
            Self::Err => "err",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "you" => Self::You,
            "agent" => Self::Agent,
            "auto" => Self::Auto,
            "err" => Self::Err,
            _ => Self::System,
        }
    }
}

/// Audit/activity timeline entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRecord {
    pub id: i64,
    pub ts: DateTime<Utc>,
    pub kind: EventKind,
    pub template_id: Option<String>,
    pub title: String,
    pub detail: String,
}

/// Global credit protection limits.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SpendingLimits {
    pub min_balance_cu: f64,
    pub daily_limit_cu: f64,
    #[serde(default)]
    pub monthly_limit_cu: Option<f64>,
    #[serde(default = "default_month_start_day")]
    pub month_start_day: u8,
}

fn default_month_start_day() -> u8 {
    1
}

impl Default for SpendingLimits {
    fn default() -> Self {
        Self {
            min_balance_cu: 20.0,
            daily_limit_cu: 15.0,
            monthly_limit_cu: None,
            month_start_day: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyTemplateSpend {
    pub day: String,
    pub template_id: String,
    pub spent_cu: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateSpendSummary {
    pub template_id: String,
    pub template_name: String,
    pub tint: String,
    pub sessions_count: u64,
    pub spent_cu: f64,
    pub rate_cu_h: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchdogStatus {
    pub connected: bool,
    pub last_heartbeat_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodView {
    pub pod: PodRecord,
    pub template: Template,
    pub active_session: Option<SessionRecord>,
    pub leases: Vec<Lease>,
    pub last_used_label: Option<String>,
    pub recent_logs: Vec<String>,
    pub typical_phases_secs: [u64; 4],
    #[serde(default)]
    pub last_backup_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_backup_bytes: Option<u64>,
    #[serde(default)]
    pub last_outcome: Option<SessionState>,
    #[serde(default)]
    pub last_stop_reason: Option<String>,
}

impl PodView {
    pub fn endpoint_url(&self) -> Option<String> {
        self.pod
            .local_port
            .or(self.template.contract.local_port)
            .map(|p| format!("http://127.0.0.1:{p}"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateView {
    pub template: Template,
    pub active_session: Option<SessionRecord>,
    pub leases: Vec<Lease>,
    pub last_used_label: Option<String>,
    pub recent_logs: Vec<String>,
    pub typical_phases_secs: [u64; 4],
    #[serde(default)]
    pub last_backup_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_backup_bytes: Option<u64>,
    #[serde(default)]
    pub last_outcome: Option<SessionState>,
    #[serde(default)]
    pub last_stop_reason: Option<String>,
    #[serde(default)]
    pub pod_count: usize,
    #[serde(default)]
    pub running_pod_count: usize,
}

/// Unified daemon state returned by `/api/v1/status` and consumed by UI + CLI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub now: DateTime<Utc>,
    pub auth_authenticated: bool,
    pub auth_email: Option<String>,
    pub balance_cu: Option<f64>,
    pub colab_rate_cu_h: Option<f64>,
    pub usage_error: Option<String>,
    pub live_rate_cu_h: f64,
    pub today_spent_cu: f64,
    pub month_spent_cu: f64,
    #[serde(default)]
    pub monthly_limit_cu: Option<f64>,
    pub forecast_hours: Option<f64>,
    /// GPUs this Colab account can allocate, as last reported by Colab.
    /// `None` when unknown. CPU is always allowed and never listed.
    #[serde(default)]
    pub eligible_gpus: Option<Vec<GpuTier>>,
    pub limits: SpendingLimits,
    pub watchdog: WatchdogStatus,
    #[serde(default)]
    pub pods: Vec<PodView>,
    pub templates: Vec<TemplateView>,
    #[serde(default)]
    pub secrets_count: usize,
    #[serde(default)]
    pub missing_secrets: Vec<String>,
}

/// History payload for the History page and `/api/v1/history`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistorySnapshot {
    pub month_spent_cu: f64,
    pub daily_by_template: Vec<DailyTemplateSpend>,
    pub template_summaries: Vec<TemplateSpendSummary>,
    pub usage_samples: Vec<UsageSample>,
    pub events: Vec<EventRecord>,
    pub limits: SpendingLimits,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_phase_parses_current_and_legacy_names() {
        assert_eq!(
            SetupPhase::parse("allocation"),
            Some(SetupPhase::Allocation)
        );
        assert_eq!(SetupPhase::parse("install"), Some(SetupPhase::Install));
        assert_eq!(SetupPhase::parse("setup_script"), Some(SetupPhase::Install));
        assert_eq!(SetupPhase::parse("restore"), Some(SetupPhase::Restore));
        assert_eq!(
            SetupPhase::parse("model_download"),
            Some(SetupPhase::Restore)
        );
        assert_eq!(
            SetupPhase::parse("health_check"),
            Some(SetupPhase::HealthCheck)
        );
        assert_eq!(SetupPhase::parse("unknown"), None);
    }

    #[test]
    fn session_state_lost_is_terminal_and_roundtrips() {
        assert!(!SessionState::Lost.is_active());
        assert!(!SessionState::Lost.is_running_or_ready());
        assert!(!SessionState::Lost.is_preparing());
        assert_eq!(SessionState::Lost.as_str(), "lost");
        assert_eq!(SessionState::parse("lost"), SessionState::Lost);
        let serialized = serde_json::to_string(&SessionState::Lost).unwrap();
        assert_eq!(serialized, "\"lost\"");
    }
}
