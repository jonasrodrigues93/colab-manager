use std::path::PathBuf;

/// Filesystem paths and bind address configuration for `colab-manager`.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub templates_dir: PathBuf,
    pub data_dir: PathBuf,
    pub userdata_dir: PathBuf,
    pub db_path: PathBuf,
    pub logs_dir: PathBuf,
    pub colab_adc_file: PathBuf,
    pub colab_sessions_file: PathBuf,
    pub daemon_host: String,
    pub daemon_port: u16,
    /// Inclusive range pod bridges must use (`CM_PORT_RANGE=18000-18019`).
    /// `None` keeps the template's port, bumped to the next free one.
    pub pod_port_range: Option<(u16, u16)>,
}

/// Parse `START-END` (inclusive, START <= END).
pub fn parse_port_range(raw: &str) -> Option<(u16, u16)> {
    let (a, b) = raw.trim().split_once('-')?;
    let (a, b) = (a.trim().parse::<u16>().ok()?, b.trim().parse::<u16>().ok()?);
    (a > 0 && a <= b).then_some((a, b))
}

impl AppPaths {
    /// Resolve standard XDG / home directories with environment overrides.
    pub fn resolve() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));

        let config_dir = std::env::var_os("CM_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config/colab-manager"));

        let data_dir = std::env::var_os("CM_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share/colab-manager"));

        let colab_sessions_file = std::env::var_os("COLAB_CLI_SESSIONS_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config/colab-cli/sessions.json"));

        let daemon_host = std::env::var("CM_HOST")
            .or_else(|_| std::env::var("HOST"))
            .unwrap_or_else(|_| "127.0.0.1".to_owned());

        let daemon_port = std::env::var("CM_PORT")
            .or_else(|_| std::env::var("PORT"))
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(3840);

        let pod_port_range = std::env::var("CM_PORT_RANGE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| {
                let parsed = parse_port_range(&s);
                if parsed.is_none() {
                    eprintln!("ignoring invalid CM_PORT_RANGE={s:?} (expected START-END)");
                }
                parsed
            });

        Self {
            templates_dir: config_dir.join("templates"),
            userdata_dir: data_dir.join("userdata"),
            db_path: data_dir.join("state.db"),
            logs_dir: data_dir.join("logs"),
            colab_adc_file: config_dir.join("colab-adc.json"),
            config_dir,
            data_dir,
            colab_sessions_file,
            daemon_host,
            daemon_port,
            pod_port_range,
        }
    }

    /// Ensure all required configuration and data directories exist.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.config_dir)?;
        std::fs::create_dir_all(&self.templates_dir)?;
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(&self.userdata_dir)?;
        std::fs::create_dir_all(&self.logs_dir)?;
        Ok(())
    }

    /// Directory holding a session's SSH material: its key pair and the
    /// tunnel's control socket. Removed when the session ends.
    pub fn session_ssh_dir(&self, colab_session_name: &str) -> PathBuf {
        self.data_dir.join("ssh").join(colab_session_name)
    }

    /// Private key of a session, used for `colab ssh` (tunnel and `cm ssh`).
    /// Its `.pub` is sent to Colab; it never touches the user's ~/.ssh.
    pub fn ssh_key_path(&self, colab_session_name: &str) -> PathBuf {
        self.session_ssh_dir(colab_session_name).join("id_ed25519")
    }

    /// SSH control socket of a session's tunnel. Colab allows one SSH
    /// connection per runtime, so `cm ssh` multiplexes over the tunnel's.
    pub fn ssh_control_path(&self, colab_session_name: &str) -> PathBuf {
        self.session_ssh_dir(colab_session_name)
            .join("control.sock")
    }

    /// Create a fresh key pair for a session (ed25519, no passphrase, mode
    /// 0600, directory 0700), replacing any leftover one. Returns the
    /// private key path.
    pub fn create_session_ssh_key(&self, colab_session_name: &str) -> crate::Result<PathBuf> {
        let dir = self.session_ssh_dir(colab_session_name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let key = self.ssh_key_path(colab_session_name);
        let out = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C"])
            .arg(format!("colab-manager:{colab_session_name}"))
            .arg("-f")
            .arg(&key)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| crate::CmError::Bridge(format!("failed to run ssh-keygen: {e}")))?;
        if !out.status.success() {
            return Err(crate::CmError::Bridge(format!(
                "ssh-keygen failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(key)
    }

    /// Delete a session's key pair and control socket.
    pub fn remove_session_ssh_key(&self, colab_session_name: &str) {
        let _ = std::fs::remove_dir_all(self.session_ssh_dir(colab_session_name));
    }

    /// URL a local client uses to reach the daemon. A wildcard listen
    /// address (`0.0.0.0`, `::`) is reached through loopback.
    pub fn daemon_base_url(&self) -> String {
        let host = match self.daemon_host.as_str() {
            "0.0.0.0" | "" => "127.0.0.1",
            "::" | "[::]" => "[::1]",
            h => h,
        };
        format!("http://{}:{}", host, self.daemon_port)
    }
}

#[cfg(test)]
mod tests {
    use super::parse_port_range;

    #[test]
    fn parses_port_ranges() {
        assert_eq!(parse_port_range("18000-18019"), Some((18000, 18019)));
        assert_eq!(parse_port_range(" 9000 - 9000 "), Some((9000, 9000)));
        assert_eq!(parse_port_range("18019-18000"), None);
        assert_eq!(parse_port_range("0-10"), None);
        assert_eq!(parse_port_range("18000"), None);
        assert_eq!(parse_port_range("a-b"), None);
    }
}
