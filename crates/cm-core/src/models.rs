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
    V5E1,
    V6E1,
    Cpu,
}

impl GpuTier {
    pub const ALL: [GpuTier; 8] = [
        GpuTier::T4,
        GpuTier::L4,
        GpuTier::G4,
        GpuTier::A100,
        GpuTier::H100,
        GpuTier::V5E1,
        GpuTier::V6E1,
        GpuTier::Cpu,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            GpuTier::T4 => "t4",
            GpuTier::L4 => "l4",
            GpuTier::G4 => "g4",
            GpuTier::A100 => "a100",
            GpuTier::H100 => "h100",
            GpuTier::V5E1 => "v5e1",
            GpuTier::V6E1 => "v6e1",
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
            GpuTier::V5E1 => "TPU v5e-1",
            GpuTier::V6E1 => "TPU v6e-1",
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
            GpuTier::V5E1 => "TPU (16 GB HBM)",
            GpuTier::V6E1 => "TPU (32 GB HBM)",
            GpuTier::Cpu => "No GPU",
        }
    }

    /// GPUs without native bfloat16: bf16 models run noticeably slower.
    pub fn lacks_native_bf16(self) -> bool {
        self == GpuTier::T4
    }

    pub fn is_tpu(self) -> bool {
        matches!(self, Self::V5E1 | Self::V6E1)
    }

    /// Whether Colab offers a choice between Standard and High-RAM shapes.
    /// Mirrors colab-cli's `HIGH_MEM_ONLY_ACCELERATORS`: L4 and the TPUs
    /// come in a single shape, so a High-RAM request does not apply.
    pub fn offers_high_mem(self) -> bool {
        !matches!(self, Self::L4 | Self::V5E1 | Self::V6E1)
    }

    /// TPU HBM in GiB, for display / fit warnings. `None` for GPU and CPU
    /// (GPU memory varies by assignment and is measured on a running VM).
    pub fn hbm_gb(self) -> Option<u64> {
        match self {
            Self::V5E1 => Some(16),
            Self::V6E1 => Some(32),
            _ => None,
        }
    }

    /// Flag value passed to `colab new --gpu ...`, or `None` for CPU and TPU.
    pub fn colab_gpu_flag(self) -> Option<&'static str> {
        match self {
            GpuTier::T4 => Some("T4"),
            GpuTier::L4 => Some("L4"),
            GpuTier::G4 => Some("G4"),
            GpuTier::A100 => Some("A100"),
            GpuTier::H100 => Some("H100"),
            GpuTier::V5E1 | GpuTier::V6E1 | GpuTier::Cpu => None,
        }
    }

    /// Flag value passed to `colab new --tpu ...`, or `None` for GPU and CPU.
    pub fn colab_tpu_flag(self) -> Option<&'static str> {
        match self {
            GpuTier::V5E1 => Some("V5E1"),
            GpuTier::V6E1 => Some("V6E1"),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "t4" => Some(Self::T4),
            "l4" => Some(Self::L4),
            "g4" => Some(Self::G4),
            "a100" => Some(Self::A100),
            "h100" => Some(Self::H100),
            "v5e1" | "v5e-1" | "tpu-v5e1" | "tpu_v5e1" => Some(Self::V5E1),
            "v6e1" | "v6e-1" | "tpu-v6e1" | "tpu_v6e1" => Some(Self::V6E1),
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
    /// How long to poll `contract.health` after start.sh before failing.
    #[serde(default = "default_health_timeout")]
    pub health_timeout_secs: u64,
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

fn default_health_timeout() -> u64 {
    600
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

/// Default, minimum and maximum time (seconds) to wait for Colab to allocate
/// a VM. Busy accelerators (A100, G4) can take several minutes.
pub const DEFAULT_ALLOC_TIMEOUT_SECS: u64 = 600;
pub const MIN_ALLOC_TIMEOUT_SECS: u64 = 60;
pub const MAX_ALLOC_TIMEOUT_SECS: u64 = 3600;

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
    /// Measured rate of the template's first GPU, if known.
    pub rate_cu_h: Option<f64>,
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
    /// Latest resource reading of the running VM.
    #[serde(default)]
    pub usage: Option<VmUsage>,
    /// Hourly rate of the running session: measured for its GPU, else
    /// Colab's live rate shared among running VMs. `None` when unknown.
    #[serde(default)]
    pub rate_cu_h: Option<f64>,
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
    /// Hardware measured on past sessions, one entry per GPU.
    #[serde(default)]
    pub gpu_measurements: Vec<GpuMeasurement>,
    /// Hourly rates measured per GPU; a GPU without one has no known rate.
    #[serde(default)]
    pub gpu_rates: Vec<GpuRate>,
    /// Hardware calibration progress.
    #[serde(default)]
    pub calibration: CalibrationStatus,
    /// The user closed the first-run calibration prompt.
    #[serde(default)]
    pub calibration_prompt_dismissed: bool,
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

/// Colab's hourly rate for a GPU, read while it was the only VM running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuRate {
    pub gpu: GpuTier,
    pub rate_cu_h: f64,
    pub measured_at: DateTime<Utc>,
    #[serde(default)]
    pub source: MeasureSource,
}

/// Where a hardware or rate reading came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasureSource {
    /// Read on a pod the user ran.
    #[default]
    Run,
    /// Read by a calibration run (one short VM per type).
    Calibration,
}

