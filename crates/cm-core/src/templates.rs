use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::error::{CmError, Result};
use crate::models::{GpuTier, OnLost, ServiceContract, ServiceKind, Template};
use crate::secrets::validate_secret_name;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptKind {
    Install,
    Start,
}

impl ScriptKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Start => "start",
        }
    }

    pub fn file_name(self) -> &'static str {
        match self {
            Self::Install => "install.sh",
            Self::Start => "start.sh",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "install" => Some(Self::Install),
            "start" => Some(Self::Start),
            _ => None,
        }
    }
}

/// Validate a kebab-case template identifier.
pub fn validate_template_id(id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !id.starts_with('-')
        && !id.ends_with('-');
    if !valid {
        return Err(CmError::InvalidTemplateId(id.to_owned()));
    }
    Ok(())
}

/// Validate `user_folders` according to SPEC-0002 rules.
pub fn validate_user_folders(folders: &[String]) -> Result<()> {
    if folders.len() > 16 {
        return Err(CmError::Validation(format!(
            "user_folders has {} entries (max 16); offending path '{}'",
            folders.len(),
            folders[16]
        )));
    }

    const FORBIDDEN_CHARS: &str = "'\"$`;&|<>*?";
    for path in folders {
        if !path.starts_with("/content/") {
            return Err(CmError::Validation(format!(
                "user_folders path '{path}' must start with /content/"
            )));
        }
        if path.ends_with('/') {
            return Err(CmError::Validation(format!(
                "user_folders path '{path}' must not have a trailing '/'"
            )));
        }
        if path.contains("..") || path.contains("//") {
            return Err(CmError::Validation(format!(
                "user_folders path '{path}' must not contain '..' or '//'"
            )));
        }
        if path.chars().any(char::is_whitespace) {
            return Err(CmError::Validation(format!(
                "user_folders path '{path}' must not contain whitespace"
            )));
        }
        if path.chars().any(|c| FORBIDDEN_CHARS.contains(c)) {
            return Err(CmError::Validation(format!(
                "user_folders path '{path}' contains forbidden shell characters"
            )));
        }
        if path == "/content/cm" || path.starts_with("/content/cm/") {
            return Err(CmError::Validation(format!(
                "user_folders path '{path}' cannot be /content/cm or inside it (reserved for manager)"
            )));
        }
    }

    for (i, a) in folders.iter().enumerate() {
        for (j, b) in folders.iter().enumerate() {
            if i == j {
                continue;
            }
            if a == b {
                return Err(CmError::Validation(format!(
                    "duplicate user_folders path '{a}'"
                )));
            }
            if b.starts_with(&format!("{a}/")) {
                return Err(CmError::Validation(format!(
                    "user_folders path '{b}' is nested inside '{a}'"
                )));
            }
        }
    }

    Ok(())
}

pub fn validate_template(template: &Template) -> Result<()> {
    validate_template_id(&template.id)?;
    if template.hardware.is_empty() {
        return Err(CmError::Validation(
            "template must support at least one GPU (or cpu)".to_owned(),
        ));
    }
    if template.idle_minutes == 0 {
        return Err(CmError::Validation(
            "idle_minutes must be at least 1".to_owned(),
        ));
    }
    if template.budget_per_session <= 0.0 {
        return Err(CmError::Validation(
            "budget_per_session must be greater than 0".to_owned(),
        ));
    }
    if !(60..=7200).contains(&template.install_timeout_secs) {
        return Err(CmError::Validation(format!(
            "install_timeout_secs ({}) must be between 60 and 7200",
            template.install_timeout_secs
        )));
    }
    if !(30..=7200).contains(&template.health_timeout_secs) {
        return Err(CmError::Validation(format!(
            "health_timeout_secs ({}) must be between 30 and 7200",
            template.health_timeout_secs
        )));
    }
    validate_user_folders(&template.user_folders)?;
    for secret in &template.secrets {
        validate_secret_name(secret)?;
    }
    Ok(())
}

/// Convert an arbitrary display name into a valid template id slug.
/// Whether `gpu` can be allocated on this account. CPU is always allowed;
/// with unknown eligibility (`None`) every tier is allowed. TPU tiers are
/// always allowed too: Colab reports GPU eligibility (`eligibleGpus`), not
/// TPU entitlement, so `colab new --tpu ...` is the authority and an
/// unentitled account fails at allocation instead of at this check.
pub fn gpu_is_eligible(gpu: GpuTier, eligible: Option<&[GpuTier]>) -> bool {
    gpu == GpuTier::Cpu || gpu.is_tpu() || eligible.is_none_or(|list| list.contains(&gpu))
}

