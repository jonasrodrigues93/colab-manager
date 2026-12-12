use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cm_core::{CmError, GpuTier, Result};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::timeout;

use crate::auth::{
    AuthMode, AuthStatus, CompletedOAuthLogin, PendingOAuthLogin, clear_managed_adc,
    finish_oauth_login, import_adc_json, probe_auth_status, start_oauth_login,
};
use crate::parser::{ColabAssignment, ColabUsage, parse_sessions_output, parse_usage_output};
use crate::token::TokenSource;
use crate::watchdog::{
    REMOTE_DIR, REMOTE_HEARTBEAT_REL, bootstrap_python_code, write_temp_heartbeat,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Deserialize)]
pub struct RuntimeProxyInfo {
    pub url: Option<String>,
    pub token: Option<String>,
}

/// Abstract Colab CLI + VM control surface (mockable for tests).
pub trait ColabClient: Send + Sync {
    fn colab_bin(&self) -> &Path;
    /// Global flags + env vars to pass when invoking `colab` externally (e.g. `ssh ProxyCommand`).
    fn colab_cli_auth_env(&self) -> (Vec<String>, Vec<(String, String)>);
    fn auth_status<'a>(&'a self) -> BoxFuture<'a, AuthStatus>;
    fn begin_login<'a>(
        &'a self,
        redirect_uri: Option<&'a str>,
    ) -> BoxFuture<'a, Result<PendingOAuthLogin>>;
    fn complete_login<'a>(
        &'a self,
        code: &'a str,
        code_verifier: &'a str,
        redirect_uri: &'a str,
    ) -> BoxFuture<'a, Result<CompletedOAuthLogin>>;
    fn import_credentials<'a>(
        &'a self,
        raw_json: &'a str,
    ) -> BoxFuture<'a, Result<CompletedOAuthLogin>>;
    fn logout<'a>(&'a self) -> BoxFuture<'a, Result<()>>;
    fn new_session<'a>(
        &'a self,
        session_name: &'a str,
        gpu: GpuTier,
        high_mem: bool,
    ) -> BoxFuture<'a, Result<String>>;
    fn stop_session<'a>(&'a self, session_name: &'a str) -> BoxFuture<'a, Result<()>>;
    fn exec_python<'a>(
        &'a self,
        session_name: &'a str,
        code: &'a str,
    ) -> BoxFuture<'a, Result<String>>;
    fn exec_bash<'a>(
        &'a self,
        session_name: &'a str,
        script: &'a str,
    ) -> BoxFuture<'a, Result<String>>;
    fn exec_bash_timeout<'a>(
        &'a self,
        session_name: &'a str,
        script: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<String>>;
    fn upload_file<'a>(
        &'a self,
        session_name: &'a str,
        local_path: &'a Path,
        remote_rel_path: &'a str,
    ) -> BoxFuture<'a, Result<()>>;
    fn download_file<'a>(
        &'a self,
        session_name: &'a str,
        remote_rel_path: &'a str,
        local_path: &'a Path,
    ) -> BoxFuture<'a, Result<()>>;
    fn list_sessions<'a>(&'a self) -> BoxFuture<'a, Result<Vec<ColabAssignment>>>;
    fn get_usage<'a>(&'a self) -> BoxFuture<'a, Result<ColabUsage>>;
    fn bootstrap_watchdog<'a>(
        &'a self,
        session_name: &'a str,
        endpoint: &'a str,
        timeout_secs: u64,
        check_secs: u64,
    ) -> BoxFuture<'a, Result<()>>;
    fn send_keepalive<'a>(
        &'a self,
        session_name: &'a str,
        endpoint: &'a str,
    ) -> BoxFuture<'a, Result<()>>;
    fn runtime_proxy_info<'a>(
        &'a self,
        session_name: &'a str,
    ) -> BoxFuture<'a, Result<Option<RuntimeProxyInfo>>>;
}

