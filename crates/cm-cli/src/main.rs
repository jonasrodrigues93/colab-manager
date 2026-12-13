use std::io::{IsTerminal, Read, Write};
use std::process::{ExitCode, Stdio};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use cm_core::budget::{format_duration_secs, format_rate};
use cm_core::secrets::SecretInfo;
use cm_core::{
    AppPaths, GpuTier, Lease, OnLost, PodView, ServiceContract, ServiceKind, SessionRecord,
    SessionState, SpendingLimits, StatusSnapshot, Template, TemplateView,
};
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use serde_json::json;

const EXIT_OK: u8 = 0;
const EXIT_USAGE: u8 = 2;
const EXIT_BUDGET: u8 = 3;
const EXIT_TIMEOUT: u8 = 4;
const EXIT_RUNTIME: u8 = 5;
const SKILL_MD: &str = include_str!("../../../docs/SKILL.md");

#[derive(Debug, Parser)]
#[command(name = "cm", about = "Agent-first CLI for colab-manager", version)]
struct Cli {
    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,

    /// Override daemon base URL (default: http://127.0.0.1:3840)
    #[arg(long, global = true, env = "CM_DAEMON_URL")]
    daemon_url: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Manage the local colab-managerd daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Start a template VM
    Up {
        template: String,
        /// Wait until the VM passes its health check
        #[arg(long)]
        wait: bool,
        /// Timeout in seconds when --wait is set
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Acquire a lease immediately for this owner
        #[arg(long)]
        lease: Option<String>,
        /// Lease TTL in seconds
        #[arg(long, default_value_t = 3600)]
        ttl: u64,
        /// Caller identity shown in history
        #[arg(long, default_value = "cli")]
        initiator: String,
        /// Skip restoring user_folders backup on start
        #[arg(long)]
        no_restore: bool,
        /// GPU to start on; must be one the template supports. Required when it supports several
        #[arg(long)]
        gpu: Option<String>,
    },
    /// Stop a running template VM
    Down {
        template: String,
        #[arg(long, default_value = "Stopped via cm down")]
        reason: String,
    },
    /// Back up a running template's user folders
    Backup { template: String },
    /// Attach to a template for external supervisors (e.g. llama-swap)
    Attach {
        template: String,
        /// Stop the VM on exit if no other leases remain
        #[arg(long)]
        down_on_exit: bool,
        /// Lease TTL in seconds (renewed every ttl/3 seconds)
        #[arg(long, default_value_t = 120)]
        ttl: u64,
        /// GPU to start on if the VM is off; required when the template supports several
        #[arg(long)]
        gpu: Option<String>,
    },
    /// Download a file or directory from a running template VM
    Pull {
        template: String,
        remote_path: String,
        local_path: Option<String>,
    },
    /// Keep an active machine running longer
    Extend {
        template: String,
        #[arg(long, default_value_t = 60)]
        minutes: i64,
    },
    /// Show status of all templates or one specific template
    Status { template: Option<String> },
    /// Block until a starting template becomes ready
    WaitReady {
        template: String,
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
    /// Show or stream setup/bridge logs for a template
    Logs {
        template: String,
        #[arg(long, default_value_t = 50)]
        tail: usize,
        #[arg(short, long)]
        follow: bool,
    },
    /// Manage templates and communication contracts
    Template {
        #[command(subcommand)]
        action: Box<TemplateAction>,
    },
    /// Manage persistent pods deployed from templates
    Pod {
        #[command(subcommand)]
        action: Box<PodAction>,
    },
    /// Manage secrets stored in the OS keyring
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Manage leases held by agents
    Lease {
        #[command(subcommand)]
        action: LeaseAction,
    },
    /// Show compute-unit balance and consumption rate
    Usage {
        #[arg(long)]
        refresh: bool,
    },
    /// Show or update spending limits
    Limits {
        #[command(subcommand)]
        action: LimitsAction,
    },
    /// Open an SSH shell or run a command on a running template
    Ssh {
        template: String,
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Sign in to Google Colab for colab-manager
    Login {
        /// Authorization code copied from Google consent page
        #[arg(long)]
        code: Option<String>,
    },
    /// Sign out / clear colab-manager saved Colab credentials
    Logout,
    /// Print the bundled SKILL.md operator guide for agents
    Skill,
}

#[derive(Debug, Subcommand)]
enum DaemonAction {
    Start,
    Stop,
    Status,
}

#[derive(Debug, Subcommand)]
enum TemplateAction {
    List,
    Show {
        id: String,
    },
    Script {
        id: String,
        /// Script kind: install or start
        kind: String,
    },
    Create {
        /// Template ID slug (required unless --from-yaml is used)
        id: Option<String>,
        /// Load complete template definition from a YAML file
        #[arg(long)]
        from_yaml: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "Custom Colab template")]
        description: String,
        /// Comma-separated GPUs this template supports (e.g. l4 or l4,a100, or cpu). One is chosen at start with --gpu
        #[arg(long, default_value = "cpu")]
        hardware: String,
        #[arg(long)]
        high_mem: bool,
        /// User folder under /content/ to back up between sessions (repeatable)
        #[arg(long = "user-folder")]
        user_folder: Vec<String>,
        /// Secret name to inject into install.sh and start.sh (repeatable)
        #[arg(long = "secret")]
        secret: Vec<String>,
        #[arg(long, default_value = "shell")]
        service: String,
        #[arg(long)]
        local_port: Option<u16>,
        #[arg(long)]
        vm_port: Option<u16>,
        #[arg(long)]
        health: Option<String>,
        #[arg(long, default_value_t = 10)]
        idle_minutes: u32,
        #[arg(long, default_value_t = 10.0)]
        budget: f64,
        /// Install script timeout in seconds (60..=7200)
        #[arg(long, default_value_t = 1800)]
        install_timeout: u64,
        /// Seconds to wait for the health check after start.sh (30..=7200)
        #[arg(long, default_value_t = 600)]
        health_timeout: u64,
        /// Action when Colab terminates the session externally (notify or recreate)
        #[arg(long, default_value = "notify")]
        on_lost: String,
        /// Local script file whose contents will be saved as install.sh
        #[arg(long)]
        install_file: Option<String>,
        /// Local script file whose contents will be saved as start.sh
        #[arg(long)]
        start_file: Option<String>,
    },
    #[command(alias = "set")]
    Update {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        hardware: Option<String>,
        #[arg(long)]
        high_mem: Option<bool>,
        /// Replace the user_folders list (repeatable)
        #[arg(long = "user-folder")]
        user_folder: Vec<String>,
        /// Replace the secrets list (repeatable)
        #[arg(long = "secret")]
        secret: Vec<String>,
        #[arg(long)]
        service: Option<String>,
        #[arg(long)]
        local_port: Option<u16>,
        #[arg(long)]
        vm_port: Option<u16>,
        #[arg(long)]
        health: Option<String>,
        #[arg(long)]
        idle_minutes: Option<u32>,
        #[arg(long)]
        budget: Option<f64>,
        #[arg(long)]
        install_timeout: Option<u64>,
        /// Seconds to wait for the health check after start.sh (30..=7200)
        #[arg(long)]
        health_timeout: Option<u64>,
        /// Action when Colab terminates the session externally (notify or recreate)
        #[arg(long)]
        on_lost: Option<String>,
        /// Local script file whose contents will be saved as install.sh
        #[arg(long)]
        install_file: Option<String>,
        /// Local script file whose contents will be saved as start.sh
        #[arg(long)]
        start_file: Option<String>,
    },
    Delete {
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum PodAction {
    /// List all pods (running and stopped)
    List,
    /// Deploy a new pod from a template
    Create {
        /// Template ID to deploy from
        template: String,
        /// Optional custom pod ID slug (defaults to template ID or <template>-N)
        #[arg(long)]
        name: Option<String>,
        /// GPU to start on; must be one the template supports
        #[arg(long)]
        gpu: Option<String>,
        /// Create the pod record without starting it immediately
        #[arg(long)]
        no_start: bool,
        /// Wait until the pod passes its health check
        #[arg(long)]
        wait: bool,
        /// Timeout in seconds when --wait is set
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Acquire a lease immediately for this owner
        #[arg(long)]
        lease: Option<String>,
        /// Lease TTL in seconds
        #[arg(long, default_value_t = 3600)]
        ttl: u64,
        /// Caller identity shown in history
        #[arg(long, default_value = "cli")]
        initiator: String,
        /// Skip restoring user_folders backup on start
        #[arg(long)]
        no_restore: bool,
    },
    /// Start an existing stopped pod
    Start {
        /// Pod ID
        pod: String,
        /// GPU to start on; defaults to the pod's last GPU if supported
        #[arg(long)]
        gpu: Option<String>,
        /// Wait until the pod passes its health check
        #[arg(long)]
        wait: bool,
        /// Timeout in seconds when --wait is set
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Acquire a lease immediately for this owner
        #[arg(long)]
        lease: Option<String>,
        /// Lease TTL in seconds
        #[arg(long, default_value_t = 3600)]
        ttl: u64,
        /// Caller identity shown in history
        #[arg(long, default_value = "cli")]
        initiator: String,
        /// Skip restoring user_folders backup on start
        #[arg(long)]
        no_restore: bool,
    },
    /// Stop a running pod (keeps saved files so it can be started again)
    Stop {
        /// Pod ID
        pod: String,
        #[arg(long, default_value = "Stopped via cm pod stop")]
        reason: String,
    },
    /// Delete a stopped pod and its saved backup files (leaves template intact)
    Delete {
        /// Pod ID
        pod: String,
    },
}

#[derive(Debug, Subcommand)]
enum SecretAction {
    /// Store or update a secret in the OS keyring (reads value from stdin)
    Set {
        name: String,
        /// Optional template IDs that should receive this secret (repeatable)
        #[arg(long = "template")]
        template: Vec<String>,
    },
    /// List secret names and templates using them
    List,
    /// Remove a secret from the OS keyring
    Delete { name: String },
}

#[derive(Debug, Subcommand)]
enum LeaseAction {
    List,
    Acquire {
        template: String,
        #[arg(long)]
        owner: String,
        #[arg(long, default_value_t = 3600)]
        ttl: u64,
    },
    Release {
        lease_id: String,
    },
}

#[derive(Debug, Subcommand)]
enum LimitsAction {
    Show,
    Set {
        #[arg(long)]
        min_balance: Option<f64>,
        #[arg(long)]
        daily_limit: Option<f64>,
        /// Monthly credit limit (e.g. 100 or "off")
        #[arg(long)]
        monthly: Option<String>,
        /// Day of month when billing cycle starts (1..=28)
        #[arg(long)]
        month_start_day: Option<u8>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_mode = cli.json;
    match run(cli).await {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            if json_mode {
                let payload = json!({
                    "ok": false,
                    "error": e.message,
                    "code": e.code,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).unwrap_or_default()
                );
            } else {
                eprintln!("error: {}", e.message);
            }
            ExitCode::from(e.exit_code)
        }
    }
}

struct CliFailure {
    exit_code: u8,
    code: &'static str,
    message: String,
}

impl CliFailure {
    fn runtime(msg: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_RUNTIME,
            code: "RUNTIME_ERROR",
            message: msg.into(),
        }
    }
    fn usage(msg: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_USAGE,
            code: "USAGE_ERROR",
            message: msg.into(),
        }
    }
    fn budget(msg: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_BUDGET,
            code: "BUDGET_BLOCKED",
            message: msg.into(),
        }
    }
    fn timeout(msg: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_TIMEOUT,
            code: "TIMEOUT",
            message: msg.into(),
        }
    }
}