/// Choose the GPU for a start. The template lists the GPUs it supports; the
/// caller picks one of them. There is no automatic fallback.
///
/// - `requested` must be one of `template.hardware`.
/// - Without `requested`, the template must support exactly one GPU.
/// - The chosen GPU must be eligible on the account (when known).
pub fn resolve_start_gpu(
    template: &Template,
    requested: Option<GpuTier>,
    eligible: Option<&[GpuTier]>,
) -> Result<GpuTier> {
    let supported = || {
        template
            .hardware
            .iter()
            .map(|g| g.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let gpu = match requested {
        Some(g) if template.hardware.contains(&g) => g,
        Some(g) => {
            return Err(CmError::Validation(format!(
                "{} is not supported by template '{}' (supported: {})",
                g.as_str(),
                template.id,
                supported()
            )));
        }
        None => match template.hardware.as_slice() {
            [only] => *only,
            _ => {
                return Err(CmError::Validation(format!(
                    "template '{}' supports several GPUs; choose one with --gpu ({})",
                    template.id,
                    supported()
                )));
            }
        },
    };
    if !gpu_is_eligible(gpu, eligible) {
        return Err(CmError::Validation(format!(
            "{} is not available on this Colab account",
            gpu.display_name()
        )));
    }
    Ok(gpu)
}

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

pub fn template_dir(templates_dir: &Path, id: &str) -> PathBuf {
    templates_dir.join(id)
}

pub fn template_yaml_path(templates_dir: &Path, id: &str) -> PathBuf {
    template_dir(templates_dir, id).join("template.yaml")
}

/// Load all templates from `<templates_dir>/*/template.yaml`, sorted by id.
pub fn load_all_templates(templates_dir: &Path) -> Result<Vec<Template>> {
    if !templates_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(templates_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().to_string();
        if dir_name.starts_with('.') {
            continue;
        }
        let yaml_path = path.join("template.yaml");
        if !yaml_path.exists() {
            warn!(dir = %path.display(), "skipping template directory without template.yaml");
            continue;
        }
        let template = load_template(templates_dir, &dir_name)?;
        out.push(template);
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Load a single template by id from `<templates_dir>/<id>/template.yaml`.
pub fn load_template(templates_dir: &Path, id: &str) -> Result<Template> {
    validate_template_id(id)?;
    let path = template_yaml_path(templates_dir, id);
    if !path.exists() {
        return Err(CmError::TemplateNotFound(id.to_owned()));
    }
    let raw = std::fs::read_to_string(&path)?;
    let mut template: Template = serde_yaml::from_str(&raw)?;
    if template.id != id {
        return Err(CmError::Validation(format!(
            "template id '{}' in {} does not match directory name '{}'",
            template.id,
            path.display(),
            id
        )));
    }
    if template.hardware.is_empty() {
        template.hardware.push(GpuTier::Cpu);
    }
    validate_template(&template)?;
    Ok(template)
}

/// Atomically persist `<templates_dir>/<id>/template.yaml`.
pub fn save_template(templates_dir: &Path, template: &Template) -> Result<()> {
    validate_template(template)?;
    let dir = template_dir(templates_dir, &template.id);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("template.yaml");
    let tmp_path = dir.join(".template.yaml.tmp");
    let yaml = serde_yaml::to_string(template)?;
    std::fs::write(&tmp_path, yaml)?;
    std::fs::rename(tmp_path, path)?;
    Ok(())
}

/// Remove the entire template directory `<templates_dir>/<id>`.
pub fn delete_template(templates_dir: &Path, id: &str) -> Result<()> {
    validate_template_id(id)?;
    let dir = template_dir(templates_dir, id);
    if !dir.exists() {
        return Err(CmError::TemplateNotFound(id.to_owned()));
    }
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

/// Read `install.sh` or `start.sh` from `<templates_dir>/<id>/`.
pub fn read_script(templates_dir: &Path, id: &str, kind: ScriptKind) -> Result<Option<String>> {
    validate_template_id(id)?;
    if !template_yaml_path(templates_dir, id).exists() {
        return Err(CmError::TemplateNotFound(id.to_owned()));
    }
    let path = template_dir(templates_dir, id).join(kind.file_name());
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(std::fs::read_to_string(path)?))
}

/// Atomically write `install.sh` or `start.sh` with mode `0755`. Template must exist.
pub fn write_script(
    templates_dir: &Path,
    id: &str,
    kind: ScriptKind,
    content: &str,
) -> Result<PathBuf> {
    validate_template_id(id)?;
    if !template_yaml_path(templates_dir, id).exists() {
        return Err(CmError::TemplateNotFound(id.to_owned()));
    }
    let dir = template_dir(templates_dir, id);
    let path = dir.join(kind.file_name());
    let tmp_path = dir.join(format!(".{}.tmp", kind.file_name()));
    std::fs::write(&tmp_path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(tmp_path, &path)?;
    Ok(path)
}

/// Render human-friendly `template.yaml` lines matching the UI preview.
pub fn render_template_yaml_lines(template: &Template) -> Vec<(String, Option<String>)> {
    let hardware = template
        .hardware
        .iter()
        .map(|g| g.display_name())
        .collect::<Vec<_>>()
        .join(", ");
    let folders = template.user_folders.join(", ");
    let secrets = template.secrets.join(", ");

    vec![
        ("id".into(), Some(template.id.clone())),
        ("name".into(), Some(template.name.clone())),
        ("description".into(), Some(template.description.clone())),
        ("hardware".into(), Some(format!("[{hardware}]"))),
        ("user_folders".into(), Some(format!("[{folders}]"))),
        ("secrets".into(), Some(format!("[{secrets}]"))),
        ("contract:".into(), None),
        (
            "  service".into(),
            Some(template.contract.service.as_str().to_owned()),
        ),
        (
            "  local_port".into(),
            Some(
                template
                    .contract
                    .local_port
                    .map_or_else(|| "none".into(), |p| p.to_string()),
            ),
        ),
        (
            "  vm_port".into(),
            Some(
                template
                    .contract
                    .vm_port
                    .map_or_else(|| "none".into(), |p| p.to_string()),
            ),
        ),
        (
            "  health".into(),
            Some(
                template
                    .contract
                    .health
                    .clone()
                    .unwrap_or_else(|| "none".into()),
            ),
        ),
        (
            "idle_minutes".into(),
            Some(template.idle_minutes.to_string()),
        ),
        (
            "budget_per_session".into(),
            Some(format!("{:.0}", template.budget_per_session)),
        ),
        (
            "install_timeout_secs".into(),
            Some(template.install_timeout_secs.to_string()),
        ),
        (
            "health_timeout_secs".into(),
            Some(template.health_timeout_secs.to_string()),
        ),
        ("on_lost".into(), Some(template.on_lost.as_str().to_owned())),
    ]
}

/// Seed starter templates if the templates directory has no templates.
pub fn ensure_default_templates(templates_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(templates_dir)?;

    let existing = load_all_templates(templates_dir)?;
    if !existing.is_empty() {
        return Ok(());
    }

    for (template, install_comment, start_comment) in [
        (
            Template {
                id: "image-studio".to_owned(),
                name: "Image studio".to_owned(),
                description: "Makes images with ComfyUI".to_owned(),
                icon: "image".to_owned(),
                tint: "warm".to_owned(),
                hardware: vec![GpuTier::L4, GpuTier::T4],
                high_mem: false,
                user_folders: Vec::new(),
                secrets: Vec::new(),
                contract: ServiceContract {
                    service: ServiceKind::Comfyui,
                    local_port: Some(18188),
                    vm_port: Some(8188),
                    health: Some("/system_stats".to_owned()),
                },
                idle_minutes: 10,
                budget_per_session: 20.0,
                install_timeout_secs: 1800,
                health_timeout_secs: 600,
                on_lost: OnLost::Notify,
                typical_phases_secs: [8, 120, 90, 15],
            },
            "# Install ComfyUI, custom nodes, and models here.",
            "# Start ComfyUI in the background on :8188 (e.g. nohup python main.py --listen 0.0.0.0 --port 8188 > /content/cm/service.log 2>&1 &) and return.",
        ),
        (
            Template {
                id: "chat-brain".to_owned(),
                name: "Chat brain".to_owned(),
                description: "Answers your agents".to_owned(),
                icon: "chat".to_owned(),
                tint: "blue".to_owned(),
                hardware: vec![GpuTier::A100, GpuTier::L4],
                high_mem: false,
                user_folders: Vec::new(),
                secrets: Vec::new(),
                contract: ServiceContract {
                    service: ServiceKind::Openai,
                    local_port: Some(18080),
                    vm_port: Some(8080),
                    health: Some("/health".to_owned()),
                },
                idle_minutes: 15,
                budget_per_session: 40.0,
                install_timeout_secs: 1800,
                health_timeout_secs: 600,
                on_lost: OnLost::Notify,
                typical_phases_secs: [20, 120, 210, 15],
            },
            "# Install llama.cpp and download GGUF models here.",
            "# Start llama-server in the background on :8080 (e.g. nohup llama-server ... > /content/cm/service.log 2>&1 &) and return.",
        ),
        (
            Template {
                id: "workbench".to_owned(),
                name: "Workbench".to_owned(),
                description: "Quick jobs, no GPU".to_owned(),
                icon: "term".to_owned(),
                tint: "sage".to_owned(),
                hardware: vec![GpuTier::Cpu],
                high_mem: false,
                user_folders: Vec::new(),
                secrets: Vec::new(),
                contract: ServiceContract {
                    service: ServiceKind::Shell,
                    local_port: None,
                    vm_port: None,
                    health: None,
                },
                idle_minutes: 10,
                budget_per_session: 2.0,
                install_timeout_secs: 1800,
                health_timeout_secs: 600,
                on_lost: OnLost::Notify,
                typical_phases_secs: [8, 30, 0, 5],
            },
            "# Install CLI tools and prepare /content/work here.",
            "# Optional background service startup; for shell templates this can remain a no-op.",
        ),
    ] {
        let id = template.id.clone();
        save_template(templates_dir, &template)?;
        write_script(
            templates_dir,
            &id,
            ScriptKind::Install,
            &format!("#!/usr/bin/env bash\nset -euo pipefail\n{install_comment}\n"),
        )?;
        write_script(
            templates_dir,
            &id,
            ScriptKind::Start,
            &format!("#!/usr/bin/env bash\nset -euo pipefail\n{start_comment}\n"),
        )?;
    }

    Ok(())
}

pub fn default_templates() -> Vec<Template> {
    let dir = std::env::temp_dir().join(format!("cm-defaults-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = ensure_default_templates(&dir);
    let list = load_all_templates(&dir).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn sample_template(id: &str) -> Template {
        Template {
            id: id.to_owned(),
            name: id.to_owned(),
            description: "Test template".to_owned(),
            icon: "term".to_owned(),
            tint: "sage".to_owned(),
            hardware: vec![GpuTier::Cpu],
            high_mem: false,
            user_folders: vec!["/content/work".to_owned()],
            secrets: Vec::new(),
            contract: ServiceContract {
                service: ServiceKind::Shell,
                local_port: None,
                vm_port: None,
                health: None,
            },
            idle_minutes: 10,
            budget_per_session: 5.0,
            install_timeout_secs: 1800,
            health_timeout_secs: 600,
            on_lost: OnLost::Notify,
            typical_phases_secs: [10, 60, 0, 10],
        }
    }

    #[test]
    fn validates_and_roundtrips_directory_template() {
        let dir = std::env::temp_dir().join(format!("cm-tpl-test-{}", uuid::Uuid::new_v4()));
        ensure_default_templates(&dir).unwrap();
        let all = load_all_templates(&dir).unwrap();
        assert_eq!(all.len(), 3);
        let t = load_template(&dir, "workbench").unwrap();
        assert_eq!(t.hardware, vec![GpuTier::Cpu]);

        let custom = sample_template("demo");
        save_template(&dir, &custom).unwrap();
        let loaded = load_template(&dir, "demo").unwrap();
        assert_eq!(loaded.user_folders, vec!["/content/work"]);
        assert_eq!(loaded.install_timeout_secs, 1800);

        let script_path = write_script(
            &dir,
            "demo",
            ScriptKind::Install,
            "#!/usr/bin/env bash\necho hi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&script_path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        assert_eq!(
            read_script(&dir, "demo", ScriptKind::Install).unwrap(),
            Some("#!/usr/bin/env bash\necho hi\n".to_owned())
        );
        assert_eq!(read_script(&dir, "demo", ScriptKind::Start).unwrap(), None);

        delete_template(&dir, "demo").unwrap();
        assert!(!template_dir(&dir, "demo").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn user_folders_validation_rules() {
        // 1. > 16 entries
        let too_many: Vec<String> = (0..17).map(|i| format!("/content/d{i}")).collect();
        assert!(validate_user_folders(&too_many).is_err());

        // 2. must start with /content/
        let err = validate_user_folders(&["/etc".to_owned()]).unwrap_err();
        assert!(err.to_string().contains("/etc"));

        // 3. forbidden sequences/chars
        assert!(validate_user_folders(&["/content/a/../b".to_owned()]).is_err());
        assert!(validate_user_folders(&["/content/a//b".to_owned()]).is_err());
        assert!(validate_user_folders(&["/content/my folder".to_owned()]).is_err());
        assert!(validate_user_folders(&["/content/$HOME".to_owned()]).is_err());
        assert!(validate_user_folders(&["/content/a;rm".to_owned()]).is_err());

        // 4. no trailing /
        assert!(validate_user_folders(&["/content/work/".to_owned()]).is_err());

        // 5. duplicates and prefix nesting
        assert!(
            validate_user_folders(&["/content/a".to_owned(), "/content/a".to_owned()]).is_err()
        );
        assert!(
            validate_user_folders(&["/content/a".to_owned(), "/content/a/b".to_owned()]).is_err()
        );
        // sibling prefixes like /content/a and /content/ab ARE allowed
        assert!(
            validate_user_folders(&["/content/a".to_owned(), "/content/ab".to_owned()]).is_ok()
        );

        // 6. /content/cm reserved
        assert!(validate_user_folders(&["/content/cm".to_owned()]).is_err());
        assert!(validate_user_folders(&["/content/cm/sub".to_owned()]).is_err());
    }

    #[test]
    fn rejects_id_mismatch_and_skips_missing_yaml_dir() {
        let dir = std::env::temp_dir().join(format!("cm-tpl-mismatch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("empty-dir")).unwrap();
        std::fs::create_dir_all(dir.join("wrong-id")).unwrap();
        let tpl = sample_template("other-id");
        std::fs::write(
            dir.join("wrong-id/template.yaml"),
            serde_yaml::to_string(&tpl).unwrap(),
        )
        .unwrap();

        let err = load_template(&dir, "wrong-id").unwrap_err();
        assert!(matches!(err, CmError::Validation(_)));

        // Remove wrong-id and check empty-dir is skipped
        std::fs::remove_dir_all(dir.join("wrong-id")).unwrap();
        let all = load_all_templates(&dir).unwrap();
        assert!(all.is_empty());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_start_gpu_rules() {
        let mut t = sample_template("demo");
        t.hardware = vec![GpuTier::L4];
        assert_eq!(resolve_start_gpu(&t, None, None).unwrap(), GpuTier::L4);
        assert_eq!(
            resolve_start_gpu(&t, Some(GpuTier::L4), Some(&[GpuTier::L4])).unwrap(),
            GpuTier::L4
        );
        // Not supported by the template.
        assert!(resolve_start_gpu(&t, Some(GpuTier::A100), None).is_err());
        // Known to be unavailable on the account.
        let err = resolve_start_gpu(&t, None, Some(&[GpuTier::T4])).unwrap_err();
        assert!(err.to_string().contains("not available"));

        t.hardware = vec![GpuTier::L4, GpuTier::A100];
        let err = resolve_start_gpu(&t, None, None).unwrap_err();
        assert!(err.to_string().contains("choose one"));
        assert_eq!(
            resolve_start_gpu(&t, Some(GpuTier::A100), None).unwrap(),
            GpuTier::A100
        );

        t.hardware = vec![GpuTier::Cpu];
        assert_eq!(
            resolve_start_gpu(&t, None, Some(&[])).unwrap(),
            GpuTier::Cpu
        );

        // TPU tiers stay choosable even when Colab's GPU-only eligibility
        // list does not mention them; `colab new --tpu` decides entitlement.
        t.hardware = vec![GpuTier::V6E1, GpuTier::V5E1];
        assert_eq!(
            resolve_start_gpu(&t, Some(GpuTier::V6E1), Some(&[GpuTier::L4])).unwrap(),
            GpuTier::V6E1
        );
        assert!(resolve_start_gpu(&t, Some(GpuTier::L4), None).is_err());
    }
}