/// Production Colab client backed by `google-colab-cli`.
pub struct CliColabClient {
    colab_bin: PathBuf,
    sessions_file: PathBuf,
    adc_file: PathBuf,
    tokens: TokenSource,
    cmd_timeout: Duration,
}

impl CliColabClient {
    pub fn resolve(sessions_file: PathBuf, adc_file: PathBuf) -> Self {
        let colab_bin = std::env::var_os("COLAB_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(find_colab_bin);
        let tokens = TokenSource::new(&colab_bin, Some(adc_file.clone()));
        Self {
            colab_bin,
            sessions_file,
            adc_file,
            tokens,
            cmd_timeout: Duration::from_secs(180),
        }
    }

    async fn run_colab(
        &self,
        args: &[&str],
        stdin_data: Option<&str>,
        cmd_timeout: Duration,
    ) -> Result<String> {
        let mut cmd = Command::new(&self.colab_bin);
        let (auth_flags, env_vars) = self.colab_cli_auth_env();
        for f in &auth_flags {
            cmd.arg(f);
        }
        for (k, v) in &env_vars {
            cmd.env(k, v);
        }
        cmd.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin_data.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });

        let mut child = cmd.spawn().map_err(|e| {
            CmError::Colab(format!("failed to run {}: {e}", self.colab_bin.display()))
        })?;

        if let Some(data) = stdin_data
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin.write_all(data.as_bytes()).await?;
            stdin.shutdown().await?;
        }

        let output = timeout(cmd_timeout, child.wait_with_output())
            .await
            .map_err(|_| CmError::Colab(format!("colab {} timed out", args.join(" "))))??;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if !output.status.success() {
            let combined = format!("{stdout}\n{stderr}").trim().to_owned();
            return Err(CmError::Colab(format!(
                "colab {} failed ({}): {}",
                args.join(" "),
                output.status,
                combined
            )));
        }
        Ok(stdout)
    }

    fn read_endpoint_from_sessions_json(&self, session_name: &str) -> Result<String> {
        let raw = std::fs::read_to_string(&self.sessions_file).map_err(|e| {
            CmError::Colab(format!(
                "failed to read {}: {e}",
                self.sessions_file.display()
            ))
        })?;
        let map: serde_json::Value = serde_json::from_str(&raw)?;
        map.get(session_name)
            .and_then(|v| v.get("endpoint"))
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                CmError::Colab(format!(
                    "session '{session_name}' not found in {}",
                    self.sessions_file.display()
                ))
            })
    }
}

impl ColabClient for CliColabClient {
    fn colab_bin(&self) -> &Path {
        &self.colab_bin
    }

    fn colab_cli_auth_env(&self) -> (Vec<String>, Vec<(String, String)>) {
        if self.adc_file.exists() {
            (
                vec!["--auth=adc".to_owned()],
                vec![(
                    "GOOGLE_APPLICATION_CREDENTIALS".to_owned(),
                    self.adc_file.to_string_lossy().to_string(),
                )],
            )
        } else {
            (Vec::new(), Vec::new())
        }
    }

