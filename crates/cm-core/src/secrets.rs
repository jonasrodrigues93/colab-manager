use std::any::Any;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};

use keyring::credential::{
    Credential, CredentialApi, CredentialBuilderApi, CredentialPersistence,
};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::error::{CmError, Result};
use crate::models::Template;

const KEYRING_SERVICE: &str = "colab-manager";
const MAX_SECRET_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretInfo {
    pub name: String,
    pub used_by: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SecretsIndex {
    #[serde(default)]
    names: Vec<String>,
}

/// Validate secret name against `^[A-Z][A-Z0-9_]{0,63}$` and forbid reserved `CM_` prefix.
pub fn validate_secret_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(CmError::Validation(format!(
            "invalid secret name '{name}': must be 1..64 characters matching ^[A-Z][A-Z0-9_]{{0,63}}$"
        )));
    }
    let mut bytes = name.bytes();
    let first = bytes.next().unwrap_or(0);
    if !first.is_ascii_uppercase()
        || !bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(CmError::Validation(format!(
            "invalid secret name '{name}': must match ^[A-Z][A-Z0-9_]{{0,63}}$"
        )));
    }
    if name.starts_with("CM_") {
        return Err(CmError::Validation(format!(
            "invalid secret name '{name}': prefix CM_ is reserved"
        )));
    }
    Ok(())
}

pub fn secrets_index_path(config_dir: &Path) -> PathBuf {
    config_dir.join("secrets.yaml")
}

fn load_index(config_dir: &Path) -> Result<BTreeSet<String>> {
    let path = secrets_index_path(config_dir);
    if !path.exists() {
        return Ok(BTreeSet::new());
    }
    let raw = std::fs::read_to_string(&path)?;
    if raw.trim().is_empty() {
        return Ok(BTreeSet::new());
    }
    let idx: SecretsIndex = serde_yaml::from_str(&raw)?;
    Ok(idx.names.into_iter().collect())
}

fn save_index(config_dir: &Path, names: &BTreeSet<String>) -> Result<()> {
    std::fs::create_dir_all(config_dir)?;
    let path = secrets_index_path(config_dir);
    let tmp_path = config_dir.join(".secrets.yaml.tmp");
    let idx = SecretsIndex {
        names: names.iter().cloned().collect(),
    };
    let yaml = serde_yaml::to_string(&idx)?;
    std::fs::write(&tmp_path, yaml)?;
    std::fs::rename(tmp_path, path)?;
    Ok(())
}

fn map_keyring_err(err: keyring::Error) -> CmError {
    CmError::Keyring(format!(
        "{err}. Install and unlock a Secret Service provider (e.g. gnome-keyring)."
    ))
}

pub fn set_secret(config_dir: &Path, name: &str, value: &str) -> Result<()> {
    validate_secret_name(name)?;
    if value.is_empty() {
        return Err(CmError::Validation("secret value must not be empty".to_owned()));
    }
    if value.len() > MAX_SECRET_BYTES {
        return Err(CmError::Validation(format!(
            "secret value exceeds {MAX_SECRET_BYTES} bytes limit"
        )));
    }
    if value.chars().count() < 4 {
        warn!(
            secret = name,
            "secret value is shorter than 4 characters and will not be redacted in logs"
        );
    }

    let entry = keyring::Entry::new(KEYRING_SERVICE, name).map_err(map_keyring_err)?;
    entry.set_password(value).map_err(map_keyring_err)?;

    let mut names = load_index(config_dir)?;
    names.insert(name.to_owned());
    save_index(config_dir, &names)?;
    Ok(())
}

pub fn get_secret(name: &str) -> Result<String> {
    validate_secret_name(name)?;
    let entry = keyring::Entry::new(KEYRING_SERVICE, name).map_err(map_keyring_err)?;
    match entry.get_password() {
        Ok(val) => Ok(val),
        Err(keyring::Error::NoEntry) => Err(CmError::SecretNotFound(name.to_owned())),
        Err(e) => Err(map_keyring_err(e)),
    }
}

pub fn delete_secret(config_dir: &Path, name: &str) -> Result<()> {
    validate_secret_name(name)?;
    let entry = keyring::Entry::new(KEYRING_SERVICE, name).map_err(map_keyring_err)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {}
        Err(e) => return Err(map_keyring_err(e)),
    }

    let mut names = load_index(config_dir)?;
    if names.remove(name) {
        save_index(config_dir, &names)?;
    }
    Ok(())
}

pub fn list_secrets(config_dir: &Path, templates: &[Template]) -> Result<Vec<SecretInfo>> {
    let names = load_index(config_dir)?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let mut used_by: Vec<String> = templates
            .iter()
            .filter(|t| t.secrets.contains(&name))
            .map(|t| t.id.clone())
            .collect();
        used_by.sort();
        out.push(SecretInfo { name, used_by });
    }
    Ok(out)
}

