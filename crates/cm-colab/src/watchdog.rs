use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use cm_core::Result;
use serde::Serialize;

pub const REMOTE_DIR: &str = "/content/cm";
pub const REMOTE_HEARTBEAT_REL: &str = "content/cm/heartbeat.json";
pub const WATCHDOG_SOURCE: &str = include_str!("../vm_watchdog.py");

#[derive(Debug, Serialize)]
pub struct HeartbeatPayload<'a> {
    pub endpoint: &'a str,
    pub token: &'a str,
    pub expires_at: f64,
    pub sent_at: f64,
}

/// Write heartbeat JSON to a `0600` temp file and return its path.
/// Caller is responsible for removing the file after upload.
pub fn write_temp_heartbeat(endpoint: &str, token: &str, expires_at: f64) -> Result<PathBuf> {
    let sent_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let payload = HeartbeatPayload {
        endpoint,
        token,
        expires_at,
        sent_at,
    };
    let json = serde_json::to_vec(&payload)?;

    let path = std::env::temp_dir().join(format!("cm-hb-{}.json", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(&json)?;
    file.flush()?;
    Ok(path)
}

/// Generate the Python bootstrap snippet that installs `vm_watchdog.py` on the VM
/// and launches it detached with `start_new_session=True`.
pub fn bootstrap_python_code(timeout_secs: u64, check_secs: u64) -> String {
    let encoded = base64_encode(WATCHDOG_SOURCE.as_bytes());
    format!(
        r#"import base64, os, subprocess
def _running():
    for pid in os.listdir('/proc'):
        if not pid.isdigit():
            continue
        try:
            with open('/proc/' + pid + '/cmdline', 'rb') as c:
                argv = c.read().split(b'\0')
        except OSError:
            continue
        if len(argv) > 1 and b'python' in os.path.basename(argv[0]) and argv[1].endswith(b'/vm_watchdog.py'):
            return pid
    return None
_existing = _running()
if _existing:
    print('watchdog pid', _existing, '(already running)')
else:
    os.makedirs({REMOTE_DIR:?}, exist_ok=True)
    with open({REMOTE_DIR:?} + '/vm_watchdog.py', 'wb') as f:
        f.write(base64.b64decode({encoded:?}))
    logf = open({REMOTE_DIR:?} + '/watchdog.log', 'ab')
    p = subprocess.Popen(
        ['python3', {REMOTE_DIR:?} + '/vm_watchdog.py', '--heartbeat', {REMOTE_DIR:?} + '/heartbeat.json', '--timeout', '{timeout_secs}', '--check', '{check_secs}'],
        stdout=logf,
        stderr=subprocess.STDOUT,
        stdin=subprocess.DEVNULL,
        start_new_session=True,
    )
    print('watchdog pid', p.pid)
"#
    )
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_contains_watchdog_params() {
        let code = bootstrap_python_code(300, 15);
        assert!(code.contains("vm_watchdog.py"));
        assert!(code.contains("--timeout"));
        assert!(code.contains("start_new_session=True"));
    }
}
