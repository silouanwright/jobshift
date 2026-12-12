use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to read {path}: {source}")]
    ReadFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to write {path}: {source}")]
    WriteFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse config {path}: {source}")]
    ParseConfig {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error("invalid duration '{input}' (expected e.g. 30m, 4h, 1d)")]
    InvalidDuration { input: String },

    #[error("invalid byte size '{input}' (expected e.g. 6G, 1536M)")]
    InvalidSize { input: String },

    #[error("invalid regex '{pattern}': {source}")]
    InvalidRegex {
        pattern: String,
        #[source]
        source: regex::Error,
    },

    #[error("invalid usage: {0}")]
    Usage(String),

    #[error("queue backend unavailable: {0}")]
    BackendUnavailable(String),

    #[error("command '{cmd}' failed: {detail}")]
    CommandFailed { cmd: String, detail: String },

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl Error {
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::Usage(_) | Error::InvalidDuration { .. } | Error::InvalidSize { .. } => 2,
            _ => 1,
        }
    }
}
