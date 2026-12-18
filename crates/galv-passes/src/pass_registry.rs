use galv_core::pass_contract::{
    PassDescriptor, PassId, PassTarget, PassValidationError, validate_selection,
};
use galv_engine::EnginePass;

use crate::{fuse_bins::FuseBinsPass, stream::StreamPass, zero_link::ZeroLinkPass};

/// Central registry of all compiled-in optimization passes.
///
/// Adding a future pass (`--zero-link`, `--stream`, `--memoize`, ...) requires only
/// implementing `EnginePass` in its own sibling file + folder and registering 1 line here.
pub struct PassRegistry {
    passes: Vec<Box<dyn EnginePass>>,
}

impl PassRegistry {
    pub fn with_defaults() -> Self {
        let mut reg = Self { passes: Vec::new() };
        reg.register(Box::new(FuseBinsPass::default()));
        reg.register(Box::new(ZeroLinkPass));
        reg.register(Box::new(StreamPass));
        reg
    }

    pub fn register(&mut self, pass: Box<dyn EnginePass>) {
        self.passes.push(pass);
    }

    pub fn descriptors(&self) -> Vec<PassDescriptor> {
        self.passes.iter().map(|p| p.descriptor()).collect()
    }

    pub fn all_for_target(&self, target: PassTarget) -> Vec<&dyn EnginePass> {
        self.passes
            .iter()
            .filter(|p| p.descriptor().supports(target))
            .map(|p| p.as_ref())
            .collect()
    }

    pub fn get(&self, id: PassId) -> Option<&dyn EnginePass> {
        self.passes
            .iter()
            .find(|p| p.descriptor().id == id)
            .map(|p| p.as_ref())
    }

    pub fn resolve<'a>(
        &'a self,
        selected: &[PassId],
        target: PassTarget,
    ) -> Result<Vec<&'a dyn EnginePass>, PassValidationError> {
        self.validate(selected, target)?;
        let mut resolved = Vec::with_capacity(selected.len());
        for &id in selected {
            let pass = self.get(id).ok_or(PassValidationError::Unregistered(id))?;
            resolved.push(pass);
        }
        Ok(resolved)
    }

    pub fn validate(
        &self,
        selected: &[PassId],
        target: PassTarget,
    ) -> Result<(), PassValidationError> {
        let descriptors = self.descriptors();
        validate_selection(&descriptors, selected, target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_exposes_fuse_bins_zero_link_and_stream() {
        let reg = PassRegistry::with_defaults();
        assert!(reg.get(PassId::FuseBins).is_some());
        assert!(reg.get(PassId::ZeroLink).is_some());
        assert!(reg.get(PassId::Stream).is_some());
        assert_eq!(
            reg.validate(
                &[PassId::FuseBins, PassId::ZeroLink, PassId::Stream],
                PassTarget::Test
            ),
            Ok(())
        );
        assert_eq!(reg.validate(&[PassId::ZeroLink], PassTarget::Build), Ok(()));
        assert_eq!(reg.validate(&[PassId::ZeroLink], PassTarget::Run), Ok(()));
        assert!(matches!(
            reg.validate(&[PassId::FuseBins], PassTarget::Build),
            Err(PassValidationError::UnsupportedTarget { .. })
        ));
        assert!(matches!(
            reg.validate(&[PassId::Stream], PassTarget::Build),
            Err(PassValidationError::UnsupportedTarget { .. })
        ));
    }
}
