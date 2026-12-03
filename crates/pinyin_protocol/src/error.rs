use serde::{Deserialize, Serialize};

/// Closed 12-variant error taxonomy (`E-01`–`E-12`) shared across all PinyinInput crates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum ImeError {
    #[error("E-01 InvalidInput: {0}")]
    InvalidInput(String),
    #[error("E-02 InvalidConfig: {0}")]
    InvalidConfig(String),
    #[error("E-03 InvalidImportFormat: {0}")]
    InvalidImportFormat(String),
    #[error("E-04 LexiconCorrupted: {0}")]
    LexiconCorrupted(String),
    #[error("E-05 StorageIoFailure: {0}")]
    StorageIoFailure(String),
    #[error("E-06 StorageSchemaMismatch: {0}")]
    StorageSchemaMismatch(String),
    #[error("E-07 IpcUnavailable: {0}")]
    IpcUnavailable(String),
    #[error("E-08 IpcTimeout: {0}")]
    IpcTimeout(String),
    #[error("E-09 IpcProtocolViolation: {0}")]
    IpcProtocolViolation(String),
    #[error("E-10 IpcVersionMismatch: {0}")]
    IpcVersionMismatch(String),
    #[error("E-11 ElevationRequired: {0}")]
    ElevationRequired(String),
    #[error("E-12 RegistrationFailure: {0}")]
    RegistrationFailure(String),
}

impl ImeError {
    /// Returns the stable error identifier (`"E-01"` ..= `"E-12"`).
    pub const fn error_id(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "E-01",
            Self::InvalidConfig(_) => "E-02",
            Self::InvalidImportFormat(_) => "E-03",
            Self::LexiconCorrupted(_) => "E-04",
            Self::StorageIoFailure(_) => "E-05",
            Self::StorageSchemaMismatch(_) => "E-06",
            Self::IpcUnavailable(_) => "E-07",
            Self::IpcTimeout(_) => "E-08",
            Self::IpcProtocolViolation(_) => "E-09",
            Self::IpcVersionMismatch(_) => "E-10",
            Self::ElevationRequired(_) => "E-11",
            Self::RegistrationFailure(_) => "E-12",
        }
    }
}
