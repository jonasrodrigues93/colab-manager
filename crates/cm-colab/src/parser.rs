use cm_core::{CmError, GpuTier, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColabUsage {
    pub balance_cu: f64,
    pub rate_cu_h: f64,
    pub assignments_count: u32,
    /// GPUs the account can allocate (`eligibleGpus` from Colab's ccu-info).
    /// `None` when the response did not include it.
    #[serde(default)]
    pub eligible_gpus: Option<Vec<GpuTier>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColabAssignment {
    pub name: String,
    pub endpoint: String,
    pub hardware: String,
    pub shape: String,
    pub variant: String,
    pub status: Option<String>,
}

/// Parse output of `colab usage`:
/// ```text
/// Current balance: 185.40 compute units
/// Usage rate: 1.80/hr
/// Active assignments: 1
/// ```
pub fn parse_usage_output(stdout: &str) -> Result<ColabUsage> {
    let mut balance = None;
    let mut rate = None;
    let mut count = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Current balance:") {
            let num = rest.split_whitespace().next().unwrap_or("");
            balance = num.parse::<f64>().ok();
        } else if let Some(rest) = trimmed.strip_prefix("Usage rate:") {
            let num = rest.trim().trim_end_matches("/hr").trim();
            rate = num.parse::<f64>().ok();
        } else if let Some(rest) = trimmed.strip_prefix("Active assignments:") {
            let num = rest.split_whitespace().next().unwrap_or("");
            count = num.parse::<u32>().ok();
        }
    }

    match (balance, rate, count) {
        (Some(balance_cu), Some(rate_cu_h), Some(assignments_count)) => Ok(ColabUsage {
            balance_cu,
            rate_cu_h,
            assignments_count,
            eligible_gpus: None,
        }),
        _ => Err(CmError::Colab(format!(
            "unexpected `colab usage` output: {stdout}"
        ))),
    }
}

/// Extract `eligibleGpus` from `colab --logtostderr usage` stderr, where the
/// CLI logs the raw ccu-info body, e.g.
/// `{"currentBalance":359.7, ..., "eligibleGpus":["G4","A100","L4","T4"], ...}`.
/// `eligibleTpus`/`eligibleTPUs` entries, when present, are merged in.
/// Unknown names are skipped. Returns `None` if no body is found.
pub fn parse_eligible_gpus(stderr: &str) -> Option<Vec<GpuTier>> {
    for line in stderr.lines() {
        if !line.contains("\"eligibleGpus\"")
            && !line.contains("\"eligibleTpus\"")
            && !line.contains("\"eligibleTPUs\"")
        {
            continue;
        }
        let (Some(start), Some(end)) = (line.find('{'), line.rfind('}')) else {
            continue;
        };
        let Ok(body) = serde_json::from_str::<serde_json::Value>(&line[start..=end]) else {
            continue;
        };
        let mut out: Vec<GpuTier> = Vec::new();
        let mut found = false;
        for key in ["eligibleGpus", "eligibleTpus", "eligibleTPUs"] {
            let Some(list) = body.get(key).and_then(|v| v.as_array()) else {
                continue;
            };
            found = true;
            for tier in list
                .iter()
                .filter_map(|v| v.as_str())
                .filter_map(GpuTier::parse)
                .filter(|g| *g != GpuTier::Cpu)
            {
                if !out.contains(&tier) {
                    out.push(tier);
                }
            }
        }
        if found {
            return Some(out);
        }
    }
    None
}

/// Parse output lines of `colab sessions`:
/// `[name] endpoint | Hardware: X | Shape: Y | Variant: Z[ | Status: W]`
pub fn parse_sessions_output(stdout: &str) -> Vec<ColabAssignment> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if !line.starts_with('[') {
            continue;
        }
        let Some(close) = line.find(']') else {
            continue;
        };
        let name = line[1..close].trim().to_owned();
        let rest = line[close + 1..].trim();
        let mut parts = rest.split('|').map(str::trim);
        let Some(endpoint) = parts.next() else {
            continue;
        };
        if endpoint.is_empty() {
            continue;
        }
        let mut hardware = String::new();
        let mut shape = String::new();
        let mut variant = String::new();
        let mut status = None;

        for part in parts {
            if let Some(v) = part.strip_prefix("Hardware:") {
                hardware = v.trim().to_owned();
            } else if let Some(v) = part.strip_prefix("Shape:") {
                shape = v.trim().to_owned();
            } else if let Some(v) = part.strip_prefix("Variant:") {
                variant = v.trim().to_owned();
            } else if let Some(v) = part.strip_prefix("Status:") {
                status = Some(v.trim().to_owned());
            }
        }

        out.push(ColabAssignment {
            name,
            endpoint: endpoint.to_owned(),
            hardware,
            shape,
            variant,
            status,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_usage() {
        let sample =
            "Current balance: 185.40 compute units\nUsage rate: 4.80/hr\nActive assignments: 2\n";
        let u = parse_usage_output(sample).unwrap();
        assert!((u.balance_cu - 185.40).abs() < 1e-6);
        assert!((u.rate_cu_h - 4.80).abs() < 1e-6);
        assert_eq!(u.assignments_count, 2);
    }

    #[test]
    fn parses_sessions() {
        let sample = "[cm-image-studio] m-s-abc123 | Hardware: L4 | Shape: Standard | Variant: GPU | Status: IDLE\n[?] m-s-orphan | Hardware: CPU | Shape: Standard | Variant: DEFAULT\n";
        let list = parse_sessions_output(sample);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "cm-image-studio");
        assert_eq!(list[0].endpoint, "m-s-abc123");
        assert_eq!(list[0].status.as_deref(), Some("IDLE"));
        assert_eq!(list[1].name, "?");
    }

    #[test]
    fn parses_eligible_gpus_from_debug_log() {
        let stderr = "2026-12-12 18:29:38,259 - colab_cli.client - DEBUG - Response Body: )]}'\n\
{\"currentBalance\":359.7, \"consumptionRateHourly\":0, \"assignmentsCount\":0, \"eligibleGpus\":[\"G4\", \"A100\", \"L4\", \"T4\", \"X9\"], \"ineligibleGpus\":[\"H100\"]}\n";
        assert_eq!(
            parse_eligible_gpus(stderr),
            Some(vec![GpuTier::G4, GpuTier::A100, GpuTier::L4, GpuTier::T4])
        );
        assert_eq!(parse_eligible_gpus("no body here"), None);
    }

    #[test]
    fn parses_eligible_tpus_alongside_gpus() {
        let stderr = "{\"eligibleGpus\":[\"L4\"], \"eligibleTpus\":[\"V6E1\", \"V5E1\", \"X9\"]}\n";
        assert_eq!(
            parse_eligible_gpus(stderr),
            Some(vec![GpuTier::L4, GpuTier::V6E1, GpuTier::V5E1])
        );
        let tpu_only = "{\"eligibleTPUs\":[\"V6E1\"]}\n";
        assert_eq!(parse_eligible_gpus(tpu_only), Some(vec![GpuTier::V6E1]));
    }
}