    fn auth_status<'a>(&'a self) -> BoxFuture<'a, AuthStatus> {
        Box::pin(async move { probe_auth_status(&self.colab_bin, &self.adc_file).await })
    }

    fn begin_login<'a>(
        &'a self,
        redirect_uri: Option<&'a str>,
    ) -> BoxFuture<'a, Result<PendingOAuthLogin>> {
        Box::pin(async move { start_oauth_login(&self.colab_bin, redirect_uri).await })
    }

    fn complete_login<'a>(
        &'a self,
        code: &'a str,
        code_verifier: &'a str,
        redirect_uri: &'a str,
    ) -> BoxFuture<'a, Result<CompletedOAuthLogin>> {
        Box::pin(async move {
            let res = finish_oauth_login(
                &self.colab_bin,
                &self.adc_file,
                code,
                code_verifier,
                redirect_uri,
            )
            .await?;
            self.tokens.clear_cache().await;
            Ok(res)
        })
    }

    fn import_credentials<'a>(
        &'a self,
        raw_json: &'a str,
    ) -> BoxFuture<'a, Result<CompletedOAuthLogin>> {
        Box::pin(async move {
            let res = import_adc_json(&self.colab_bin, &self.adc_file, raw_json).await?;
            self.tokens.clear_cache().await;
            Ok(res)
        })
    }

    fn logout<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            clear_managed_adc(&self.adc_file)?;
            self.tokens.clear_cache().await;
            Ok(())
        })
    }

    fn new_session<'a>(
        &'a self,
        session_name: &'a str,
        gpu: GpuTier,
        high_mem: bool,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let mut args = vec!["new", "-s", session_name];
            if let Some(flag) = gpu.colab_gpu_flag() {
                args.push("--gpu");
                args.push(flag);
            }
            if high_mem {
                args.push("--high-mem");
            }
            self.run_colab(&args, None, self.cmd_timeout).await?;
            self.read_endpoint_from_sessions_json(session_name)
        })
    }

    fn stop_session<'a>(&'a self, session_name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.run_colab(&["stop", "-s", session_name], None, self.cmd_timeout)
                .await?;
            Ok(())
        })
    }

    fn exec_python<'a>(
        &'a self,
        session_name: &'a str,
        code: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            self.run_colab(&["exec", "-s", session_name], Some(code), self.cmd_timeout)
                .await
        })
    }

    fn exec_bash<'a>(
        &'a self,
        session_name: &'a str,
        script: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        self.exec_bash_timeout(session_name, script, self.cmd_timeout)
    }

    fn exec_bash_timeout<'a>(
        &'a self,
        session_name: &'a str,
        script: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let payload = format!("%%bash\n{script}\n");
            self.run_colab(&["exec", "-s", session_name], Some(&payload), timeout)
                .await
        })
    }

    fn upload_file<'a>(
        &'a self,
        session_name: &'a str,
        local_path: &'a Path,
        remote_rel_path: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let local_str = local_path.to_string_lossy().to_string();
            self.run_colab(
                &["upload", "-s", session_name, &local_str, remote_rel_path],
                None,
                self.cmd_timeout,
            )
            .await?;
            Ok(())
        })
    }

    fn download_file<'a>(
        &'a self,
        session_name: &'a str,
        remote_rel_path: &'a str,
        local_path: &'a Path,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let local_str = local_path.to_string_lossy().to_string();
            self.run_colab(
                &["download", "-s", session_name, remote_rel_path, &local_str],
                None,
                Duration::from_secs(600),
            )
            .await?;
            Ok(())
        })
    }

    fn list_sessions<'a>(&'a self) -> BoxFuture<'a, Result<Vec<ColabAssignment>>> {
        Box::pin(async move {
            let status = self.auth_status().await;
            if !status.authenticated {
                return Err(CmError::Colab("Not signed in to Google Colab".to_owned()));
            }
            let out = if status.mode == AuthMode::GcloudAdc {
                self.run_colab(&["--auth=adc", "sessions"], None, self.cmd_timeout)
                    .await?
            } else {
                self.run_colab(&["sessions"], None, self.cmd_timeout).await?
            };
            Ok(parse_sessions_output(&out))
        })
    }

    fn get_usage<'a>(&'a self) -> BoxFuture<'a, Result<ColabUsage>> {
        Box::pin(async move {
            let status = self.auth_status().await;
            if !status.authenticated {
                return Err(CmError::Colab("Not signed in to Google Colab".to_owned()));
            }
            let out = if status.mode == AuthMode::GcloudAdc {
                self.run_colab(&["--auth=adc", "usage"], None, self.cmd_timeout)
                    .await?
            } else {
                self.run_colab(&["usage"], None, self.cmd_timeout).await?
            };
            parse_usage_output(&out)
        })
    }

    fn bootstrap_watchdog<'a>(
        &'a self,
        session_name: &'a str,
        endpoint: &'a str,
        timeout_secs: u64,
        check_secs: u64,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mkdir_py = format!("import os; os.makedirs({REMOTE_DIR:?}, exist_ok=True)");
            self.exec_python(session_name, &mkdir_py).await?;
            self.send_keepalive(session_name, endpoint).await?;
            let verify_py = format!(
                "import os; print('heartbeat_ok:', os.path.exists('{REMOTE_DIR}/heartbeat.json'))"
            );
            let check = self.exec_python(session_name, &verify_py).await?;
            if !check.contains("True") {
                return Err(CmError::Colab(
                    "heartbeat file did not land on VM where watchdog expects it".to_owned(),
                ));
            }
            let boot = bootstrap_python_code(timeout_secs, check_secs);
            self.exec_python(session_name, &boot).await?;
            Ok(())
        })
    }

    fn send_keepalive<'a>(
        &'a self,
        session_name: &'a str,
        endpoint: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let tok = self.tokens.get().await?;
            let path = write_temp_heartbeat(endpoint, &tok.token, tok.expires_at)?;
            let upload_res = self
                .upload_file(session_name, &path, REMOTE_HEARTBEAT_REL)
                .await;
            let _ = std::fs::remove_file(&path);
            upload_res
        })
    }

    fn runtime_proxy_info<'a>(
        &'a self,
        session_name: &'a str,
    ) -> BoxFuture<'a, Result<Option<RuntimeProxyInfo>>> {
        Box::pin(async move {
            let Ok(raw) = std::fs::read_to_string(&self.sessions_file) else {
                return Ok(None);
            };
            let json: serde_json::Value = serde_json::from_str(&raw)?;
            let Some(entry) = json.get(session_name) else {
                return Ok(None);
            };
            let proxy_val = entry
                .get("runtime_proxy_info")
                .or_else(|| entry.get("runtimeProxyInfo"));
            Ok(proxy_val.and_then(|v| serde_json::from_value(v.clone()).ok()))
        })
    }
}

