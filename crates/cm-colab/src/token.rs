use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cm_core::{CmError, Result};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::Mutex;

pub const COLAB_SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/colaboratory",
    "https://www.googleapis.com/auth/userinfo.email",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchdogToken {
    pub token: String,
    pub expires_at: f64,
}

/// Mints short-lived access tokens scoped strictly to `colaboratory` + `userinfo.email`
/// via the installed `google-colab-cli` Python environment.
#[derive(Clone)]
pub struct TokenSource {
    colab_python: PathBuf,
    adc_file: Option<PathBuf>,
    cached: Arc<Mutex<Option<WatchdogToken>>>,
}

impl TokenSource {
    pub fn new(colab_bin: &PathBuf, adc_file: Option<PathBuf>) -> Self {
        let colab_python = resolve_colab_python(colab_bin);
        Self {
            colab_python,
            adc_file,
            cached: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn clear_cache(&self) {
        *self.cached.lock().await = None;
    }

    pub async fn get(&self) -> Result<WatchdogToken> {
        let mut guard = self.cached.lock().await;
        let now = now_unix_secs();
        if let Some(tok) = guard.as_ref()
            && tok.expires_at - now > 600.0
        {
            return Ok(tok.clone());
        }

        let minted = self.mint_via_python().await?;
        *guard = Some(minted.clone());
        Ok(minted)
    }

    async fn mint_via_python(&self) -> Result<WatchdogToken> {
        let script = r#"
import json, os
from datetime import timezone
from colab_cli.auth import AuthProvider, get_credentials
from google.auth.transport.requests import Request
from google.oauth2.credentials import Credentials

SCOPES = [
    "https://www.googleapis.com/auth/colaboratory",
    "https://www.googleapis.com/auth/userinfo.email",
]
adc_path = os.environ.get("CM_MANAGED_ADC_FILE")
if adc_path and os.path.exists(adc_path):
    with open(adc_path) as f:
        info = json.load(f)
    base = Credentials.from_authorized_user_info(info)
else:
    base = get_credentials().credentials

creds = Credentials(
    token=None,
    refresh_token=base.refresh_token,
    token_uri=base.token_uri or "https://oauth2.googleapis.com/token",
    client_id=base.client_id,
    client_secret=base.client_secret,
    scopes=SCOPES,
)
creds.refresh(Request())
exp = 0.0
if creds.expiry:
    dt = creds.expiry if creds.expiry.tzinfo else creds.expiry.replace(tzinfo=timezone.utc)
    exp = dt.timestamp()
print(json.dumps({"token": creds.token, "expires_at": exp}))
"#;

        let mut cmd = Command::new(&self.colab_python);
        cmd.arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(ref adc) = self.adc_file {
            cmd.env("CM_MANAGED_ADC_FILE", adc);
        }

        let out = cmd.output().await.map_err(|e| {
            CmError::Colab(format!(
                "failed to launch colab python {}: {e}",
                self.colab_python.display()
            ))
        })?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(CmError::Colab(format!(
                "failed to mint scoped watchdog token: {stderr}"
            )));
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        let tok: WatchdogToken = serde_json::from_str(stdout.trim())
            .map_err(|e| CmError::Colab(format!("invalid token helper JSON: {e} ({stdout})")))?;
        Ok(tok)
    }
}

/// Resolve the Python interpreter from `COLAB_PYTHON`, the shebang of `colab`,
/// or a sibling `python` next to the canonical `colab` binary.
pub fn resolve_colab_python(colab_bin: &PathBuf) -> PathBuf {
    if let Some(p) = std::env::var_os("COLAB_PYTHON") {
        return PathBuf::from(p);
    }

    let resolved_bin = if colab_bin.is_file() {
        colab_bin.clone()
    } else if let Some(path_var) = std::env::var_os("PATH") {
        std::env::split_paths(&path_var)
            .map(|d| d.join(colab_bin))
            .find(|p| p.is_file())
            .unwrap_or_else(|| colab_bin.clone())
    } else {
        colab_bin.clone()
    };

    if let Ok(content) = std::fs::read_to_string(&resolved_bin)
        && let Some(first_line) = content.lines().next()
        && let Some(shebang) = first_line.strip_prefix("#!")
    {
        let candidate = shebang.split_whitespace().next().unwrap_or("");
        if !candidate.is_empty() && candidate != "/usr/bin/env" {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return p;
            }
        }
    }

    if let Ok(canon) = std::fs::canonicalize(&resolved_bin)
        && let Some(parent) = canon.parent()
    {
        for name in ["python", "python3"] {
            let sibling = parent.join(name);
            if sibling.is_file() {
                return sibling;
            }
        }
    }

    PathBuf::from("python3")
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::find_colab_bin;

    #[test]
    fn resolves_colab_python_from_path() {
        let bin = find_colab_bin();
        if bin.is_file() {
            let py = resolve_colab_python(&bin);
            assert!(
                py.is_file(),
                "expected resolved colab python to be an existing file, got {}",
                py.display()
            );
            assert_ne!(
                py,
                PathBuf::from("python3"),
                "should resolve colab's dedicated python instead of bare system python3"
            );
        }
    }
}
