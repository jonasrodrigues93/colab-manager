use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::error::{CmError, Result};
use crate::models::{GpuTier, Profile, ServiceContract, ServiceKind};

/// Validate a kebab-case profile identifier.
pub fn validate_profile_id(id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !id.starts_with('-')
        && !id.ends_with('-');
    if !valid {
        return Err(CmError::InvalidProfileId(id.to_owned()));
    }
    Ok(())
}

/// Convert an arbitrary display name into a valid profile id slug.
pub fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    slug.trim_matches('-').to_owned()
}

pub fn profile_path(profiles_dir: &Path, id: &str) -> PathBuf {
    profiles_dir.join(format!("{id}.yaml"))
}

/// Load all YAML profiles from `profiles_dir`, sorted by id.
pub fn load_all_profiles(profiles_dir: &Path) -> Result<Vec<Profile>> {
    if !profiles_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(profiles_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("yaml")
            || path.extension().and_then(|e| e.to_str()) == Some("yml")
        {
            let raw = std::fs::read_to_string(&path)?;
            let mut profile: Profile = serde_yaml::from_str(&raw)?;
            if profile.gpu.is_empty() {
                profile.gpu.push(GpuTier::Cpu);
            }
            out.push(profile);
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Load a single profile by id.
pub fn load_profile(profiles_dir: &Path, id: &str) -> Result<Profile> {
    validate_profile_id(id)?;
    let path = profile_path(profiles_dir, id);
    if !path.exists() {
        return Err(CmError::ProfileNotFound(id.to_owned()));
    }
    let raw = std::fs::read_to_string(&path)?;
    let mut profile: Profile = serde_yaml::from_str(&raw)?;
    if profile.gpu.is_empty() {
        profile.gpu.push(GpuTier::Cpu);
    }
    Ok(profile)
}

/// Atomically persist a profile YAML file.
pub fn save_profile(profiles_dir: &Path, profile: &Profile) -> Result<()> {
    validate_profile_id(&profile.id)?;
    if profile.gpu.is_empty() {
        return Err(CmError::Validation(
            "profile must have at least one machine power tier".to_owned(),
        ));
    }
    if profile.idle_minutes == 0 {
        return Err(CmError::Validation(
            "idle_minutes must be at least 1".to_owned(),
        ));
    }
    if profile.budget_per_session <= 0.0 {
        return Err(CmError::Validation(
            "budget_per_session must be greater than 0".to_owned(),
        ));
    }
    std::fs::create_dir_all(profiles_dir)?;
    let path = profile_path(profiles_dir, &profile.id);
    let tmp_path = profiles_dir.join(format!(".{}.yaml.tmp", profile.id));
    let yaml = serde_yaml::to_string(profile)?;
    std::fs::write(&tmp_path, yaml)?;
    std::fs::rename(tmp_path, path)?;
    Ok(())
}

/// Delete a profile YAML file.
pub fn delete_profile(profiles_dir: &Path, id: &str) -> Result<()> {
    validate_profile_id(id)?;
    let path = profile_path(profiles_dir, id);
    if !path.exists() {
        return Err(CmError::ProfileNotFound(id.to_owned()));
    }
    std::fs::remove_file(path)?;
    Ok(())
}

/// Render human-friendly `profile.yaml` lines matching the UI preview.
pub fn render_profile_yaml_lines(profile: &Profile) -> Vec<(String, Option<String>)> {
    let gpus = profile
        .gpu
        .iter()
        .map(|g| g.display_name())
        .collect::<Vec<_>>()
        .join(", ");
    let sync = profile
        .pre_stop_sync
        .iter()
        .filter(|(_, enabled)| **enabled)
        .map(|(k, _)| k.to_lowercase().replace(' ', "_"))
        .collect::<Vec<_>>()
        .join(", ");

    vec![
        ("name".into(), Some(profile.id.clone())),
        ("description".into(), Some(profile.description.clone())),
        ("gpu".into(), Some(format!("[{gpus}]"))),
        ("setup".into(), Some(profile.setup.clone())),
        ("contract:".into(), None),
        (
            "  service".into(),
            Some(profile.contract.service.as_str().to_owned()),
        ),
        (
            "  local_port".into(),
            Some(
                profile
                    .contract
                    .local_port
                    .map_or_else(|| "none".into(), |p| p.to_string()),
            ),
        ),
        (
            "  vm_port".into(),
            Some(
                profile
                    .contract
                    .vm_port
                    .map_or_else(|| "none".into(), |p| p.to_string()),
            ),
        ),
        (
            "  health".into(),
            Some(
                profile
                    .contract
                    .health
                    .clone()
                    .unwrap_or_else(|| "none".into()),
            ),
        ),
        (
            "idle_minutes".into(),
            Some(profile.idle_minutes.to_string()),
        ),
        (
            "budget_per_session".into(),
            Some(format!("{:.0}", profile.budget_per_session)),
        ),
        ("pre_stop_sync".into(), Some(format!("[{sync}]"))),
    ]
}

/// Seed starter profiles and example setup scripts if the profiles directory is empty.
pub fn ensure_default_profiles(profiles_dir: &Path, scripts_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(profiles_dir)?;
    std::fs::create_dir_all(scripts_dir)?;

    let existing = load_all_profiles(profiles_dir)?;
    if !existing.is_empty() {
        return Ok(());
    }

    for profile in default_profiles() {
        save_profile(profiles_dir, &profile)?;
    }

    let workbench_script = scripts_dir.join("workbench.sh");
    if !workbench_script.exists() {
        std::fs::write(
            &workbench_script,
            "#!/usr/bin/env bash\nset -euo pipefail\nmkdir -p /content/work\necho 'Workbench ready'\n",
        )?;
    }
    let image_script = scripts_dir.join("image-studio.sh");
    if !image_script.exists() {
        std::fs::write(
            &image_script,
            "#!/usr/bin/env bash\nset -euo pipefail\n# Install or start ComfyUI on :8188\necho 'Configure ComfyUI launch in ~/.config/colab-manager/setup/image-studio.sh'\n",
        )?;
    }
    let chat_script = scripts_dir.join("chat-brain.sh");
    if !chat_script.exists() {
        std::fs::write(
            &chat_script,
            "#!/usr/bin/env bash\nset -euo pipefail\n# Install or start llama.cpp server on :8080\necho 'Configure llama-server launch in ~/.config/colab-manager/setup/chat-brain.sh'\n",
        )?;
    }

    Ok(())
}

pub fn default_profiles() -> Vec<Profile> {
    vec![
        Profile {
            id: "image-studio".to_owned(),
            name: "Image studio".to_owned(),
            description: "Makes images with ComfyUI".to_owned(),
            icon: "image".to_owned(),
            tint: "warm".to_owned(),
            gpu: vec![GpuTier::L4, GpuTier::T4],
            high_mem: false,
            setup: "setup/image-studio.sh".to_owned(),
            contract: ServiceContract {
                service: ServiceKind::Comfyui,
                local_port: Some(18188),
                vm_port: Some(8188),
                health: Some("/system_stats".to_owned()),
            },
            idle_minutes: 10,
            budget_per_session: 20.0,
            pre_stop_sync: BTreeMap::from([
                ("New images".to_owned(), true),
                ("Workflows".to_owned(), true),
                ("Downloaded models".to_owned(), false),
            ]),
            on_ready: None,
            pre_stop: None,
            typical_phases_secs: [8, 120, 90, 15],
        },
        Profile {
            id: "chat-brain".to_owned(),
            name: "Chat brain".to_owned(),
            description: "Answers your agents".to_owned(),
            icon: "chat".to_owned(),
            tint: "blue".to_owned(),
            gpu: vec![GpuTier::A100, GpuTier::L4],
            high_mem: false,
            setup: "setup/chat-brain.sh".to_owned(),
            contract: ServiceContract {
                service: ServiceKind::Openai,
                local_port: Some(18080),
                vm_port: Some(8080),
                health: Some("/health".to_owned()),
            },
            idle_minutes: 15,
            budget_per_session: 40.0,
            pre_stop_sync: BTreeMap::from([
                ("Logs".to_owned(), true),
                ("Downloaded models".to_owned(), false),
            ]),
            on_ready: None,
            pre_stop: None,
            typical_phases_secs: [20, 120, 210, 15],
        },
        Profile {
            id: "workbench".to_owned(),
            name: "Workbench".to_owned(),
            description: "Quick jobs, no GPU".to_owned(),
            icon: "term".to_owned(),
            tint: "sage".to_owned(),
            gpu: vec![GpuTier::Cpu],
            high_mem: false,
            setup: "setup/workbench.sh".to_owned(),
            contract: ServiceContract {
                service: ServiceKind::Shell,
                local_port: None,
                vm_port: None,
                health: None,
            },
            idle_minutes: 10,
            budget_per_session: 2.0,
            pre_stop_sync: BTreeMap::from([("Work folder".to_owned(), true)]),
            on_ready: None,
            pre_stop: None,
            typical_phases_secs: [8, 30, 0, 5],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_roundtrips_yaml() {
        let dir = std::env::temp_dir().join(format!("cm-prof-test-{}", uuid::Uuid::new_v4()));
        let scripts = dir.join("setup");
        ensure_default_profiles(&dir, &scripts).unwrap();
        let all = load_all_profiles(&dir).unwrap();
        assert_eq!(all.len(), 3);
        let p = load_profile(&dir, "workbench").unwrap();
        assert_eq!(p.gpu, vec![GpuTier::Cpu]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