pub fn find_colab_bin() -> PathBuf {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("colab");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let candidate = home.join(".local/bin/colab");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("colab")
}

/// Deterministic in-memory mock for unit and integration testing.
#[derive(Clone)]
pub struct MockColabClient {
    pub state: Arc<Mutex<MockState>>,
    bin: PathBuf,
}

pub struct MockState {
    pub authenticated: bool,
    pub email: Option<String>,
    pub balance_cu: f64,
    pub active: HashMap<String, ColabAssignment>,
    pub heartbeats: HashMap<String, usize>,
    pub fail_gpu: Vec<GpuTier>,
    pub step_delay: Duration,
    pub bash_outputs: std::collections::VecDeque<Result<String>>,
    pub recorded_bash: Vec<(String, Option<Duration>)>,
    pub recorded_uploads: Vec<(PathBuf, String)>,
    pub recorded_downloads: Vec<(String, PathBuf)>,
    pub call_log: Vec<String>,
    pub download_fixtures: HashMap<String, Vec<u8>>,
    pub download_error: Option<String>,
    pub fail_keepalive_sessions: std::collections::HashSet<String>,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            authenticated: true,
            email: Some("mock@example.com".to_owned()),
            balance_cu: 185.4,
            active: HashMap::new(),
            heartbeats: HashMap::new(),
            fail_gpu: Vec::new(),
            step_delay: Duration::from_millis(10),
            bash_outputs: std::collections::VecDeque::new(),
            recorded_bash: Vec::new(),
            recorded_uploads: Vec::new(),
            recorded_downloads: Vec::new(),
            call_log: Vec::new(),
            download_fixtures: HashMap::new(),
            download_error: None,
            fail_keepalive_sessions: std::collections::HashSet::new(),
        }
    }
}

impl Default for MockColabClient {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockState::default())),
            bin: PathBuf::from("colab"),
        }
    }
}

