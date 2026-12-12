use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use cm_core::{CmError, Result};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::token::resolve_colab_python;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    ManagedAdc,
    Keyring,
    GcloudAdc,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthStatus {
    pub authenticated: bool,
    pub mode: AuthMode,
    pub email: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingOAuthLogin {
    pub auth_url: String,
    pub state: String,
    pub code_verifier: String,
    pub redirect_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletedOAuthLogin {
    pub email: Option<String>,
    pub saved_adc_path: PathBuf,
}

/// Inspect available Colab credentials without triggering an interactive prompt.
pub async fn probe_auth_status(colab_bin: &Path, adc_file: &Path) -> AuthStatus {
    if adc_file.exists() {
        let email = read_adc_email(colab_bin, adc_file).await.ok().flatten();
        return AuthStatus {
            authenticated: true,
            mode: AuthMode::ManagedAdc,
            email,
            detail: None,
        };
    }

    let python = resolve_colab_python(&colab_bin.to_path_buf());
    let script = r#"
import json, os
from colab_cli import auth as cauth

mode = "none"
email = None

try:
    tok = cauth._get_token_from_keyring()
    if tok:
        mode = "keyring"
except Exception:
    pass

if mode == "none" and os.path.exists(cauth.LEGACY_TOKEN_PATH):
    mode = "keyring"

if mode == "none":
    try:
        import google.auth
        from google.auth import compute_engine
        creds, _ = google.auth.default(scopes=list(cauth.PUBLIC_SCOPES))
        if creds is not None and not isinstance(creds, compute_engine.Credentials):
            mode = "gcloud_adc"
    except Exception:
        pass

print(json.dumps({"mode": mode, "email": email}))
"#;

    let out = Command::new(&python)
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;

    match out {
        Ok(o) if o.status.success() => {
            let txt = String::from_utf8_lossy(&o.stdout);
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(txt.trim()) {
                let mode = match v.get("mode").and_then(|m| m.as_str()) {
                    Some("keyring") => AuthMode::Keyring,
                    Some("gcloud_adc") => AuthMode::GcloudAdc,
                    _ => AuthMode::None,
                };
                let email = v
                    .get("email")
                    .and_then(|e| e.as_str())
                    .map(ToOwned::to_owned);
                return AuthStatus {
                    authenticated: mode != AuthMode::None,
                    mode,
                    email,
                    detail: None,
                };
            }
            AuthStatus {
                authenticated: false,
                mode: AuthMode::None,
                email: None,
                detail: None,
            }
        }
        Ok(o) => AuthStatus {
            authenticated: false,
            mode: AuthMode::None,
            email: None,
            detail: Some(String::from_utf8_lossy(&o.stderr).trim().to_owned()),
        },
        Err(e) => AuthStatus {
            authenticated: false,
            mode: AuthMode::None,
            email: None,
            detail: Some(e.to_string()),
        },
    }
}

/// Start Google OAuth2 flow.
/// When `redirect_uri` is `Some(...)` (e.g. `http://127.0.0.1:3840/auth/callback`),
/// Google redirects straight back to our web server with zero code copy-paste.
/// When `None`, uses Google's remote copy-paste landing page (for headless CLI).
pub async fn start_oauth_login(
    colab_bin: &Path,
    redirect_uri: Option<&str>,
) -> Result<PendingOAuthLogin> {
    let python = resolve_colab_python(&colab_bin.to_path_buf());
    let script = r#"
import json, os
from importlib import resources
from google_auth_oauthlib.flow import InstalledAppFlow
from colab_cli.auth import PUBLIC_SCOPES, REMOTE_REDIRECT_URI

redirect_uri = os.environ.get("CM_REDIRECT_URI", "").strip()
config_path = os.path.expanduser("~/.colab-cli-oauth-config.json")
if os.path.exists(config_path):
    with open(config_path) as f:
        client_config = json.load(f)
else:
    client_config = json.loads(resources.files("colab_cli").joinpath("oauth_config.json").read_text())

flow = InstalledAppFlow.from_client_config(client_config, PUBLIC_SCOPES)
if redirect_uri:
    flow.redirect_uri = redirect_uri
    auth_url, state = flow.authorization_url(prompt="consent", access_type="offline")
else:
    flow.redirect_uri = REMOTE_REDIRECT_URI
    auth_url, state = flow.authorization_url(prompt="consent", token_usage="remote")

print(json.dumps({
    "auth_url": auth_url,
    "state": state,
    "code_verifier": flow.code_verifier or "",
    "redirect_uri": flow.redirect_uri,
}))
"#;

    let mut cmd = Command::new(&python);
    cmd.arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(uri) = redirect_uri {
        cmd.env("CM_REDIRECT_URI", uri);
    }

    let out = cmd
        .output()
        .await
        .map_err(|e| CmError::Colab(format!("failed to start Google Sign-In flow: {e}")))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(CmError::Colab(format!(
            "failed to build Google Sign-In URL: {err}"
        )));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim())
        .map_err(|e| CmError::Colab(format!("invalid OAuth start JSON: {e} ({stdout})")))
}

/// Exchange an authorization code + PKCE verifier for credentials and save
/// an authorized-user ADC JSON file at `adc_file` (plus best-effort keyring save).
pub async fn finish_oauth_login(
    colab_bin: &Path,
    adc_file: &Path,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> Result<CompletedOAuthLogin> {
    let trimmed_code = code.trim();
    if trimmed_code.is_empty() {
        return Err(CmError::Validation(
            "authorization code cannot be empty".to_owned(),
        ));
    }

    let python = resolve_colab_python(&colab_bin.to_path_buf());
    let script = r#"
import json, os
import urllib.request
from importlib import resources
from google_auth_oauthlib.flow import InstalledAppFlow
from colab_cli.auth import PUBLIC_SCOPES, REMOTE_REDIRECT_URI, _save_token_to_keyring

code = os.environ["CM_OAUTH_CODE"]
verifier = os.environ.get("CM_OAUTH_VERIFIER", "")
redirect_uri = os.environ.get("CM_REDIRECT_URI", "").strip() or REMOTE_REDIRECT_URI

config_path = os.path.expanduser("~/.colab-cli-oauth-config.json")
if os.path.exists(config_path):
    with open(config_path) as f:
        client_config = json.load(f)
else:
    client_config = json.loads(resources.files("colab_cli").joinpath("oauth_config.json").read_text())

flow = InstalledAppFlow.from_client_config(client_config, PUBLIC_SCOPES)
flow.redirect_uri = redirect_uri
if verifier:
    flow.code_verifier = verifier
flow.oauth2session.scope = None
token = flow.fetch_token(code=code)
flow.oauth2session.scope = token.get("scope")
creds = flow.credentials

email = None
try:
    req = urllib.request.Request(
        "https://www.googleapis.com/oauth2/v2/userinfo",
        headers={"Authorization": f"Bearer {creds.token}"},
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        info = json.loads(resp.read().decode())
        email = info.get("email")
except Exception:
    pass

adc_payload = {
    "type": "authorized_user",
    "client_id": creds.client_id,
    "client_secret": creds.client_secret,
    "refresh_token": creds.refresh_token,
    "scopes": list(creds.scopes or PUBLIC_SCOPES),
}

try:
    _save_token_to_keyring(creds.to_json())
except Exception:
    pass

print(json.dumps({"adc": adc_payload, "email": email}))
"#;

    let out = Command::new(&python)
        .arg("-c")
        .arg(script)
        .env("CM_OAUTH_CODE", trimmed_code)
        .env("CM_OAUTH_VERIFIER", code_verifier)
        .env("CM_REDIRECT_URI", redirect_uri)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| CmError::Colab(format!("failed to exchange authorization code: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(CmError::Colab(format!(
            "Google rejected the authorization code: {stderr}"
        )));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .map_err(|e| CmError::Colab(format!("invalid OAuth response JSON: {e}")))?;

    let adc_val = parsed
        .get("adc")
        .ok_or_else(|| CmError::Colab("missing adc payload from OAuth exchange".to_owned()))?;
    let email = parsed
        .get("email")
        .and_then(|e| e.as_str())
        .map(ToOwned::to_owned);

    write_adc_file(adc_file, &serde_json::to_vec_pretty(adc_val)?)?;

    Ok(CompletedOAuthLogin {
        email,
        saved_adc_path: adc_file.to_path_buf(),
    })
}

/// Validate and store an imported Google ADC / authorized-user JSON key.
pub async fn import_adc_json(
    colab_bin: &Path,
    adc_file: &Path,
    raw_json: &str,
) -> Result<CompletedOAuthLogin> {
    let val: serde_json::Value = serde_json::from_str(raw_json.trim())
        .map_err(|e| CmError::Validation(format!("invalid JSON credential: {e}")))?;
    let has_refresh = val.get("refresh_token").and_then(|v| v.as_str()).is_some();
    let is_sa = val.get("type").and_then(|v| v.as_str()) == Some("service_account");
    if !has_refresh && !is_sa {
        return Err(CmError::Validation(
            "JSON must be a Google authorized_user or service_account credential".to_owned(),
        ));
    }

    let bytes = serde_json::to_vec_pretty(&val)?;
    write_adc_file(adc_file, &bytes)?;

    let email = read_adc_email(colab_bin, adc_file).await.ok().flatten();
    Ok(CompletedOAuthLogin {
        email,
        saved_adc_path: adc_file.to_path_buf(),
    })
}

fn write_adc_file(adc_file: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = adc_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = adc_file.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp_path);
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.flush()?;
    }
    std::fs::rename(&tmp_path, adc_file)?;
    Ok(())
}

pub fn clear_managed_adc(adc_file: &Path) -> Result<()> {
    if adc_file.exists() {
        std::fs::remove_file(adc_file)?;
    }
    Ok(())
}

async fn read_adc_email(colab_bin: &Path, adc_file: &Path) -> Result<Option<String>> {
    let python = resolve_colab_python(&colab_bin.to_path_buf());
    let script = r#"
import json, os, urllib.request
from google.auth.transport.requests import Request
from google.oauth2.credentials import Credentials

with open(os.environ["CM_ADC_FILE"]) as f:
    data = json.load(f)
creds = Credentials.from_authorized_user_info(data)
creds.refresh(Request())
req = urllib.request.Request(
    "https://www.googleapis.com/oauth2/v2/userinfo",
    headers={"Authorization": f"Bearer {creds.token}"},
)
with urllib.request.urlopen(req, timeout=10) as resp:
    info = json.loads(resp.read().decode())
print(info.get("email") or "")
"#;

    let out = Command::new(&python)
        .arg("-c")
        .arg(script)
        .env("CM_ADC_FILE", adc_file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !out.status.success() {
        return Ok(None);
    }
    let email = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    Ok(if email.is_empty() { None } else { Some(email) })
}
