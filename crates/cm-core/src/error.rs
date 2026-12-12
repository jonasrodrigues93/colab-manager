use thiserror::Error;

#[derive(Debug, Error)]
pub enum CmError {
    #[error("template '{0}' not found")]
    TemplateNotFound(String),

    #[error("template '{0}' already exists")]
    TemplateAlreadyExists(String),

    #[error("invalid template id '{0}': use lowercase letters, digits, and hyphens")]
    InvalidTemplateId(String),

    #[error("pod '{0}' not found")]
    PodNotFound(String),

    #[error("pod '{0}' already exists")]
    PodAlreadyExists(String),

    #[error("invalid pod id '{0}': use lowercase letters, digits, and hyphens")]
    InvalidPodId(String),

    #[error("session for '{0}' is already active")]
    SessionAlreadyActive(String),

    #[error("no active session for '{0}'")]
    SessionNotActive(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("secret '{0}' not found")]
    SecretNotFound(String),

    #[error("keyring error: {0}")]
    Keyring(String),

    #[error("budget guard blocked start: {0}")]
    BudgetBlocked(String),

    #[error("validation error: {0}")]
    Validation(String),

    #[error("colab error: {0}")]
    Colab(String),

    #[error("bridge error: {0}")]
    Bridge(String),

    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("yaml error: {0}")]
    Yaml(#[from] serde_yaml::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, CmError>;