impl ColabClient for MockColabClient {
    fn colab_bin(&self) -> &Path {
        &self.bin
    }

    fn colab_cli_auth_env(&self) -> (Vec<String>, Vec<(String, String)>) {
        (Vec::new(), Vec::new())
    }

    fn auth_status<'a>(&'a self) -> BoxFuture<'a, AuthStatus> {
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            AuthStatus {
                authenticated: st.authenticated,
                mode: if st.authenticated {
                    AuthMode::ManagedAdc
                } else {
                    AuthMode::None
                },
                email: st.email.clone(),
                detail: None,
            }
        })
    }

    fn begin_login<'a>(
        &'a self,
        redirect_uri: Option<&'a str>,
    ) -> BoxFuture<'a, Result<PendingOAuthLogin>> {
        let uri = redirect_uri
            .unwrap_or("https://sdk.cloud.google.com/applicationdefaultauthcode.html")
            .to_owned();
        Box::pin(async move {
            Ok(PendingOAuthLogin {
                auth_url: "https://accounts.google.com/o/oauth2/auth?mock=1".to_owned(),
                state: "mock-state".to_owned(),
                code_verifier: "mock-verifier".to_owned(),
                redirect_uri: uri,
            })
        })
    }

    fn complete_login<'a>(
        &'a self,
        code: &'a str,
        _code_verifier: &'a str,
        _redirect_uri: &'a str,
    ) -> BoxFuture<'a, Result<CompletedOAuthLogin>> {
        Box::pin(async move {
            if code.trim().is_empty() {
                return Err(CmError::Validation("empty code".to_owned()));
            }
            let mut st = self.state.lock().unwrap();
            st.authenticated = true;
            st.email = Some("mock@example.com".to_owned());
            Ok(CompletedOAuthLogin {
                email: st.email.clone(),
                saved_adc_path: PathBuf::from("/tmp/mock-adc.json"),
            })
        })
    }

    fn import_credentials<'a>(
        &'a self,
        raw_json: &'a str,
    ) -> BoxFuture<'a, Result<CompletedOAuthLogin>> {
        Box::pin(async move {
            if raw_json.trim().is_empty() {
                return Err(CmError::Validation("empty json".to_owned()));
            }
            let mut st = self.state.lock().unwrap();
            st.authenticated = true;
            st.email = Some("mock@example.com".to_owned());
            Ok(CompletedOAuthLogin {
                email: st.email.clone(),
                saved_adc_path: PathBuf::from("/tmp/mock-adc.json"),
            })
        })
    }

    fn logout<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.authenticated = false;
            st.email = None;
            Ok(())
        })
    }

    fn new_session<'a>(
        &'a self,
        session_name: &'a str,
        gpu: GpuTier,
        _high_mem: bool,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let delay = self.state.lock().unwrap().step_delay;
            tokio::time::sleep(delay).await;
            let mut st = self.state.lock().unwrap();
            if st.fail_gpu.contains(&gpu) {
                return Err(CmError::Colab(format!(
                    "no capacity for {}",
                    gpu.display_name()
                )));
            }
            let endpoint = format!("m-s-mock-{}", uuid::Uuid::new_v4().simple());
            st.active.insert(
                session_name.to_owned(),
                ColabAssignment {
                    name: session_name.to_owned(),
                    endpoint: endpoint.clone(),
                    hardware: gpu.display_name().to_owned(),
                    shape: "Standard".to_owned(),
                    variant: if gpu == GpuTier::Cpu {
                        "DEFAULT".to_owned()
                    } else {
                        "GPU".to_owned()
                    },
                    status: Some("IDLE".to_owned()),
                },
            );
            Ok(endpoint)
        })
    }

    fn stop_session<'a>(&'a self, session_name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.active.remove(session_name);
            Ok(())
        })
    }

    fn exec_python<'a>(
        &'a self,
        _session_name: &'a str,
        _code: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { Ok("True\n".to_owned()) })
    }

    fn exec_bash<'a>(
        &'a self,
        session_name: &'a str,
        script: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        self.exec_bash_timeout(session_name, script, Duration::from_secs(180))
    }

    fn exec_bash_timeout<'a>(
        &'a self,
        _session_name: &'a str,
        script: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.recorded_bash.push((script.to_owned(), Some(timeout)));
            if script.contains("/content/cm/start.sh") {
                st.call_log.push("bash:start".to_owned());
            } else if script.contains("/content/cm/install.sh") {
                st.call_log.push("bash:install".to_owned());
            } else if script.contains("userdata.tar.gz") {
                st.call_log.push("bash:userdata".to_owned());
            } else {
                st.call_log.push("bash:other".to_owned());
            }
            if let Some(next) = st.bash_outputs.pop_front() {
                return next;
            }
            if script.contains("__CM_EXIT=") {
                Ok("__CM_EXIT=0\n".to_owned())
            } else if script.contains("__CM_RESTORE=ok") {
                Ok("__CM_RESTORE=ok\n".to_owned())
            } else if script.contains("__CM_BACKUP=") {
                Ok("__CM_BACKUP=empty\n".to_owned())
            } else {
                Ok("ok\n".to_owned())
            }
        })
    }

    fn upload_file<'a>(
        &'a self,
        _session_name: &'a str,
        local_path: &'a Path,
        remote_rel_path: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.recorded_uploads
                .push((local_path.to_path_buf(), remote_rel_path.to_owned()));
            st.call_log.push(format!("upload:{remote_rel_path}"));
            Ok(())
        })
    }

    fn download_file<'a>(
        &'a self,
        _session_name: &'a str,
        remote_rel_path: &'a str,
        local_path: &'a Path,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (bytes, err) = {
                let mut st = self.state.lock().unwrap();
                st.recorded_downloads
                    .push((remote_rel_path.to_owned(), local_path.to_path_buf()));
                st.call_log.push(format!("download:{remote_rel_path}"));
                (
                    st.download_fixtures.get(remote_rel_path).cloned(),
                    st.download_error.clone(),
                )
            };
            if let Some(msg) = err {
                return Err(CmError::Colab(msg));
            }
            if let Some(parent) = local_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let data = bytes.unwrap_or_else(|| vec![0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00]);
            std::fs::write(local_path, data)?;
            Ok(())
        })
    }

    fn list_sessions<'a>(&'a self) -> BoxFuture<'a, Result<Vec<ColabAssignment>>> {
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            Ok(st.active.values().cloned().collect())
        })
    }

    fn get_usage<'a>(&'a self) -> BoxFuture<'a, Result<ColabUsage>> {
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            if !st.authenticated {
                return Err(CmError::Colab("Not signed in to Google Colab".to_owned()));
            }
            Ok(ColabUsage {
                balance_cu: st.balance_cu,
                rate_cu_h: 0.0,
                assignments_count: st.active.len() as u32,
            })
        })
    }

    fn bootstrap_watchdog<'a>(
        &'a self,
        session_name: &'a str,
        _endpoint: &'a str,
        _timeout_secs: u64,
        _check_secs: u64,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            *st.heartbeats.entry(session_name.to_owned()).or_insert(0) += 1;
            Ok(())
        })
    }

    fn send_keepalive<'a>(
        &'a self,
        session_name: &'a str,
        _endpoint: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            if st.fail_keepalive_sessions.contains(session_name) {
                return Err(CmError::Colab("mock keepalive failure".to_owned()));
            }
            *st.heartbeats.entry(session_name.to_owned()).or_insert(0) += 1;
            Ok(())
        })
    }

    fn runtime_proxy_info<'a>(
        &'a self,
        _session_name: &'a str,
    ) -> BoxFuture<'a, Result<Option<RuntimeProxyInfo>>> {
        Box::pin(async move { Ok(None) })
    }
}