impl MeasureSource {
    pub fn as_str(self) -> &'static str {
        match self {
            MeasureSource::Run => "run",
            MeasureSource::Calibration => "calibration",
        }
    }

    pub fn parse(s: &str) -> Self {
        if s == "calibration" {
            MeasureSource::Calibration
        } else {
            MeasureSource::Run
        }
    }
}

/// Progress of one accelerator in a calibration run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibStep {
    Waiting,
    Allocating,
    Probing,
    ReadingRate,
    Stopping,
    Done,
    /// Colab had no capacity (503, rejected or allocation timeout).
    Unavailable,
    Failed,
    /// Not attempted: the run was cancelled or interrupted.
    Skipped,
}

impl CalibStep {
    pub fn is_final(self) -> bool {
        matches!(
            self,
            CalibStep::Done | CalibStep::Unavailable | CalibStep::Failed | CalibStep::Skipped
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            CalibStep::Waiting => "Waiting",
            CalibStep::Allocating => "Allocating VM",
            CalibStep::Probing => "Reading hardware",
            CalibStep::ReadingRate => "Reading cost",
            CalibStep::Stopping => "Turning off",
            CalibStep::Done => "Measured",
            CalibStep::Unavailable => "Unavailable",
            CalibStep::Failed => "Failed",
            CalibStep::Skipped => "Skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibItem {
    pub gpu: GpuTier,
    pub step: CalibStep,
    #[serde(default)]
    pub detail: String,
}

/// State of the hardware calibration (one short VM per accelerator type).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CalibrationStatus {
    pub running: bool,
    #[serde(default)]
    pub cancel_requested: bool,
    #[serde(default)]
    pub items: Vec<CalibItem>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// Measured hourly rate of `gpu`, if the manager has seen one.
pub fn rate_for(rates: &[GpuRate], gpu: GpuTier) -> Option<f64> {
    rates.iter().find(|r| r.gpu == gpu).map(|r| r.rate_cu_h)
}

/// One reading of a VM's resources (see the VM probe in the manager).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VmUsage {
    pub gpu_name: String,
    pub vram_used_mb: u64,
    pub vram_total_mb: u64,
    pub gpu_util_pct: Option<u32>,
    pub cpu_util_pct: Option<u32>,
    pub ram_used_mb: u64,
    pub ram_total_mb: u64,
    pub vcpus: u32,
    pub disk_used_mb: u64,
    pub disk_total_mb: u64,
    pub sampled_at: DateTime<Utc>,
}

/// Parses the `key=value` output of the VM probe. GPU fields stay empty on
/// VMs without `nvidia-smi`; RAM, CPU and disk are required.
pub fn parse_vm_probe(output: &str, now: DateTime<Utc>) -> Option<VmUsage> {
    let mut gpu_name = String::new();
    let (mut vram_used, mut vram_total, mut util, mut cpu) = (0u64, 0u64, None, None);
    let (mut ram_used, mut ram_total, mut vcpus, mut disk_used, mut disk_total) =
        (None, None, None, None, None);
    for line in output.lines() {
        let Some((k, v)) = line.trim().split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k {
            "gpu_name" => gpu_name = v.to_owned(),
            "vram_used_mb" => vram_used = v.parse().unwrap_or(0),
            "vram_total_mb" => vram_total = v.parse().unwrap_or(0),
            "gpu_util" => util = v.parse().ok(),
            "cpu_util" => cpu = v.parse().ok(),
            "ram_used_mb" => ram_used = v.parse().ok(),
            "ram_total_mb" => ram_total = v.parse().ok(),
            "vcpus" => vcpus = v.parse().ok(),
            "disk_used_mb" => disk_used = v.parse().ok(),
            "disk_total_mb" => disk_total = v.parse().ok(),
            _ => {}
        }
    }
    Some(VmUsage {
        gpu_name,
        vram_used_mb: vram_used,
        vram_total_mb: vram_total,
        gpu_util_pct: util,
        cpu_util_pct: cpu,
        ram_used_mb: ram_used?,
        ram_total_mb: ram_total?,
        vcpus: vcpus?,
        disk_used_mb: disk_used?,
        disk_total_mb: disk_total?,
        sampled_at: now,
    })
}

/// Hardware of a Colab VM with a given GPU, measured on a real session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuMeasurement {
    pub gpu: GpuTier,
    pub gpu_name: String,
    pub vram_mb: u64,
    pub ram_mb: u64,
    pub vcpus: u32,
    pub disk_gb: u64,
    pub measured_at: DateTime<Utc>,
    #[serde(default)]
    pub source: MeasureSource,
}