async fn run(cli: Cli) -> Result<u8, CliFailure> {
    let paths = AppPaths::resolve();
    let base_url = cli
        .daemon_url
        .unwrap_or_else(|| paths.daemon_base_url())
        .trim_end_matches('/')
        .to_owned();
    let http = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| CliFailure::runtime(e.to_string()))?;

    match cli.command {
        Commands::Daemon { action } => match action {
            DaemonAction::Start => {
                ensure_daemon_running(&http, &base_url, &paths).await?;
                if cli.json {
                    print_json(&json!({ "ok": true, "url": base_url }));
                } else {
                    println!("colab-managerd running at {base_url}");
                }
                Ok(EXIT_OK)
            }
            DaemonAction::Stop => {
                let pid_file = paths.data_dir.join("colab-managerd.pid");
                let raw = std::fs::read_to_string(&pid_file)
                    .map_err(|_| CliFailure::runtime("daemon pid file not found"))?;
                let pid = raw.trim();
                let status = std::process::Command::new("kill")
                    .arg(pid)
                    .status()
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                if !status.success() {
                    return Err(CliFailure::runtime(format!("failed to stop pid {pid}")));
                }
                let _ = std::fs::remove_file(&pid_file);
                if cli.json {
                    print_json(&json!({ "ok": true, "stopped_pid": pid }));
                } else {
                    println!("stopped colab-managerd (pid {pid})");
                }
                Ok(EXIT_OK)
            }
            DaemonAction::Status => {
                let alive = daemon_healthy(&http, &base_url).await;
                if cli.json {
                    print_json(&json!({ "running": alive, "url": base_url }));
                } else {
                    println!(
                        "colab-managerd ({base_url}): {}",
                        if alive { "running" } else { "stopped" }
                    );
                }
                Ok(if alive { EXIT_OK } else { EXIT_RUNTIME })
            }
        },

        Commands::Up {
            template,
            wait,
            timeout,
            lease,
            ttl,
            initiator,
            no_restore,
            gpu,
        } => {
            ensure_daemon_running(&http, &base_url, &paths).await?;
            let resp = http
                .post(format!("{base_url}/api/v1/sessions/{template}/up"))
                .json(&json!({
                    "initiator": initiator,
                    "lease_owner": lease,
                    "lease_ttl_secs": ttl,
                    "no_restore": no_restore,
                    "gpu": gpu,
                }))
                .send()
                .await
                .map_err(|e| CliFailure::runtime(e.to_string()))?;

            let sess: SessionRecord = decode_response(resp).await?;
            if wait {
                let ready =
                    wait_until_ready(&http, &base_url, &template, timeout, cli.json).await?;
                return Ok(ready);
            }
            if cli.json {
                print_json(&sess);
            } else {
                let label = if sess.pod_id.is_empty() {
                    sess.template_id.as_str()
                } else {
                    sess.pod_id.as_str()
                };
                println!(
                    "started {} (session {}, state={})",
                    label,
                    sess.colab_session_name,
                    sess.state.as_str()
                );
            }
            Ok(EXIT_OK)
        }

        Commands::Down { template, reason } => {
            let resp = http
                .post(format!("{base_url}/api/v1/sessions/{template}/down"))
                .json(&json!({ "reason": reason }))
                .send()
                .await
                .map_err(|e| CliFailure::runtime(e.to_string()))?;
            let sess: SessionRecord = decode_response(resp).await?;
            if cli.json {
                print_json(&sess);
            } else {
                let label = if sess.pod_id.is_empty() {
                    sess.template_id.as_str()
                } else {
                    sess.pod_id.as_str()
                };
                println!("stopped {} ({:.1} credits spent)", label, sess.spent_cu);
            }
            Ok(EXIT_OK)
        }

        Commands::Backup { template } => {
            let resp = http
                .post(format!("{base_url}/api/v1/sessions/{template}/backup"))
                .send()
                .await
                .map_err(|e| CliFailure::runtime(e.to_string()))?;
            let val: serde_json::Value = decode_response(resp).await?;
            if cli.json {
                print_json(&val);
            } else if val.get("saved").and_then(|v| v.as_bool()).unwrap_or(false) {
                let sz = val.get("size_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                println!("backup saved for {template} ({sz} bytes)");
            } else {
                println!("no user folders to back up for {template}");
            }
            Ok(EXIT_OK)
        }

        Commands::Attach {
            template,
            down_on_exit,
            ttl,
            gpu,
        } => {
            run_attach(
                &http,
                &base_url,
                &paths,
                &template,
                down_on_exit,
                ttl,
                gpu.as_deref(),
            )
            .await
        }

        Commands::Pull {
            template,
            remote_path,
            local_path,
        } => {
            let cwd = std::env::current_dir()
                .map_err(|e| CliFailure::runtime(format!("failed getting cwd: {e}")))?;
            let resolved_local = match local_path {
                Some(lp) => {
                    let p = std::path::PathBuf::from(&lp);
                    if p.is_absolute() { p } else { cwd.join(p) }
                }
                None => {
                    let base = std::path::Path::new(&remote_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|n| !n.is_empty())
                        .ok_or_else(|| {
                            CliFailure::usage(format!(
                                "cannot infer local filename from '{remote_path}'"
                            ))
                        })?;
                    cwd.join(base)
                }
            };
            let resp = http
                .post(format!("{base_url}/api/v1/sessions/{template}/pull"))
                .json(&json!({
                    "remote_path": remote_path,
                    "local_path": resolved_local.to_string_lossy(),
                }))
                .send()
                .await
                .map_err(|e| CliFailure::runtime(e.to_string()))?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .map_err(|e| CliFailure::runtime(e.to_string()))?;
            if !status.is_success() {
                if status == StatusCode::BAD_REQUEST {
                    return Err(CliFailure::usage(text));
                }
                return Err(CliFailure::runtime(format!("HTTP {status}: {text}")));
            }
            let val: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| CliFailure::runtime(format!("invalid JSON from daemon: {e}")))?;
            if cli.json {
                print_json(&val);
            } else {
                let kind = val.get("kind").and_then(|v| v.as_str()).unwrap_or("file");
                let lp = val
                    .get("local_path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let sz = val.get("size_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                println!("pulled {kind} -> {lp} ({sz} bytes)");
            }
            Ok(EXIT_OK)
        }

        Commands::Extend { template, minutes } => {
            let resp = http
                .post(format!("{base_url}/api/v1/sessions/{template}/extend"))
                .json(&json!({ "minutes": minutes }))
                .send()
                .await
                .map_err(|e| CliFailure::runtime(e.to_string()))?;
            let sess: SessionRecord = decode_response(resp).await?;
            if cli.json {
                print_json(&sess);
            } else {
                let label = if sess.pod_id.is_empty() {
                    sess.template_id.as_str()
                } else {
                    sess.pod_id.as_str()
                };
                println!("extended {} by {} minutes", label, minutes);
            }
            Ok(EXIT_OK)
        }

        Commands::Status { template } => {
            let snap: StatusSnapshot = fetch_status(&http, &base_url).await?;
            if let Some(id) = template {
                if let Some(pv) = snap.pods.iter().find(|p| p.pod.id == id) {
                    if cli.json {
                        print_json(pv);
                    } else {
                        print_pod_status(pv);
                    }
                } else if let Some(tv) = snap.templates.into_iter().find(|t| t.template.id == id) {
                    if cli.json {
                        print_json(&tv);
                    } else {
                        print_template_status(&tv);
                    }
                } else {
                    return Err(CliFailure::usage(format!(
                        "pod or template '{id}' not found"
                    )));
                }
            } else if cli.json {
                print_json(&snap);
            } else {
                let bal_str = snap
                    .balance_cu
                    .map(|b| format!("{b:.1} CU"))
                    .unwrap_or_else(|| "unavailable".to_owned());
                println!(
                    "Balance: {} | Today: {:.1}/{:.0} CU | Live rate: {} CU/h",
                    bal_str,
                    snap.today_spent_cu,
                    snap.limits.daily_limit_cu,
                    format_rate(snap.live_rate_cu_h)
                );
                if let Some(ref err) = snap.usage_error {
                    println!("Colab usage error: {err}");
                }
                if !snap.missing_secrets.is_empty() {
                    println!("Missing secrets: {}", snap.missing_secrets.join(", "));
                }
                if !snap.pods.is_empty() {
                    println!("Pods:");
                    for pv in &snap.pods {
                        print_pod_status(pv);
                    }
                } else {
                    for tv in &snap.templates {
                        print_template_status(tv);
                    }
                }
            }
            Ok(EXIT_OK)
        }

        Commands::WaitReady { template, timeout } => {
            wait_until_ready(&http, &base_url, &template, timeout, cli.json).await
        }

        Commands::Logs {
            template,
            tail,
            follow,
        } => {
            if follow {
                let url = format!("{base_url}/api/v1/sessions/{template}/logs/stream");
                let resp = http
                    .get(url)
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                if !resp.status().is_success() {
                    return Err(CliFailure::runtime(format!(
                        "failed to stream logs: {}",
                        resp.status()
                    )));
                }
                let mut stream = resp.bytes_stream();
                let mut buf = String::new();
                while let Some(chunk) = stream.next().await {
                    let bytes = chunk.map_err(|e| CliFailure::runtime(e.to_string()))?;
                    buf.push_str(&String::from_utf8_lossy(&bytes));
                    while let Some(idx) = buf.find('\n') {
                        let line = buf[..idx].trim_end().to_owned();
                        buf.drain(..=idx);
                        if let Some(data) = line.strip_prefix("data:") {
                            let msg = data.trim();
                            if cli.json {
                                print_json(&json!({ "template": template, "line": msg }));
                            } else {
                                println!("{msg}");
                            }
                        }
                    }
                }
                Ok(EXIT_OK)
            } else {
                let resp = http
                    .get(format!(
                        "{base_url}/api/v1/sessions/{template}/logs?tail={tail}"
                    ))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let val: serde_json::Value = decode_response(resp).await?;
                if cli.json {
                    print_json(&val);
                } else if let Some(lines) = val.get("lines").and_then(|v| v.as_array()) {
                    for l in lines {
                        if let Some(s) = l.as_str() {
                            println!("{s}");
                        }
                    }
                }
                Ok(EXIT_OK)
            }
        }

        Commands::Template { action } => match *action {
            TemplateAction::List => {
                let resp = http
                    .get(format!("{base_url}/api/v1/templates"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let list: Vec<Template> = decode_response(resp).await?;
                if cli.json {
                    print_json(&list);
                } else {
                    for t in list {
                        println!(
                            "{:<16} {:<16} hardware={} idle={}m cap={:.0}CU",
                            t.id,
                            t.name,
                            t.hardware
                                .iter()
                                .map(|g| g.display_name())
                                .collect::<Vec<_>>()
                                .join(","),
                            t.idle_minutes,
                            t.budget_per_session
                        );
                    }
                }
                Ok(EXIT_OK)
            }
            TemplateAction::Show { id } => {
                let resp = http
                    .get(format!("{base_url}/api/v1/templates/{id}"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let t: Template = decode_response(resp).await?;
                if cli.json {
                    print_json(&json!({
                        "template": t,
                        "endpoint_url": t.endpoint_url(),
                    }));
                } else {
                    println!("{} ({})", t.name, t.id);
                    println!("  description: {}", t.description);
                    println!("  service: {}", t.contract.service.as_str());
                    if let Some(url) = t.endpoint_url() {
                        println!("  endpoint: {url}");
                    }
                    if let Some(h) = &t.contract.health {
                        println!("  health: {h}");
                    }
                    if !t.user_folders.is_empty() {
                        println!("  user_folders: {}", t.user_folders.join(", "));
                    }
                }
                Ok(EXIT_OK)
            }
            TemplateAction::Script { id, kind } => {
                let k = kind.trim().to_ascii_lowercase();
                if k != "install" && k != "start" {
                    return Err(CliFailure::usage(format!(
                        "invalid script kind '{kind}': expected install or start"
                    )));
                }
                let resp = http
                    .get(format!("{base_url}/api/v1/templates/{id}/scripts/{k}"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let val: serde_json::Value = decode_response(resp).await?;
                if cli.json {
                    print_json(&val);
                } else if let Some(content) = val.get("content").and_then(|v| v.as_str()) {
                    print!("{content}");
                } else {
                    println!("({k}.sh not present)");
                }
                Ok(EXIT_OK)
            }
            TemplateAction::Create {
                id,
                from_yaml,
                name,
                description,
                hardware,
                high_mem,
                user_folder,
                secret,
                service,
                local_port,
                vm_port,
                health,
                idle_minutes,
                budget,
                install_timeout,
                health_timeout,
                on_lost,
                install_file,
                start_file,
            } => {
                let tpl = if let Some(yaml_path) = from_yaml {
                    let raw = std::fs::read_to_string(&yaml_path).map_err(|e| {
                        CliFailure::usage(format!("failed reading {yaml_path}: {e}"))
                    })?;
                    let mut parsed: Template = serde_yaml::from_str(&raw).map_err(|e| {
                        CliFailure::usage(format!("invalid template YAML {yaml_path}: {e}"))
                    })?;
                    if let Some(override_id) = id {
                        parsed.id = override_id;
                    }
                    parsed
                } else {
                    let id = id.ok_or_else(|| {
                        CliFailure::usage(
                            "template <id> is required unless --from-yaml is provided",
                        )
                    })?;
                    let hw: Vec<GpuTier> = hardware.split(',').filter_map(GpuTier::parse).collect();
                    if hw.is_empty() {
                        return Err(CliFailure::usage("invalid --hardware list"));
                    }
                    let svc = ServiceKind::parse(&service)
                        .ok_or_else(|| CliFailure::usage("invalid --service"))?;
                    let on_lost_val = OnLost::parse(&on_lost).ok_or_else(|| {
                        CliFailure::usage("invalid --on-lost (expected notify or recreate)")
                    })?;
                    let (icon, tint) = match svc {
                        ServiceKind::Comfyui => ("image", "warm"),
                        ServiceKind::Openai => ("chat", "blue"),
                        ServiceKind::Shell => ("term", "sage"),
                    };
                    Template {
                        id: id.clone(),
                        name: name.unwrap_or_else(|| id.clone()),
                        description,
                        icon: icon.into(),
                        tint: tint.into(),
                        hardware: hw,
                        high_mem,
                        user_folders: user_folder,
                        secrets: secret,
                        contract: ServiceContract {
                            service: svc,
                            local_port,
                            vm_port,
                            health,
                        },
                        idle_minutes,
                        budget_per_session: budget,
                        install_timeout_secs: install_timeout,
                        health_timeout_secs: health_timeout,
                        on_lost: on_lost_val,
                        typical_phases_secs: [10, 60, 0, 10],
                    }
                };
                let install_body = match install_file {
                    Some(path) => Some(std::fs::read_to_string(&path).map_err(|e| {
                        CliFailure::usage(format!("failed reading --install-file {path}: {e}"))
                    })?),
                    None => None,
                };
                let start_body = match start_file {
                    Some(path) => Some(std::fs::read_to_string(&path).map_err(|e| {
                        CliFailure::usage(format!("failed reading --start-file {path}: {e}"))
                    })?),
                    None => None,
                };

                let resp = http
                    .post(format!("{base_url}/api/v1/templates"))
                    .json(&tpl)
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let saved: Template = decode_response(resp).await?;

                for (kind, body) in [("install", install_body), ("start", start_body)] {
                    if let Some(content) = body {
                        let sresp = http
                            .put(format!(
                                "{base_url}/api/v1/templates/{}/scripts/{kind}",
                                saved.id
                            ))
                            .json(&json!({ "content": content }))
                            .send()
                            .await
                            .map_err(|e| CliFailure::runtime(e.to_string()))?;
                        let _: serde_json::Value = decode_response(sresp).await?;
                    }
                }

                if cli.json {
                    print_json(&saved);
                } else {
                    println!("created template '{}'", saved.id);
                }
                Ok(EXIT_OK)
            }
            TemplateAction::Update {
                id,
                name,
                description,
                hardware,
                high_mem,
                user_folder,
                secret,
                service,
                local_port,
                vm_port,
                health,
                idle_minutes,
                budget,
                install_timeout,
                health_timeout,
                on_lost,
                install_file,
                start_file,
            } => {
                let install_body = match install_file {
                    Some(path) => Some(std::fs::read_to_string(&path).map_err(|e| {
                        CliFailure::usage(format!("failed reading --install-file {path}: {e}"))
                    })?),
                    None => None,
                };
                let start_body = match start_file {
                    Some(path) => Some(std::fs::read_to_string(&path).map_err(|e| {
                        CliFailure::usage(format!("failed reading --start-file {path}: {e}"))
                    })?),
                    None => None,
                };

                let cur_resp = http
                    .get(format!("{base_url}/api/v1/templates/{id}"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let mut tpl: Template = decode_response(cur_resp).await?;
                if let Some(v) = name {
                    tpl.name = v;
                }
                if let Some(v) = description {
                    tpl.description = v;
                }
                if let Some(v) = hardware {
                    let hw: Vec<GpuTier> = v.split(',').filter_map(GpuTier::parse).collect();
                    if hw.is_empty() {
                        return Err(CliFailure::usage("invalid --hardware list"));
                    }
                    tpl.hardware = hw;
                }
                if let Some(v) = high_mem {
                    tpl.high_mem = v;
                }
                if !user_folder.is_empty() {
                    tpl.user_folders = user_folder;
                }
                if !secret.is_empty() {
                    tpl.secrets = secret;
                }
                if let Some(v) = service {
                    tpl.contract.service = ServiceKind::parse(&v)
                        .ok_or_else(|| CliFailure::usage("invalid --service"))?;
                }
                if let Some(v) = local_port {
                    tpl.contract.local_port = Some(v);
                }
                if let Some(v) = vm_port {
                    tpl.contract.vm_port = Some(v);
                }
                if let Some(v) = health {
                    tpl.contract.health = Some(v);
                }
                if let Some(v) = idle_minutes {
                    tpl.idle_minutes = v;
                }
                if let Some(v) = budget {
                    tpl.budget_per_session = v;
                }
                if let Some(v) = install_timeout {
                    tpl.install_timeout_secs = v;
                }
                if let Some(v) = health_timeout {
                    tpl.health_timeout_secs = v;
                }
                if let Some(v) = on_lost {
                    tpl.on_lost = OnLost::parse(&v).ok_or_else(|| {
                        CliFailure::usage("invalid --on-lost (expected notify or recreate)")
                    })?;
                }

                let resp = http
                    .put(format!("{base_url}/api/v1/templates/{id}"))
                    .json(&tpl)
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let saved: Template = decode_response(resp).await?;

                for (kind, body) in [("install", install_body), ("start", start_body)] {
                    if let Some(content) = body {
                        let sresp = http
                            .put(format!(
                                "{base_url}/api/v1/templates/{}/scripts/{kind}",
                                saved.id
                            ))
                            .json(&json!({ "content": content }))
                            .send()
                            .await
                            .map_err(|e| CliFailure::runtime(e.to_string()))?;
                        let _: serde_json::Value = decode_response(sresp).await?;
                    }
                }

                if cli.json {
                    print_json(&saved);
                } else {
                    println!("updated template '{}'", saved.id);
                }
                Ok(EXIT_OK)
            }
            TemplateAction::Delete { id } => {
                let resp = http
                    .delete(format!("{base_url}/api/v1/templates/{id}"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let val: serde_json::Value = decode_response(resp).await?;
                if cli.json {
                    print_json(&val);
                } else {
                    println!("deleted template '{id}'");
                }
                Ok(EXIT_OK)
            }
        },

        Commands::Pod { action } => match *action {
            PodAction::List => {
                ensure_daemon_running(&http, &base_url, &paths).await?;
                let resp = http
                    .get(format!("{base_url}/api/v1/pods"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let pods: Vec<PodView> = decode_response(resp).await?;
                if cli.json {
                    print_json(&pods);
                } else if pods.is_empty() {
                    println!("no pods deployed");
                } else {
                    for pv in &pods {
                        print_pod_status(pv);
                    }
                }
                Ok(EXIT_OK)
            }
            PodAction::Create {
                template,
                name,
                gpu,
                no_start,
                wait,
                timeout,
                lease,
                ttl,
                initiator,
                no_restore,
            } => {
                ensure_daemon_running(&http, &base_url, &paths).await?;
                let resp = http
                    .post(format!("{base_url}/api/v1/pods"))
                    .json(&json!({
                        "template_id": template,
                        "name": name,
                        "gpu": gpu,
                        "start": !no_start,
                        "initiator": initiator,
                        "lease_owner": lease,
                        "lease_ttl_secs": ttl,
                        "no_restore": no_restore,
                    }))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let val: serde_json::Value = decode_response(resp).await?;
                let pod_id = val
                    .get("pod")
                    .and_then(|p| p.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(&template)
                    .to_owned();
                if wait && !no_start {
                    return wait_until_ready(&http, &base_url, &pod_id, timeout, cli.json).await;
                }
                if cli.json {
                    print_json(&val);
                } else if no_start {
                    println!("created stopped pod '{pod_id}' from template '{template}'");
                } else {
                    let state = val
                        .get("session")
                        .and_then(|s| s.get("state"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("starting");
                    let port_str = val
                        .get("pod")
                        .and_then(|p| p.get("local_port"))
                        .and_then(|v| v.as_u64())
                        .map(|p| format!(" port=:{p}"))
                        .unwrap_or_default();
                    println!("deployed pod '{pod_id}' from '{template}' (state={state}{port_str})");
                }
                Ok(EXIT_OK)
            }
            PodAction::Start {
                pod,
                gpu,
                wait,
                timeout,
                lease,
                ttl,
                initiator,
                no_restore,
            } => {
                ensure_daemon_running(&http, &base_url, &paths).await?;
                let resp = http
                    .post(format!("{base_url}/api/v1/pods/{pod}/start"))
                    .json(&json!({
                        "initiator": initiator,
                        "lease_owner": lease,
                        "lease_ttl_secs": ttl,
                        "no_restore": no_restore,
                        "gpu": gpu,
                    }))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let sess: SessionRecord = decode_response(resp).await?;
                if wait {
                    return wait_until_ready(&http, &base_url, &pod, timeout, cli.json).await;
                }
                if cli.json {
                    print_json(&sess);
                } else {
                    println!(
                        "started pod '{pod}' (session {}, state={})",
                        sess.colab_session_name,
                        sess.state.as_str()
                    );
                }
                Ok(EXIT_OK)
            }
            PodAction::Stop { pod, reason } => {
                let resp = http
                    .post(format!("{base_url}/api/v1/pods/{pod}/stop"))
                    .json(&json!({ "reason": reason }))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let sess: SessionRecord = decode_response(resp).await?;
                if cli.json {
                    print_json(&sess);
                } else {
                    println!("stopped pod '{pod}' ({:.1} credits spent)", sess.spent_cu);
                }
                Ok(EXIT_OK)
            }
            PodAction::Delete { pod } => {
                let resp = http
                    .delete(format!("{base_url}/api/v1/pods/{pod}"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let val: serde_json::Value = decode_response(resp).await?;
                if cli.json {
                    print_json(&val);
                } else {
                    println!("deleted pod '{pod}'");
                }
                Ok(EXIT_OK)
            }
        },

        Commands::Secret { action } => match action {
            SecretAction::Set { name, template } => {
                ensure_daemon_running(&http, &base_url, &paths).await?;
                let value = if std::io::stdin().is_terminal() {
                    rpassword::prompt_password("Secret value: ")
                        .map_err(|e| CliFailure::runtime(format!("failed reading secret: {e}")))?
                } else {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| CliFailure::runtime(format!("failed reading stdin: {e}")))?;
                    buf.trim_end_matches(&['\r', '\n'][..]).to_owned()
                };
                if value.is_empty() {
                    return Err(CliFailure::usage("secret value must not be empty"));
                }
                let body = if template.is_empty() {
                    json!({ "value": value })
                } else {
                    json!({ "value": value, "templates": template })
                };
                let resp = http
                    .put(format!("{base_url}/api/v1/secrets/{name}"))
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                decode_empty_response(resp).await?;
                if cli.json {
                    print_json(&json!({ "ok": true, "name": name }));
                } else {
                    println!("saved secret '{name}'");
                }
                Ok(EXIT_OK)
            }
            SecretAction::List => {
                ensure_daemon_running(&http, &base_url, &paths).await?;
                let resp = http
                    .get(format!("{base_url}/api/v1/secrets"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let list: Vec<SecretInfo> = decode_response(resp).await?;
                if cli.json {
                    print_json(&list);
                } else if list.is_empty() {
                    println!("no secrets stored");
                } else {
                    for s in list {
                        let used = if s.used_by.is_empty() {
                            "unused".to_owned()
                        } else {
                            s.used_by.join(",")
                        };
                        println!("{:<24} used_by={used}", s.name);
                    }
                }
                Ok(EXIT_OK)
            }
            SecretAction::Delete { name } => {
                ensure_daemon_running(&http, &base_url, &paths).await?;
                let resp = http
                    .delete(format!("{base_url}/api/v1/secrets/{name}"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                decode_empty_response(resp).await?;
                if cli.json {
                    print_json(&json!({ "ok": true, "deleted": name }));
                } else {
                    println!("deleted secret '{name}'");
                }
                Ok(EXIT_OK)
            }
        },

        Commands::Lease { action } => match action {
            LeaseAction::List => {
                let snap = fetch_status(&http, &base_url).await?;
                let leases: Vec<Lease> = if !snap.pods.is_empty() {
                    snap.pods.into_iter().flat_map(|p| p.leases).collect()
                } else {
                    snap.templates.into_iter().flat_map(|t| t.leases).collect()
                };
                if cli.json {
                    print_json(&leases);
                } else if leases.is_empty() {
                    println!("no active leases");
                } else {
                    for l in leases {
                        let target = if l.pod_id.is_empty() {
                            l.template_id.as_str()
                        } else {
                            l.pod_id.as_str()
                        };
                        println!(
                            "{}  pod={} owner={} expires={}",
                            l.id, target, l.owner, l.expires_at
                        );
                    }
                }
                Ok(EXIT_OK)
            }
            LeaseAction::Acquire {
                template,
                owner,
                ttl,
            } => {
                let resp = http
                    .post(format!("{base_url}/api/v1/leases"))
                    .json(&json!({
                        "template_id": template,
                        "owner": owner,
                        "ttl_secs": ttl,
                    }))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let lease: Lease = decode_response(resp).await?;
                if cli.json {
                    print_json(&lease);
                } else {
                    println!(
                        "acquired lease {} for {} (expires {})",
                        lease.id, lease.template_id, lease.expires_at
                    );
                }
                Ok(EXIT_OK)
            }
            LeaseAction::Release { lease_id } => {
                let resp = http
                    .delete(format!("{base_url}/api/v1/leases/{lease_id}"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let val: serde_json::Value = decode_response(resp).await?;
                if cli.json {
                    print_json(&val);
                } else {
                    println!("released lease {lease_id}");
                }
                Ok(EXIT_OK)
            }
        },

        Commands::Usage { refresh } => {
            let snap = if refresh {
                let resp = http
                    .post(format!("{base_url}/api/v1/usage/refresh"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                decode_response::<StatusSnapshot>(resp).await?
            } else {
                fetch_status(&http, &base_url).await?
            };
            if cli.json {
                print_json(&json!({
                    "balance_cu": snap.balance_cu,
                    "colab_rate_cu_h": snap.colab_rate_cu_h,
                    "usage_error": snap.usage_error,
                    "live_rate_cu_h": snap.live_rate_cu_h,
                    "today_spent_cu": snap.today_spent_cu,
                    "month_spent_cu": snap.month_spent_cu,
                    "forecast_hours": snap.forecast_hours,
                }));
            } else {
                let bal_str = snap
                    .balance_cu
                    .map(|b| format!("{b:.2} CU"))
                    .unwrap_or_else(|| "unavailable".to_owned());
                println!(
                    "Balance: {} | Live rate: {:.2} CU/h | Today: {:.2} CU | Month: {:.2} CU",
                    bal_str, snap.live_rate_cu_h, snap.today_spent_cu, snap.month_spent_cu
                );
                if let Some(ref err) = snap.usage_error {
                    println!("Colab usage error: {err}");
                }
            }
            Ok(EXIT_OK)
        }

        Commands::Limits { action } => match action {
            LimitsAction::Show => {
                let resp = http
                    .get(format!("{base_url}/api/v1/limits"))
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let lim: SpendingLimits = decode_response(resp).await?;
                if cli.json {
                    print_json(&lim);
                } else {
                    let monthly_str = lim
                        .monthly_limit_cu
                        .map(|m| format!("{m:.1}"))
                        .unwrap_or_else(|| "off".to_owned());
                    println!(
                        "min_balance_cu={:.1}, daily_limit_cu={:.1}, monthly_limit_cu={}, month_start_day={}",
                        lim.min_balance_cu, lim.daily_limit_cu, monthly_str, lim.month_start_day
                    );
                }
                Ok(EXIT_OK)
            }
            LimitsAction::Set {
                min_balance,
                daily_limit,
                monthly,
                month_start_day,
            } => {
                let cur: SpendingLimits = decode_response(
                    http.get(format!("{base_url}/api/v1/limits"))
                        .send()
                        .await
                        .map_err(|e| CliFailure::runtime(e.to_string()))?,
                )
                .await?;
                let monthly_limit_cu = match monthly {
                    None => cur.monthly_limit_cu,
                    Some(ref s) if s.trim().eq_ignore_ascii_case("off") => None,
                    Some(ref s) => {
                        let val: f64 = s.trim().parse().map_err(|_| {
                            CliFailure::usage(format!(
                                "invalid --monthly value '{s}': expected a positive number or 'off'"
                            ))
                        })?;
                        if val <= 0.0 {
                            return Err(CliFailure::usage("--monthly must be greater than 0"));
                        }
                        Some(val)
                    }
                };
                if let Some(d) = month_start_day
                    && !(1..=28).contains(&d)
                {
                    return Err(CliFailure::usage(
                        "--month-start-day must be between 1 and 28",
                    ));
                }
                let updated = SpendingLimits {
                    min_balance_cu: min_balance.unwrap_or(cur.min_balance_cu),
                    daily_limit_cu: daily_limit.unwrap_or(cur.daily_limit_cu),
                    monthly_limit_cu,
                    month_start_day: month_start_day.unwrap_or(cur.month_start_day),
                };
                let resp = http
                    .put(format!("{base_url}/api/v1/limits"))
                    .json(&updated)
                    .send()
                    .await
                    .map_err(|e| CliFailure::runtime(e.to_string()))?;
                let saved: SpendingLimits = decode_response(resp).await?;
                if cli.json {
                    print_json(&saved);
                } else {
                    let monthly_str = saved
                        .monthly_limit_cu
                        .map(|m| format!("{m:.1}"))
                        .unwrap_or_else(|| "off".to_owned());
                    println!(
                        "saved limits: min_balance_cu={:.1}, daily_limit_cu={:.1}, monthly_limit_cu={}, month_start_day={}",
                        saved.min_balance_cu,
                        saved.daily_limit_cu,
                        monthly_str,
                        saved.month_start_day
                    );
                }
                Ok(EXIT_OK)
            }
        },

        Commands::Ssh { template, cmd } => {
            let sess_name = format!("cm-{template}");
            // Each session has its own key, created at start and deleted
            // when the session ends.
            let key = paths.ssh_key_path(&sess_name);
            if !key.exists() {
                return Err(CliFailure::runtime(format!(
                    "no SSH key for '{template}': is it running? (start it with `cm up {template}`)"
                )));
            }
            let control = paths.ssh_control_path(&sess_name);
            let tunnel_alive = control.exists()
                && std::process::Command::new("ssh")
                    .arg("-S")
                    .arg(&control)
                    .args(["-O", "check", "root@colab-runtime"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
            let mut command = if tunnel_alive {
                // Colab allows one SSH session per runtime and the port tunnel
                // holds it: multiplex over the tunnel's master connection.
                let mut c = std::process::Command::new("ssh");
                c.arg("-S").arg(&control).args(["-o", "ControlMaster=no"]);
                if cmd.is_empty() {
                    c.arg("-t");
                }
                c.arg("root@colab-runtime");
                c.args(&cmd);
                c
            } else {
                let mut c = std::process::Command::new("colab");
                c.args(["ssh", "-s", &sess_name, "-i"]).arg(&key);
                if !cmd.is_empty() {
                    c.arg("--");
                    c.args(&cmd);
                }
                c
            };
            let status = command
                .status()
                .map_err(|e| CliFailure::runtime(format!("failed to invoke colab ssh: {e}")))?;
            Ok(status.code().unwrap_or(1) as u8)
        }

        Commands::Login { code } => {
            ensure_daemon_running(&http, &base_url, &paths).await?;
            let auth_code = match code {
                Some(c) => c,
                None => {
                    let resp = http
                        .post(format!("{base_url}/api/v1/auth/start"))
                        .send()
                        .await
                        .map_err(|e| CliFailure::runtime(e.to_string()))?;
                    let val: serde_json::Value = decode_response(resp).await?;
                    let url = val
                        .get("auth_url")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| CliFailure::runtime("missing auth_url from daemon"))?;
                    if cli.json {
                        print_json(&val);
                        return Ok(EXIT_OK);
                    }
                    println!("Open this URL in your browser:\n\n  {url}\n");
                    eprint!("Paste authorization code: ");
                    let mut line = String::new();
                    std::io::stdin()
                        .read_line(&mut line)
                        .map_err(|e| CliFailure::runtime(e.to_string()))?;
                    line.trim().to_owned()
                }
            };

            let resp = http
                .post(format!("{base_url}/api/v1/auth/complete"))
                .json(&json!({ "code": auth_code }))
                .send()
                .await
                .map_err(|e| CliFailure::runtime(e.to_string()))?;
            let val: serde_json::Value = decode_response(resp).await?;
            if cli.json {
                print_json(&val);
            } else {
                let email = val
                    .get("email")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Google Colab");
                let bal = val
                    .get("snapshot")
                    .and_then(|s| s.get("balance_cu"))
                    .and_then(|b| b.as_f64());
                match bal {
                    Some(b) => println!("Connected as {email} ({b:.1} CU available)."),
                    None => println!("Connected as {email}."),
                }
            }
            Ok(EXIT_OK)
        }

        Commands::Logout => {
            ensure_daemon_running(&http, &base_url, &paths).await?;
            let resp = http
                .post(format!("{base_url}/api/v1/auth/logout"))
                .send()
                .await
                .map_err(|e| CliFailure::runtime(e.to_string()))?;
            let val: serde_json::Value = decode_response(resp).await?;
            if cli.json {
                print_json(&val);
            } else {
                println!("Signed out from colab-manager.");
            }
            Ok(EXIT_OK)
        }

        Commands::Skill => {
            print!("{SKILL_MD}");
            Ok(EXIT_OK)
        }
    }
}

async fn daemon_healthy(http: &Client, base_url: &str) -> bool {
    http.get(format!("{base_url}/api/v1/health"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

/// Daemon log file kept above this size is rotated to `colab-managerd.log.1`.
const DAEMON_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Open `<data>/logs/colab-managerd.log` for append (rotating it once it is
/// large) and return two handles for the daemon's stdout and stderr.
fn open_daemon_log(paths: &AppPaths) -> std::io::Result<(std::fs::File, std::fs::File)> {
    std::fs::create_dir_all(&paths.logs_dir)?;
    let path = paths.logs_dir.join("colab-managerd.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > DAEMON_LOG_MAX_BYTES) {
        let _ = std::fs::rename(&path, paths.logs_dir.join("colab-managerd.log.1"));
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let err = file.try_clone()?;
    Ok((file, err))
}

async fn ensure_daemon_running(
    http: &Client,
    base_url: &str,
    paths: &AppPaths,
) -> Result<(), CliFailure> {
    if daemon_healthy(http, base_url).await {
        return Ok(());
    }
    let daemon_bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("colab-managerd")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| std::path::PathBuf::from("colab-managerd"));

    let (log_out, log_err) = open_daemon_log(paths)
        .map_err(|e| CliFailure::runtime(format!("failed to open daemon log: {e}")))?;
    let mut cmd = std::process::Command::new(&daemon_bin);
    cmd.args([
        "--host",
        &paths.daemon_host,
        "--port",
        &paths.daemon_port.to_string(),
    ])
    .stdin(Stdio::null())
    .stdout(log_out)
    .stderr(log_err);
    // Run the daemon in its own session so it outlives the terminal or tool
    // that started it (no SIGHUP / process-group kill reaches it).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.spawn().map_err(|e| {
        CliFailure::runtime(format!(
            "daemon is not running and failed to start {}: {e}",
            daemon_bin.display()
        ))
    })?;

    for _ in 0..30 {
        if daemon_healthy(http, base_url).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    Err(CliFailure::runtime(format!(
        "timed out waiting for colab-managerd at {base_url}"
    )))
}

async fn fetch_status(http: &Client, base_url: &str) -> Result<StatusSnapshot, CliFailure> {
    let resp = http
        .get(format!("{base_url}/api/v1/status"))
        .send()
        .await
        .map_err(|e| CliFailure::runtime(format!("daemon unreachable at {base_url}: {e}")))?;
    decode_response(resp).await
}

async fn wait_until_ready(
    http: &Client,
    base_url: &str,
    target: &str,
    timeout_secs: u64,
    json_mode: bool,
) -> Result<u8, CliFailure> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let snap = fetch_status(http, base_url).await?;
        let (label, tpl_id, endpoint, active_session, last_outcome, last_stop_reason) =
            if let Some(pv) = snap.pods.into_iter().find(|p| p.pod.id == target) {
                let ep = pv.endpoint_url();
                (
                    pv.pod.id,
                    pv.pod.template_id,
                    ep,
                    pv.active_session,
                    pv.last_outcome,
                    pv.last_stop_reason,
                )
            } else if let Some(tv) = snap.templates.into_iter().find(|t| t.template.id == target) {
                let ep = tv.template.endpoint_url();
                (
                    tv.template.name,
                    tv.template.id,
                    ep,
                    tv.active_session,
                    tv.last_outcome,
                    tv.last_stop_reason,
                )
            } else {
                return Err(CliFailure::usage(format!(
                    "pod or template '{target}' not found"
                )));
            };

        match active_session.as_ref() {
            Some(sess) if sess.state.is_running_or_ready() => {
                if json_mode {
                    print_json(&json!({
                        "ready": true,
                        "pod": if sess.pod_id.is_empty() { target } else { sess.pod_id.as_str() },
                        "template": tpl_id,
                        "endpoint": endpoint,
                        "session": sess,
                    }));
                } else if let Some(url) = endpoint {
                    println!("{label} ready at {url}");
                } else {
                    println!("{label} ready");
                }
                return Ok(EXIT_OK);
            }
            Some(sess) if sess.state == SessionState::Failed => {
                return Err(CliFailure::runtime(
                    sess.error_message
                        .clone()
                        .unwrap_or_else(|| "session failed".to_owned()),
                ));
            }
            Some(sess) if sess.state == SessionState::Lost => {
                return Err(CliFailure::runtime("session lost: ended by Colab"));
            }
            Some(_) => {}
            None => {
                return match last_outcome {
                    Some(SessionState::Lost) => {
                        Err(CliFailure::runtime("session lost: ended by Colab"))
                    }
                    Some(SessionState::Failed) => Err(CliFailure::runtime(
                        last_stop_reason.unwrap_or_else(|| "session failed".to_owned()),
                    )),
                    _ => Err(CliFailure::runtime(format!(
                        "no active session for '{target}'"
                    ))),
                };
            }
        }

        if Instant::now() >= deadline {
            return Err(CliFailure::timeout(format!(
                "timed out after {timeout_secs}s waiting for '{target}' to become ready"
            )));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn decode_empty_response(resp: reqwest::Response) -> Result<(), CliFailure> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| CliFailure::runtime(e.to_string()))?;
    if status.is_success() {
        return Ok(());
    }
    if status == StatusCode::PAYMENT_REQUIRED || text.contains("BUDGET_BLOCKED") {
        return Err(CliFailure::budget(text));
    }
    if status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND {
        return Err(CliFailure::usage(text));
    }
    Err(CliFailure::runtime(format!("HTTP {status}: {text}")))
}

async fn decode_response<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
) -> Result<T, CliFailure> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| CliFailure::runtime(e.to_string()))?;

    if status.is_success() {
        return serde_json::from_str(&text)
            .map_err(|e| CliFailure::runtime(format!("invalid JSON from daemon: {e}")));
    }

    if status == StatusCode::PAYMENT_REQUIRED || text.contains("BUDGET_BLOCKED") {
        return Err(CliFailure::budget(text));
    }
    if status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND {
        return Err(CliFailure::usage(text));
    }
    Err(CliFailure::runtime(format!("HTTP {status}: {text}")))
}

fn print_pod_status(pv: &PodView) {
    match &pv.active_session {
        Some(sess) => {
            let up = (chrono::Utc::now() - sess.started_at).num_seconds();
            let phase = sess
                .current_phase
                .map(|p| format!(" phase={}", p.as_str()))
                .unwrap_or_default();
            let addr = pv.endpoint_url().unwrap_or_else(|| "ssh".to_owned());
            println!(
                "  {:<18} {:<10} tpl={:<14} gpu={:<4} up={} spent={:.2}CU addr={}{}",
                pv.pod.id,
                sess.state.as_str(),
                pv.pod.template_id,
                sess.gpu.display_name(),
                format_duration_secs(up),
                sess.spent_cu,
                addr,
                phase
            );
        }
        None => {
            let mut extra = vec![format!("gpu={}", pv.pod.preferred_gpu.display_name())];
            if let Some(port) = pv.pod.local_port {
                extra.push(format!("port=:{port}"));
            }
            if let Some(bytes) = pv.last_backup_bytes {
                extra.push(format!("saved={}KB", (bytes / 1024).max(1)));
            }
            if let Some(outcome) = pv.last_outcome {
                let reason = pv
                    .last_stop_reason
                    .as_deref()
                    .map(|r| format!(" ({r})"))
                    .unwrap_or_default();
                extra.push(format!("last={}{reason}", outcome.as_str()));
            }
            let suffix = if extra.is_empty() {
                String::new()
            } else {
                format!(" [{}]", extra.join(", "))
            };
            println!(
                "  {:<18} off        tpl={:<14}{suffix}",
                pv.pod.id, pv.pod.template_id
            );
        }
    }
}

fn print_template_status(tv: &TemplateView) {
    match &tv.active_session {
        Some(sess) => {
            let up = (chrono::Utc::now() - sess.started_at).num_seconds();
            let phase = sess
                .current_phase
                .map(|p| format!(" phase={}", p.as_str()))
                .unwrap_or_default();
            let addr = tv
                .template
                .endpoint_url()
                .unwrap_or_else(|| "ssh".to_owned());
            println!(
                "  {:<16} {:<10} gpu={:<4} up={} spent={:.2}CU addr={}{}",
                tv.template.id,
                sess.state.as_str(),
                sess.gpu.display_name(),
                format_duration_secs(up),
                sess.spent_cu,
                addr,
                phase
            );
        }
        None => {
            if let Some(outcome) = tv.last_outcome {
                let reason = tv
                    .last_stop_reason
                    .as_deref()
                    .map(|r| format!(" ({r})"))
                    .unwrap_or_default();
                println!(
                    "  {:<16} off [last={}{reason}]",
                    tv.template.id,
                    outcome.as_str()
                );
            } else {
                println!("  {:<16} off", tv.template.id);
            }
        }
    }
}

fn print_json<T: serde::Serialize>(v: &T) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

struct TermSignals {
    #[cfg(unix)]
    sigterm: tokio::signal::unix::Signal,
    #[cfg(unix)]
    sigint: tokio::signal::unix::Signal,
}

impl TermSignals {
    fn new() -> Result<Self, CliFailure> {
        #[cfg(unix)]
        {
            let sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .map_err(|e| CliFailure::runtime(e.to_string()))?;
            let sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .map_err(|e| CliFailure::runtime(e.to_string()))?;
            Ok(Self { sigterm, sigint })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    async fn wait(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.sigterm.recv() => {}
                _ = self.sigint.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

async fn run_attach(
    http: &Client,
    base_url: &str,
    paths: &AppPaths,
    template: &str,
    down_on_exit: bool,
    ttl: u64,
    gpu: Option<&str>,
) -> Result<u8, CliFailure> {
    if ttl == 0 {
        return Err(CliFailure::usage("--ttl must be at least 1 second"));
    }
    ensure_daemon_running(http, base_url, paths).await?;
    let mut signals = TermSignals::new()?;

    let up_resp = http
        .post(format!("{base_url}/api/v1/sessions/{template}/up"))
        .json(&json!({ "initiator": "attach", "gpu": gpu }))
        .send()
        .await
        .map_err(|e| CliFailure::runtime(e.to_string()))?;
    if up_resp.status() != StatusCode::CONFLICT {
        let _: SessionRecord = decode_response(up_resp).await?;
    }

    let (session_id, endpoint_opt) = loop {
        let snap = fetch_status(http, base_url).await?;
        let (active_session, endpoint, last_outcome, last_stop_reason) =
            if let Some(pv) = snap.pods.into_iter().find(|p| p.pod.id == template) {
                let ep = pv.endpoint_url();
                (pv.active_session, ep, pv.last_outcome, pv.last_stop_reason)
            } else if let Some(tv) = snap
                .templates
                .into_iter()
                .find(|t| t.template.id == template)
            {
                let ep = tv.template.endpoint_url();
                (tv.active_session, ep, tv.last_outcome, tv.last_stop_reason)
            } else {
                return Err(CliFailure::usage(format!(
                    "pod or template '{template}' not found"
                )));
            };

        match active_session.as_ref() {
            Some(sess) if sess.state.is_running_or_ready() => {
                break (sess.id.clone(), endpoint);
            }
            Some(sess) if sess.state == SessionState::Failed => {
                return Err(CliFailure::runtime(
                    sess.error_message
                        .clone()
                        .unwrap_or_else(|| "session failed".to_owned()),
                ));
            }
            Some(sess) if sess.state == SessionState::Lost => {
                return Err(CliFailure::runtime("session lost: ended by Colab"));
            }
            Some(_) => {}
            None => {
                return match last_outcome {
                    Some(SessionState::Lost) => {
                        Err(CliFailure::runtime("session lost: ended by Colab"))
                    }
                    Some(SessionState::Failed) => Err(CliFailure::runtime(
                        last_stop_reason.unwrap_or_else(|| "session failed".to_owned()),
                    )),
                    _ => Err(CliFailure::runtime(format!(
                        "no active session for '{template}'"
                    ))),
                };
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = signals.wait() => return Ok(EXIT_OK),
        }
    };

    let endpoint = endpoint_opt.ok_or_else(|| {
        CliFailure::usage(format!(
            "template '{template}' does not declare contract.local_port"
        ))
    })?;

    let owner = format!("attach:{}", std::process::id());
    let lease_resp = http
        .post(format!("{base_url}/api/v1/leases"))
        .json(&json!({
            "template_id": template,
            "owner": owner,
            "ttl_secs": ttl,
        }))
        .send()
        .await
        .map_err(|e| CliFailure::runtime(e.to_string()))?;
    let lease: Lease = decode_response(lease_resp).await?;

    println!("{endpoint}");
    let _ = std::io::stdout().flush();

    let renew_interval = Duration::from_secs((ttl / 3).max(1));
    loop {
        let signalled = tokio::select! {
            _ = tokio::time::sleep(renew_interval) => false,
            _ = signals.wait() => true,
        };
        if signalled {
            break;
        }

        let renew_resp = http
            .post(format!("{base_url}/api/v1/leases/{}/renew", lease.id))
            .json(&json!({ "ttl_secs": ttl }))
            .send()
            .await;
        let renew_ok = match renew_resp {
            Ok(r) if r.status().is_success() => true,
            Ok(r) if r.status() == StatusCode::NOT_FOUND => {
                eprintln!("session lease '{}' ended or expired", lease.id);
                return Ok(1);
            }
            Ok(r) => {
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                eprintln!("lease renewal warning (HTTP {status}): {body}");
                false
            }
            Err(e) => {
                eprintln!("lease renewal warning: {e}");
                false
            }
        };

        let snap = match fetch_status(http, base_url).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("status check failed: {}", e.message);
                if !renew_ok {
                    return Ok(1);
                }
                continue;
            }
        };
        let (active_sess, last_stop_reason, last_outcome) =
            if let Some(pv) = snap.pods.into_iter().find(|p| p.pod.id == template) {
                (pv.active_session, pv.last_stop_reason, pv.last_outcome)
            } else if let Some(tv) = snap
                .templates
                .into_iter()
                .find(|t| t.template.id == template)
            {
                (tv.active_session, tv.last_stop_reason, tv.last_outcome)
            } else {
                (None, None, None)
            };
        let active_matches = match active_sess.as_ref() {
            Some(sess) => {
                sess.id == session_id
                    && !matches!(
                        sess.state,
                        SessionState::Stopped | SessionState::Failed | SessionState::Lost
                    )
            }
            None => false,
        };
        if !active_matches {
            let reason = last_stop_reason
                .or_else(|| last_outcome.map(|s| s.as_str().to_owned()))
                .unwrap_or_else(|| "session stopped".to_owned());
            eprintln!("session '{template}' is no longer active: {reason}");
            return Ok(1);
        }
    }

    let shutdown_http = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap_or_else(|_| http.clone());
    let _ = shutdown_http
        .delete(format!("{base_url}/api/v1/leases/{}", lease.id))
        .send()
        .await;

    if down_on_exit && let Ok(snap) = fetch_status(&shutdown_http, base_url).await {
        let target_state = if let Some(pv) = snap.pods.into_iter().find(|p| p.pod.id == template) {
            pv.active_session.map(|s| (s, pv.leases))
        } else {
            snap.templates
                .into_iter()
                .find(|t| t.template.id == template)
                .and_then(|tv| tv.active_session.map(|s| (s, tv.leases)))
        };
        if let Some((sess, leases)) = target_state {
            let has_other_lease = leases
                .iter()
                .any(|l| l.session_id == sess.id && l.id != lease.id);
            if !has_other_lease {
                let _ = shutdown_http
                    .post(format!("{base_url}/api/v1/sessions/{template}/down"))
                    .json(&json!({ "reason": "attach ended" }))
                    .send()
                    .await;
            }
        }
    }

    Ok(EXIT_OK)
}
