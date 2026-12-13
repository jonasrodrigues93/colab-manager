use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};

use chrono::{DateTime, Utc};
use keyring::credential::{Credential, CredentialApi, CredentialBuilderApi, CredentialPersistence};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::db::Database;
use crate::error::{CmError, Result};
use crate::models::Template;

const KEYRING_SERVICE: &str = "colab-manager";
const MAX_SECRET_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretInfo {
    pub name: String,
    pub used_by: Vec<String>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SecretsIndex {
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    updated: BTreeMap<String, DateTime<Utc>>,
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

type SecretIndexData = (BTreeSet<String>, BTreeMap<String, DateTime<Utc>>);

fn load_index(config_dir: &Path) -> Result<SecretIndexData> {
    let path = secrets_index_path(config_dir);
    if !path.exists() {
        return Ok((BTreeSet::new(), BTreeMap::new()));
    }
    let raw = std::fs::read_to_string(&path)?;
    if raw.trim().is_empty() {
        return Ok((BTreeSet::new(), BTreeMap::new()));
    }
    let idx: SecretsIndex = serde_yaml::from_str(&raw)?;
    Ok((idx.names.into_iter().collect(), idx.updated))
}

fn save_index(
    config_dir: &Path,
    names: &BTreeSet<String>,
    updated: &BTreeMap<String, DateTime<Utc>>,
) -> Result<()> {
    std::fs::create_dir_all(config_dir)?;
    let path = secrets_index_path(config_dir);
    let tmp_path = config_dir.join(".secrets.yaml.tmp");
    let idx = SecretsIndex {
        names: names.iter().cloned().collect(),
        updated: updated.clone(),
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
        return Err(CmError::Validation(
            "secret value must not be empty".to_owned(),
        ));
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

    let (mut names, mut updated) = load_index(config_dir)?;
    names.insert(name.to_owned());
    updated.insert(name.to_owned(), Utc::now());
    save_index(config_dir, &names, &updated)?;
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

    let (mut names, mut updated) = load_index(config_dir)?;
    let removed_name = names.remove(name);
    let removed_ts = updated.remove(name).is_some();
    if removed_name || removed_ts {
        save_index(config_dir, &names, &updated)?;
    }
    Ok(())
}

pub fn list_secrets(config_dir: &Path, templates: &[Template]) -> Result<Vec<SecretInfo>> {
    let (names, updated) = load_index(config_dir)?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let mut used_by: Vec<String> = templates
            .iter()
            .filter(|t| t.secrets.contains(&name))
            .map(|t| t.id.clone())
            .collect();
        used_by.sort();
        let updated_at = updated.get(&name).copied();
        out.push(SecretInfo {
            name,
            used_by,
            updated_at,
        });
    }
    Ok(out)
}

/// Return secret names referenced by one or more templates that are not currently
/// present in the OS keyring index.
pub fn list_missing_secrets(config_dir: &Path, templates: &[Template]) -> Result<Vec<SecretInfo>> {
    let (stored, _) = load_index(config_dir)?;
    let mut missing: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for t in templates {
        for sec in &t.secrets {
            if !stored.contains(sec) {
                missing.entry(sec.clone()).or_default().push(t.id.clone());
            }
        }
    }
    Ok(missing
        .into_iter()
        .map(|(name, mut used_by)| {
            used_by.sort();
            used_by.dedup();
            SecretInfo {
                name,
                used_by,
                updated_at: None,
            }
        })
        .collect())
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
/// Mask credentials that tools may print, so they never reach logs, events,
/// the UI or API errors:
/// - values of `name=value` pairs whose name contains `token`, `secret`,
///   `password` or `api_key`/`apikey` (URL query strings, env dumps);
/// - `Bearer <value>`;
/// - JWTs (`eyJ….….…`) and Google OAuth tokens (`ya29.…`, `1//…`).
pub fn redact_credentials(text: &str) -> String {
    const MASK: &str = "***";
    fn is_tok(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '+' | '/' | '%')
    }
    fn is_name(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
    }
    fn sensitive(name: &str) -> bool {
        let n = name.to_ascii_lowercase();
        n.contains("token")
            || n.contains("secret")
            || n.contains("password")
            || n.contains("api_key")
            || n.contains("apikey")
    }
    fn is_jwt(t: &str) -> bool {
        t.starts_with("eyJ") && t.split('.').filter(|p| !p.is_empty()).count() >= 2
    }

    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // name=value with a sensitive name
        if c == '=' {
            let name: String = {
                let mut rev: Vec<char> = out.chars().rev().take_while(|ch| is_name(*ch)).collect();
                rev.reverse();
                rev.into_iter().collect()
            };
            if !name.is_empty() && sensitive(&name) {
                out.push('=');
                let mut v = i + 1;
                while v < chars.len() && is_tok(chars[v]) {
                    v += 1;
                }
                if v > i + 1 {
                    out.push_str(MASK);
                }
                i = v;
                continue;
            }
        }
        // Bearer <token>
        if (c == 'B' || c == 'b')
            && chars[i..]
                .iter()
                .take(7)
                .collect::<String>()
                .eq_ignore_ascii_case("bearer ")
        {
            out.extend(&chars[i..i + 7]);
            let mut v = i + 7;
            while v < chars.len() && is_tok(chars[v]) {
                v += 1;
            }
            if v > i + 7 {
                out.push_str(MASK);
            }
            i = v;
            continue;
        }
        // Standalone token-looking words: JWT, ya29.*, 1//*
        if is_tok(c) && (i == 0 || !is_tok(chars[i - 1])) {
            let mut v = i;
            while v < chars.len() && is_tok(chars[v]) {
                v += 1;
            }
            let word: String = chars[i..v].iter().collect();
            if is_jwt(&word)
                || (word.starts_with("ya29.") && word.len() > 10)
                || (word.starts_with("1//") && word.len() > 10)
            {
                out.push_str(MASK);
                i = v;
                continue;
            }
            out.push_str(&word);
            i = v;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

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

/// Keyring backend that keeps values in the daemon's SQLite database, for
/// hosts without an OS keyring (containers, headless servers).
struct SqliteCred {
    service: String,
    user: String,
    db: Database,
}

fn sqlite_err(e: CmError) -> keyring::Error {
    keyring::Error::PlatformFailure(Box::new(e))
}

impl CredentialApi for SqliteCred {
    fn set_secret(&self, password: &[u8]) -> keyring::Result<()> {
        self.db
            .set_secret_value(&self.service, &self.user, password)
            .map_err(sqlite_err)
    }

    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        self.db
            .secret_value(&self.service, &self.user)
            .map_err(sqlite_err)?
            .ok_or(keyring::Error::NoEntry)
    }

    fn delete_credential(&self) -> keyring::Result<()> {
        if self
            .db
            .delete_secret_value(&self.service, &self.user)
            .map_err(sqlite_err)?
        {
            Ok(())
        } else {
            Err(keyring::Error::NoEntry)
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct SqliteBuilder {
    db: Database,
}

impl std::fmt::Debug for SqliteCred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteCred")
            .field("service", &self.service)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for SqliteBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SqliteBuilder")
    }
}

impl CredentialBuilderApi for SqliteBuilder {
    fn build(
        &self,
        _target: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<Credential>> {
        Ok(Box::new(SqliteCred {
            service: service.to_owned(),
            user: user.to_owned(),
            db: self.db.clone(),
        }))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn persistence(&self) -> CredentialPersistence {
        CredentialPersistence::UntilDelete
    }
}

/// Environment variable that selects where secret values are kept:
/// `keyring` (default, the OS keyring) or `sqlite` (the daemon's database).
pub const SECRETS_BACKEND_ENV: &str = "CM_SECRETS_BACKEND";

/// Apply `CM_SECRETS_BACKEND`. Returns the backend in use.
pub fn install_secrets_backend(db: &Database) -> Result<&'static str> {
    match std::env::var(SECRETS_BACKEND_ENV)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "keyring" => Ok("keyring"),
        "sqlite" => {
            install_sqlite_keyring(db.clone());
            Ok("sqlite")
        }
        other => Err(CmError::Validation(format!(
            "invalid {SECRETS_BACKEND_ENV}={other:?}: expected keyring or sqlite"
        ))),
    }
}

/// Keep secret values in `db` instead of the OS keyring, process-wide.
pub fn install_sqlite_keyring(db: Database) {
    keyring::set_default_credential_builder(Box::new(SqliteBuilder { db }));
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

    #[test]
    fn sqlite_backend_stores_and_deletes_values() {
        let db = Database::open_in_memory().unwrap();
        let builder = SqliteBuilder { db: db.clone() };
        let cred = builder.build(None, KEYRING_SERVICE, "HF_TOKEN").unwrap();
        assert!(matches!(cred.get_secret(), Err(keyring::Error::NoEntry)));

        cred.set_secret(b"hf_first").unwrap();
        cred.set_secret(b"hf_second").unwrap();
        assert_eq!(cred.get_secret().unwrap(), b"hf_second");
        // Another credential for the same name sees the same row.
        let again = builder.build(None, KEYRING_SERVICE, "HF_TOKEN").unwrap();
        assert_eq!(again.get_secret().unwrap(), b"hf_second");

        cred.delete_credential().unwrap();
        assert!(matches!(cred.get_secret(), Err(keyring::Error::NoEntry)));
        assert!(matches!(cred.delete_credential(), Err(keyring::Error::NoEntry)));
    }

    #[test]
    fn redact_credentials_masks_known_shapes() {
        let url = "Upload failed: 500 for url: https://8080-gpu.colab.dev/api/contents/x.json?authuser=0&colab-runtime-proxy-token=eyJhbGciOiJFUzI1NiJ9.eyJhdWQiOiJncHUifQ.MZveK9a77RSQ&x=1";
        let out = redact_credentials(url);
        assert!(!out.contains("eyJ"), "{out}");
        assert!(out.contains("colab-runtime-proxy-token=***&x=1"), "{out}");
        assert!(out.contains("authuser=0"), "{out}");

        let out = redact_credentials("Authorization: Bearer ya29.a0AfH6SMBxyz123 done");
        assert_eq!(out, "Authorization: Bearer *** done");

        let out = redact_credentials(
            "tok ya29.a0AfH6SMBxyz123 and 1//0gAbCdEfGhIj and HF_TOKEN=hf_abc123 PASSWORD=x",
        );
        assert_eq!(out, "tok *** and *** and HF_TOKEN=*** PASSWORD=***");

        let plain = "install exited with code 3 (exit status: 1) key=value";
        assert_eq!(redact_credentials(plain), plain);
    }
}