impl GpuMeasurement {
    pub fn from_usage(gpu: GpuTier, u: &VmUsage, source: MeasureSource) -> Self {
        GpuMeasurement {
            gpu,
            gpu_name: u.gpu_name.clone(),
            vram_mb: u.vram_total_mb,
            ram_mb: u.ram_total_mb,
            vcpus: u.vcpus,
            disk_gb: u.disk_total_mb / 1024,
            measured_at: u.sampled_at,
            source,
        }
    }
}

/// History payload for the History page and `/api/v1/history`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistorySnapshot {
    pub month_spent_cu: f64,
    /// Spend in the billing cycle before the current one (delta reference).
    #[serde(default)]
    pub prev_month_spent_cu: f64,
    /// Spend yesterday, local calendar day (delta reference for the day view).
    #[serde(default)]
    pub yesterday_spent_cu: f64,
    pub daily_by_template: Vec<DailyTemplateSpend>,
    pub template_summaries: Vec<TemplateSpendSummary>,
    pub usage_samples: Vec<UsageSample>,
    pub events: Vec<EventRecord>,
    pub limits: SpendingLimits,
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_vm_probe_output() {
        let now = Utc::now();
        let out = "gpu_name=NVIDIA L4\nvram_used_mb=1200\nvram_total_mb=23034\ngpu_util=37\ncpu_util=12\n\
                   ram_used_mb=4000\nram_total_mb=54234\nvcpus=12\n\
                   disk_used_mb=40000\ndisk_total_mb=241000\n";
        let u = parse_vm_probe(out, now).unwrap();
        assert_eq!(u.gpu_name, "NVIDIA L4");
        assert_eq!(
            (u.vram_used_mb, u.vram_total_mb, u.gpu_util_pct),
            (1200, 23034, Some(37))
        );
        assert_eq!(u.cpu_util_pct, Some(12));
        assert_eq!((u.ram_used_mb, u.ram_total_mb, u.vcpus), (4000, 54234, 12));
        let m = GpuMeasurement::from_usage(GpuTier::L4, &u, MeasureSource::Run);
        assert_eq!((m.vram_mb, m.ram_mb, m.disk_gb), (23034, 54234, 235));
        // Missing system fields: no reading.
        assert!(parse_vm_probe("gpu_name=NVIDIA L4\n", now).is_none());
        // No nvidia-smi output still records the machine.
        let cpu = parse_vm_probe(
            "ram_used_mb=1\nram_total_mb=12000\nvcpus=2\ndisk_used_mb=1\ndisk_total_mb=100000",
            now,
        )
        .unwrap();
        assert_eq!((cpu.vram_total_mb, cpu.gpu_util_pct), (0, None));
    }

    #[test]
    fn tpu_tiers_parse_serialize_and_map_to_colab_flags() {
        for (input, tier, flag) in [
            ("v5e1", GpuTier::V5E1, "V5E1"),
            ("V5E-1", GpuTier::V5E1, "V5E1"),
            ("v6e1", GpuTier::V6E1, "V6E1"),
            ("tpu-v6e1", GpuTier::V6E1, "V6E1"),
        ] {
            assert_eq!(GpuTier::parse(input), Some(tier), "parse {input}");
            assert_eq!(tier.colab_tpu_flag(), Some(flag));
            assert_eq!(tier.colab_gpu_flag(), None);
            assert!(tier.is_tpu());
            // serde rename_all="lowercase" round-trips through as_str.
            let json = serde_json::to_string(&tier).unwrap();
            assert_eq!(json, format!("\"{}\"", tier.as_str()));
            assert_eq!(serde_json::from_str::<GpuTier>(&json).unwrap(), tier);
        }
        assert_eq!(GpuTier::V5E1.hbm_gb(), Some(16));
        assert_eq!(GpuTier::V6E1.hbm_gb(), Some(32));
        assert_eq!(GpuTier::L4.hbm_gb(), None);
        assert_eq!(GpuTier::parse("v6e4"), None);
    }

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
