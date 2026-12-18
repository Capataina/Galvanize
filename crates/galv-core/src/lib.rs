pub mod galv_config;
pub mod pass_contract;
pub mod progress_events;
pub mod run_metrics;
pub mod workspace_graph;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("failed to execute cargo metadata: {0}")]
    CargoMetadataIo(#[from] std::io::Error),

    #[error("cargo metadata exited with status {status}: {stderr}")]
    CargoMetadataFailed { status: i32, stderr: String },

    #[error("failed to parse cargo metadata JSON: {0}")]
    CargoMetadataParse(#[from] serde_json::Error),

    #[error("failed to parse galv.toml: {0}")]
    ConfigParse(#[from] toml::de::Error),

    #[error("unknown workspace package specification: {0}")]
    UnknownPackage(String),

    #[error("invalid pass selection: {0}")]
    PassValidation(#[from] pass_contract::PassValidationError),
}
