use cm_core::{CmError, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColabUsage {
    pub balance_cu: f64,
    pub rate_cu_h: f64,
    pub assignments_count: u32,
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
        }),
        _ => Err(CmError::Colab(format!(
            "unexpected `colab usage` output: {stdout}"
        ))),
    }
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
}