/// Format `NAME=VALUE` shell exports using POSIX single-quote escaping.
pub fn format_secrets_env(pairs: &[(String, String)]) -> String {
    let mut out = String::new();
    for (name, val) in pairs {
        let escaped = val.replace('\'', "'\\''");
        out.push_str(&format!("export {name}='{escaped}'\n"));
    }
    out
}

/// Replace occurrences of secret values (>= 4 chars) with `***`.
pub fn redact(text: &str, values: &[String]) -> String {
    let mut active: Vec<&str> = values
        .iter()
        .map(String::as_str)
        .filter(|v| v.chars().count() >= 4)
        .collect();
    if active.is_empty() {
        return text.to_owned();
    }
    active.sort_by_key(|b| std::cmp::Reverse(b.len()));
    let mut out = text.to_owned();
    for secret in active {
        out = out.replace(secret, "***");
    }
    out
}

#[derive(Debug, Default)]
struct MemStore(Mutex<HashMap<(String, String), Vec<u8>>>);

#[derive(Debug)]
struct MemCred {
    service: String,
    user: String,
    store: Arc<MemStore>,
}

impl CredentialApi for MemCred {
    fn set_secret(&self, password: &[u8]) -> keyring::Result<()> {
        self.store
            .0
            .lock()
            .unwrap()
            .insert((self.service.clone(), self.user.clone()), password.to_vec());
        Ok(())
    }

    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        self.store
            .0
            .lock()
            .unwrap()
            .get(&(self.service.clone(), self.user.clone()))
            .cloned()
            .ok_or(keyring::Error::NoEntry)
    }

    fn delete_credential(&self) -> keyring::Result<()> {
        let removed = self
            .store
            .0
            .lock()
            .unwrap()
            .remove(&(self.service.clone(), self.user.clone()));
        if removed.is_some() {
            Ok(())
        } else {
            Err(keyring::Error::NoEntry)
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Default)]
struct MemBuilder {
    store: Arc<MemStore>,
}

impl CredentialBuilderApi for MemBuilder {
    fn build(
        &self,
        _target: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<Credential>> {
        Ok(Box::new(MemCred {
            service: service.to_owned(),
            user: user.to_owned(),
            store: Arc::clone(&self.store),
        }))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn persistence(&self) -> CredentialPersistence {
        CredentialPersistence::ProcessOnly
    }
}

static MEM_KEYRING_INIT: Once = Once::new();

/// Install a process-wide persistent in-memory keyring backend for tests.
pub fn install_in_memory_keyring() {
    MEM_KEYRING_INIT.call_once(|| {
        keyring::set_default_credential_builder(Box::new(MemBuilder::default()));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_secret_names() {
        assert!(validate_secret_name("HF_TOKEN").is_ok());
        assert!(validate_secret_name("A").is_ok());
        assert!(validate_secret_name("OPENAI_API_KEY_2").is_ok());

        assert!(validate_secret_name("").is_err());
        assert!(validate_secret_name("hf_token").is_err());
        assert!(validate_secret_name("1ABC").is_err());
        assert!(validate_secret_name("HF-TOKEN").is_err());
        assert!(validate_secret_name("CM_SECRET").is_err());
        assert!(validate_secret_name(&"A".repeat(65)).is_err());
    }

    #[test]
    fn formats_env_with_single_quotes_and_redacts() {
        let env = format_secrets_env(&[("TOK".to_owned(), "a'b'c".to_owned())]);
        assert_eq!(env, "export TOK='a'\\''b'\\''c'\n");

        let values = vec![
            "abc12345".to_owned(),
            "abc".to_owned(), // shorter than 4 chars: not redacted
        ];
        let cleaned = redact("token=abc12345 short=abc", &values);
        assert_eq!(cleaned, "token=*** short=abc");
    }

    #[test]
    fn roundtrips_secrets_with_mock_keyring() {
        install_in_memory_keyring();
        let dir = std::env::temp_dir().join(format!("cm-sec-test-{}", uuid::Uuid::new_v4()));
        set_secret(&dir, "HF_TOKEN", "hf_test_secret_123").unwrap();
        assert_eq!(get_secret("HF_TOKEN").unwrap(), "hf_test_secret_123");

        let idx_raw = std::fs::read_to_string(secrets_index_path(&dir)).unwrap();
        assert!(idx_raw.contains("HF_TOKEN"));
        assert!(!idx_raw.contains("hf_test_secret_123"));

        let list = list_secrets(&dir, &[]).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "HF_TOKEN");

        delete_secret(&dir, "HF_TOKEN").unwrap();
        assert!(matches!(
            get_secret("HF_TOKEN"),
            Err(CmError::SecretNotFound(_))
        ));
        assert!(list_secrets(&dir, &[]).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(dir);
    }
}
