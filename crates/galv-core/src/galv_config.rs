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
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PassesConfig {
    #[serde(default)]
    pub enabled: Vec<PassId>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FuseBinsConfig {
    /// Target names (without `.rs`) that should always stay standalone.
    #[serde(default)]
    pub exclude: Vec<String>,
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_galv_toml_config() {
        let raw = r#"
[passes]
enabled = ["fuse-bins"]

[fuse_bins]
exclude = ["slow_custom"]
"#;
        let cfg: GalvConfig = toml::from_str(raw).expect("valid config");
        assert_eq!(cfg.passes.enabled, vec![PassId::FuseBins]);
        assert_eq!(cfg.fuse_bins.exclude, vec!["slow_custom"]);
    }
}
