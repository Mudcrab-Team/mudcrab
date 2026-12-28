//! Optional runtime providers captured with the rest of a condition evaluation.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use bevy::prelude::{Resource, World};

use super::RuntimeInputs;
use condition_rules::{ConditionFunction, RuntimeQuery, UnknownReason};

type Provider = dyn Fn(RuntimeQuery<'_>) -> Result<f32, UnknownReason> + Send + Sync;

/// Providers for function numbers outside the built-in table. Install as a Bevy resource or
/// pass directly to [`super::EngineFacts::with_providers`]. Capture immutable input data in
/// each provider. Replace the provider when its data changes, so older moments keep their data.
#[derive(Resource, Clone, Default)]
pub struct RuntimeConditions {
    pub(super) inputs: RuntimeInputs,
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
    /// Publish typed inputs. Explicit callbacks have priority over these readers.
    pub fn inputs_mut(&mut self) -> &mut RuntimeInputs {
        &mut self.inputs
    }

    pub(super) fn capture(world: &mut World, days: Option<f64>) -> Self {
        // silent-ok: the world can have no plugin providers.
        let mut snapshot = world.get_resource::<Self>().cloned().unwrap_or_default();
        snapshot.inputs.capture(world, days);
        snapshot
    }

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

    pub(super) fn registered(&self, function: u16) -> bool {
        self.functions.contains_key(&function)
    }

    pub(super) fn answer(&self, query: RuntimeQuery<'_>) -> Option<Result<f32, UnknownReason>> {
        if let Some(provider) = self.functions.get(&query.function) {
            return Some(provider(query));
        }
        match query.function {
            465 if !self.inputs.has_inventory(query.scope.subject) => None,
            261 | 497 => None,
            _ => match self.inputs.answer(query) {
                Err(UnknownReason::Function) => None,
                result => Some(result),
            },
        }
    }
}
