//! Optional runtime providers captured with the rest of a condition evaluation.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use bevy::prelude::Resource;
use condition_rules::{ConditionFunction, RuntimeQuery, UnknownReason};

type Provider = dyn Fn(RuntimeQuery<'_>) -> Result<f32, UnknownReason> + Send + Sync;

/// Providers for function numbers outside the built-in table. Install as a Bevy resource or
/// pass directly to [`super::EngineFacts::with_providers`]. Capture immutable input data in
/// each provider. Replace the provider when its data changes, so older moments keep their data.
#[derive(Resource, Clone, Default)]
pub struct RuntimeConditions {
    functions: Arc<BTreeMap<u16, Arc<Provider>>>,
}

impl fmt::Debug for RuntimeConditions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.functions.keys()).finish()
    }
}

/// Why a provider could not be registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderError {
    /// The evaluator owns this number.
    BuiltIn(u16),
    /// Another provider already supplies the number.
    Occupied(u16),
}

impl RuntimeConditions {
    /// Supply a function from a snapshot of runtime state. Return an explicit unknown reason
    /// for missing inputs. The provider cannot replace a built-in or an existing registration.
    pub fn register(
        &mut self,
        function: u16,
        provider: impl Fn(RuntimeQuery<'_>) -> Result<f32, UnknownReason> + Send + Sync + 'static,
    ) -> Result<(), ProviderError> {
        if ConditionFunction::from_number(function).is_some() {
            return Err(ProviderError::BuiltIn(function));
        }
        if self.functions.contains_key(&function) {
            return Err(ProviderError::Occupied(function));
        }
        Arc::make_mut(&mut self.functions).insert(function, Arc::new(provider));
        Ok(())
    }

    /// Remove a registration for subsequent evaluations. Captured moments retain their providers.
    pub fn remove(&mut self, function: u16) -> bool {
        Arc::make_mut(&mut self.functions)
            .remove(&function)
            .is_some()
    }

    pub(super) fn answer(&self, query: RuntimeQuery<'_>) -> Result<f32, UnknownReason> {
        let provider = self
            .functions
            .get(&query.function)
            .ok_or(UnknownReason::Function)?;
        provider(query)
    }
}
