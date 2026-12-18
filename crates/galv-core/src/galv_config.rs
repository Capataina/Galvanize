use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{CoreError, pass_contract::PassId};

/// Optional repository-level configuration stored in `galv.toml`.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct GalvConfig {
    #[serde(default)]
    pub passes: PassesConfig,
    #[serde(default)]
    pub fuse_bins: FuseBinsConfig,
    #[serde(default)]
    pub zero_link: ZeroLinkConfig,
    #[serde(default)]
    pub stream: StreamConfig,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PassesConfig {
    /// When `Some(vec![])`, explicitly runs vanilla `cargo test` (no passes).
    /// When `None` (absent from `galv.toml`), CLI falls back to its default pass.
    #[serde(default)]
    pub enabled: Option<Vec<PassId>>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FuseBinsConfig {
    /// Target names (without `.rs`) that should always stay standalone.
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZeroLinkConfig {
    /// Soft LRU cache budget in megabytes for `target/galv/dep-bundles/` (default 2048 MB).
    #[serde(default = "default_max_cache_mb")]
    pub max_cache_mb: u64,
    /// Optional package names where `--zero-link` should always pass through to static linking.
    #[serde(default)]
    pub exclude_crates: Vec<String>,
}

fn default_max_cache_mb() -> u64 {
    2048
}

impl Default for ZeroLinkConfig {
    fn default() -> Self {
        Self {
            max_cache_mb: default_max_cache_mb(),
            exclude_crates: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamConfig {
    /// Optional cap on concurrent test-binary workers during post-compile execution.
    /// `None` uses the adaptive core budget `(cores / 2).clamp(2, 6)`.
    #[serde(default)]
    pub max_jobs: Option<usize>,
    /// Whether to read/write `target/galv/stream-history.json` for fail-fast + LPT scheduling.
    #[serde(default = "default_true")]
    pub history: bool,
}

fn default_true() -> bool {
    true
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            max_jobs: None,
            history: true,
        }
    }
}

impl GalvConfig {
    pub fn load_optional(workspace_root: &Path) -> Result<Self, CoreError> {
        let path = workspace_root.join("galv.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)?;
        Ok(toml::from_str(&raw)?)
    }

    /// Atomically updates `[passes].enabled` inside `<workspace_root>/galv.toml` while preserving
    /// any existing `[fuse_bins]` / `[zero_link]` sections cleanly.
    pub fn save_enabled_passes(workspace_root: &Path, passes: &[PassId]) -> Result<(), CoreError> {
        let mut cfg = Self::load_optional(workspace_root)?;
        cfg.passes.enabled = Some(passes.to_vec());
        let path = workspace_root.join("galv.toml");
        let serialized = toml::to_string_pretty(&cfg).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("failed to serialize galv.toml: {e}"),
            )
        })?;
        let tmp = workspace_root.join(format!(".galv.toml.{}.tmp", std::process::id()));
        fs::write(&tmp, serialized)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_galv_toml_config() {
        let raw = r#"
[passes]
enabled = ["fuse-bins", "stream"]

[fuse_bins]
exclude = ["slow_custom"]

[stream]
max_jobs = 4
history = false
"#;
        let cfg: GalvConfig = toml::from_str(raw).expect("valid config");
        assert_eq!(
            cfg.passes.enabled,
            Some(vec![PassId::FuseBins, PassId::Stream])
        );
        assert_eq!(cfg.fuse_bins.exclude, vec!["slow_custom"]);
        assert_eq!(cfg.stream.max_jobs, Some(4));
        assert!(!cfg.stream.history);
    }
}
