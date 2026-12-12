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

    pub fn daemon_base_url(&self) -> String {
        format!("http://{}:{}", self.daemon_host, self.daemon_port)
    }
}
