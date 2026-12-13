use std::path::PathBuf;

use cm_core::templates::{ScriptKind, load_template, read_script};
use cm_core::{GpuTier, ServiceKind};

/// The no-install smoke template must stay importable and shell-only: it
/// exists to prove VM creation on every tier, so it must support all of
/// them and never grow a service contract.
#[test]
fn shipped_hardware_smoke_test_example_loads_and_validates() {
    let templates_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/templates");
    let template = load_template(&templates_dir, "hardware-smoke-test").unwrap();

    assert_eq!(template.hardware, GpuTier::ALL.to_vec());
    assert_eq!(template.contract.service, ServiceKind::Shell);
    assert_eq!(template.contract.local_port, None);
    assert_eq!(template.contract.vm_port, None);
    assert_eq!(template.contract.health, None);
    assert!(template.secrets.is_empty());
}

/// The shipped `qwen4-vllm-tpu` example must stay importable: its YAML parses
/// under the current schema (including the `v6e1`/`v5e1` hardware tiers) and
/// both scripts are present.
#[test]
fn shipped_qwen4_vllm_tpu_example_loads_and_validates() {
    let templates_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/templates");
    let template = load_template(&templates_dir, "qwen4-vllm-tpu").unwrap();

    assert_eq!(template.hardware, vec![GpuTier::V6E1, GpuTier::V5E1]);
    assert_eq!(template.contract.service, ServiceKind::Openai);
    assert_eq!(template.contract.vm_port, Some(8000));
    assert_eq!(template.contract.local_port, Some(18082));
    assert_eq!(template.contract.health.as_deref(), Some("/health"));
    assert_eq!(template.secrets, vec!["HF_TOKEN".to_owned()]);

    for kind in [ScriptKind::Install, ScriptKind::Start] {
        let script = read_script(&templates_dir, "qwen4-vllm-tpu", kind)
            .unwrap()
            .unwrap_or_default();
        assert!(
            script.starts_with("#!/usr/bin/env bash\nset -euo pipefail"),
            "{kind:?}.sh must keep the fail-fast header"
        );
    }
    let install = read_script(&templates_dir, "qwen4-vllm-tpu", ScriptKind::Install)
        .unwrap()
        .unwrap();
    assert!(install.contains("vllm-torchtpu"));
    // Default must be the quantized INT4 checkpoint, and install must
    // verify the downloaded repo really is 4-bit before serving.
    assert!(install.contains("Tech2wild/Qwen4-35B-A3B-W4A16-FP8PLE"));
    assert!(install.contains("quantization_config"));
    // Regression guard for the observed install failure: torchtpu wheels
    // are cp312-only, so install must select Python 3.12 (never a bare
    // system pip) and must not hide pip output behind -q again.
    assert!(install.contains("python3.12"));
    assert!(!install.contains("pip install -q"));
    assert!(install.contains("/content/venv"));
    let start = read_script(&templates_dir, "qwen4-vllm-tpu", ScriptKind::Start)
        .unwrap()
        .unwrap();
    assert!(start.contains("--engram-config.disk_offload true"));
    assert!(start.contains("/content/venv/bin/python"));
}
