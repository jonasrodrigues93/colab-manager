use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use cm_core::secrets::redact_credentials;
use cm_core::{CmError, Result};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tracing::{info, warn};

/// Active SSH `-L` tunnel backed by `colab ssh --proxy-mode`.
pub struct SshTunnel {
    pub tunnel_port: u16,
    child: Child,
    control_path: std::path::PathBuf,
}

impl SshTunnel {
    pub async fn start(
        colab_bin: &Path,
        auth_flags: &[String],
        env_vars: &[(String, String)],
        session_name: &str,
        vm_port: u16,
        identity: &Path,
        control_path: &Path,
    ) -> Result<Self> {
        // A stale socket from a previous daemon would make ssh refuse to bind.
        let _ = std::fs::remove_file(control_path);
        let tunnel_port = free_local_port()?;
        let identity_pub = identity.with_extension("pub");
        let mut parts = vec![shell_quote(&colab_bin.to_string_lossy())];
        for f in auth_flags {
            parts.push(shell_quote(f));
        }
        parts.push("ssh".to_owned());
        parts.push("--proxy-mode".to_owned());
        // The tunnel is the only SSH client of the runtime (`cm ssh` goes
        // through its control socket): drop any stale session Colab still
        // holds, e.g. from a daemon that was restarted.
        parts.push("--force".to_owned());
        parts.push("-i".to_owned());
        parts.push(shell_quote(&identity_pub.to_string_lossy()));
        parts.push("-s".to_owned());
        parts.push(shell_quote(session_name));
        let proxy_cmd = parts.join(" ");
        let forward = format!("127.0.0.1:{tunnel_port}:127.0.0.1:{vm_port}");

        info!(
            session = session_name,
            tunnel_port, vm_port, "starting colab ssh port-forward tunnel"
        );

        let mut cmd = Command::new("ssh");
        for (k, v) in env_vars {
            cmd.env(k, v);
        }
        cmd.arg("-i").arg(identity);
        // Master connection: `cm ssh` reuses it (Colab allows one SSH session).
        cmd.arg("-o").arg("ControlMaster=yes");
        cmd.arg("-o")
            .arg(format!("ControlPath={}", control_path.display()));
        cmd.args([
            "-N",
            "-o",
            "BatchMode=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ServerAliveInterval=30",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "LogLevel=ERROR",
            "-o",
            &format!("ProxyCommand={proxy_cmd}"),
            "-L",
            &forward,
            "root@colab-runtime",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        // kill_on_drop does not run when the daemon process exits: have the
        // kernel stop ssh when its parent dies, so no orphan keeps the
        // runtime's single SSH slot.
        #[cfg(target_os = "linux")]
        // SAFETY: prctl is async-signal-safe and touches no Rust state.
        unsafe {
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| CmError::Bridge(format!("failed to spawn ssh tunnel: {e}")))?;

        let addr: SocketAddr = ([127, 0, 0, 1], tunnel_port).into();
        for _ in 0..40 {
            if let Ok(Some(status)) = child.try_wait() {
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    use tokio::io::AsyncReadExt;
                    let _ = err.read_to_string(&mut stderr).await;
                }
                let detail = redact_credentials(stderr.trim());
                return Err(CmError::Bridge(format!(
                    "ssh tunnel exited prematurely ({status}){}{}",
                    if detail.is_empty() { "" } else { ": " },
                    detail
                )));
            }
            if TcpStream::connect(addr).await.is_ok() {
                return Ok(Self {
                    tunnel_port,
                    child,
                    control_path: control_path.to_path_buf(),
                });
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }

        let _ = child.kill().await;
        Err(CmError::Bridge(format!(
            "timed out waiting for ssh tunnel on port {tunnel_port}"
        )))
    }

    pub fn upstream_addr(&self) -> SocketAddr {
        ([127, 0, 0, 1], self.tunnel_port).into()
    }

    pub async fn stop(mut self) {
        if let Err(e) = self.child.kill().await {
            warn!("failed to kill ssh tunnel: {e}");
        }
        // A killed master leaves its control socket behind.
        let _ = std::fs::remove_file(&self.control_path);
    }
}

pub fn free_local_port() -> Result<u16> {
    let l = StdTcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}
