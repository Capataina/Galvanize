use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{CoreError, workspace_graph::WorkspaceGraph};

/// Stable identifier for every optimization pass in Galvanize.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PassId {
    FuseBins,
    ZeroLink,
    Stream,
    Memoize,
    MmuRollback,
    HotPatch,
    WarpTime,
}

impl PassId {
    pub const ALL: [PassId; 7] = [
        PassId::FuseBins,
        PassId::ZeroLink,
        PassId::Stream,
        PassId::Memoize,
        PassId::MmuRollback,
        PassId::HotPatch,
        PassId::WarpTime,
    ];

    pub const fn flag(self) -> &'static str {
        match self {
            PassId::FuseBins => "--fuse-bins",
            PassId::ZeroLink => "--zero-link",
            PassId::Stream => "--stream",
            PassId::Memoize => "--memoize",
            PassId::MmuRollback => "--mmu-rollback",
            PassId::HotPatch => "--hot-patch",
            PassId::WarpTime => "--warp-time",
        }
    }

    pub const fn slug(self) -> &'static str {
        match self {
            PassId::FuseBins => "fuse-bins",
            PassId::ZeroLink => "zero-link",
            PassId::Stream => "stream",
            PassId::Memoize => "memoize",
            PassId::MmuRollback => "mmu-rollback",
            PassId::HotPatch => "hot-patch",
            PassId::WarpTime => "warp-time",
        }
    }

    pub fn from_slug(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_start_matches("--");
        Self::ALL.into_iter().find(|p| p.slug() == trimmed)
    }
}

impl fmt::Display for PassId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.flag())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PassTarget {
    Build,
    Run,
    Test,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RiskTier {
    /// Pure build/link acceleration with zero test-execution semantic changes.
    ZeroRisk,
    /// Sound runtime optimization preserving identical observable test semantics.
    SemanticIdentical,
    /// Opt-in aggressive optimization with explicit semantic trade-offs.
    OptIn,
}

#[derive(Debug, Clone, Copy)]
pub struct PassDescriptor {
    pub id: PassId,
    pub summary: &'static str,
    pub targets: &'static [PassTarget],
    pub risk: RiskTier,
    pub conflicts_with: &'static [PassId],
}

impl PassDescriptor {
    pub fn supports(&self, target: PassTarget) -> bool {
        self.targets.contains(&target)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolatedItem {
    pub package: String,
    pub target: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassPlanSummary {
    pub pass: PassId,
    pub headline: String,
    pub items_transformed: usize,
    pub items_total: usize,
    pub isolated: Vec<IsolatedItem>,
}

/// Core pure metadata and planning contract implemented by every pass.
pub trait OptimizationPass: Send + Sync {
    fn descriptor(&self) -> PassDescriptor;
    fn plan(&self, workspace: &WorkspaceGraph) -> Result<PassPlanSummary, CoreError>;
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PassValidationError {
    #[error("pass {a} cannot be combined with {b}")]
    Conflict { a: PassId, b: PassId },

    #[error("pass {pass} does not support target {target:?}")]
    UnsupportedTarget { pass: PassId, target: PassTarget },

    #[error("pass {0} is not registered in this build")]
    Unregistered(PassId),
}

/// Validates that a pass subset is registered, supports the requested target,
/// and contains no mutually-exclusive pairs.
pub fn validate_selection(
    descriptors: &[PassDescriptor],
    selected: &[PassId],
    target: PassTarget,
) -> Result<(), PassValidationError> {
    let mut resolved = Vec::with_capacity(selected.len());
    for &id in selected {
        let desc = descriptors
            .iter()
            .find(|d| d.id == id)
            .ok_or(PassValidationError::Unregistered(id))?;
        if !desc.supports(target) {
            return Err(PassValidationError::UnsupportedTarget { pass: id, target });
        }
        resolved.push(*desc);
    }

    for (idx, lhs) in resolved.iter().enumerate() {
        for rhs in &resolved[idx + 1..] {
            if lhs.conflicts_with.contains(&rhs.id) || rhs.conflicts_with.contains(&lhs.id) {
                let (a, b) = if lhs.id < rhs.id {
                    (lhs.id, rhs.id)
                } else {
                    (rhs.id, lhs.id)
                };
                return Err(PassValidationError::Conflict { a, b });
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_descriptors() -> Vec<PassDescriptor> {
        vec![
            PassDescriptor {
                id: PassId::FuseBins,
                summary: "consolidate integration tests",
                targets: &[PassTarget::Test],
                risk: RiskTier::ZeroRisk,
                conflicts_with: &[],
            },
            PassDescriptor {
                id: PassId::MmuRollback,
                summary: "mmu rollback",
                targets: &[PassTarget::Test],
                risk: RiskTier::SemanticIdentical,
                conflicts_with: &[PassId::HotPatch],
            },
            PassDescriptor {
                id: PassId::HotPatch,
                summary: "hot patch",
                targets: &[PassTarget::Run, PassTarget::Test],
                risk: RiskTier::SemanticIdentical,
                conflicts_with: &[PassId::MmuRollback],
            },
        ]
    }

    #[test]
    fn validates_compatible_subset() {
        let descs = sample_descriptors();
        assert_eq!(
            validate_selection(
                &descs,
                &[PassId::FuseBins, PassId::MmuRollback],
                PassTarget::Test
            ),
            Ok(())
        );
    }

    #[test]
    fn rejects_conflicting_passes_symmetrically() {
        let descs = sample_descriptors();
        assert_eq!(
            validate_selection(
                &descs,
                &[PassId::HotPatch, PassId::MmuRollback],
                PassTarget::Test
            ),
            Err(PassValidationError::Conflict {
                a: PassId::MmuRollback,
                b: PassId::HotPatch,
            })
        );
    }

    #[test]
    fn rejects_unsupported_target() {
        let descs = sample_descriptors();
        assert_eq!(
            validate_selection(&descs, &[PassId::FuseBins], PassTarget::Build),
            Err(PassValidationError::UnsupportedTarget {
                pass: PassId::FuseBins,
                target: PassTarget::Build,
            })
        );
    }

    #[test]
    fn slug_round_trips_all_passes() {
        for pass in PassId::ALL {
            assert_eq!(PassId::from_slug(pass.slug()), Some(pass));
            assert_eq!(PassId::from_slug(pass.flag()), Some(pass));
        }
        assert_eq!(PassId::from_slug("unknown-pass"), None);
    }
}
