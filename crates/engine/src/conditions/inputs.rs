//! Typed inputs for conditions. Only facts supplied by the runtime can be read.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bevy::prelude::World;
use condition_rules::{FormId, RuntimeQuery, UnknownReason};

use crate::actor_drive::ActorDrive;
use crate::world::components::FormId as PlacedId;

use super::single;

/// A named input on one reference's animation graph.
#[derive(Debug, Clone, Copy)]
pub enum AnimationValue {
    /// A boolean, also readable as an integer.
    Bool(bool),
    /// A signed graph integer.
    Int(i32),
    /// A floating point graph value.
    Float(f32),
}

/// One inventory stack with its complete set of resolved keywords.
#[derive(Debug, Clone)]
pub struct InventoryStack {
    /// Number of items in the stack.
    pub count: u32,
    /// Keywords on the item, independent of the stack size.
    pub keywords: HashSet<FormId>,
}

/// The day at the start of the clock. Creation Kit wiki, GetDayOfWeek (10623).
#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum Weekday {
    /// Day zero.
    Sunday = 0,
    /// Day one.
    Monday,
    /// Day two.
    Tuesday,
    /// Day three.
    Wednesday,
    /// Day four.
    Thursday,
    /// Day five.
    Friday,
    /// Day six.
    Saturday,
}

type Graphs = HashMap<FormId, HashMap<String, AnimationValue>>;

/// Additional runtime state. Maps are shared until a caller updates them. An absent inventory
/// differs from a complete, empty inventory. Graphs can be partial.
#[derive(Debug, Default, Clone)]
pub struct RuntimeInputs {
    graphs: Arc<Graphs>,
    inventories: Arc<HashMap<FormId, Vec<InventoryStack>>>,
    calendar: Option<(Weekday, f64)>,
    speeds: HashMap<FormId, Option<f32>>,
}

impl RuntimeInputs {
    /// Replace all known graph inputs for this reference. Names are exact.
    pub fn set_graph(&mut self, id: FormId, variables: HashMap<String, AnimationValue>) {
        Arc::make_mut(&mut self.graphs).insert(id, variables);
    }

    /// Publish a complete inventory. Leave partial inventories absent.
    pub fn set_inventory(&mut self, id: FormId, stacks: Vec<InventoryStack>) {
        Arc::make_mut(&mut self.inventories).insert(id, stacks);
    }

    /// Forget the published graph and inventory when their reference leaves the runtime.
    pub fn remove_reference(&mut self, id: FormId) {
        Arc::make_mut(&mut self.graphs).remove(&id);
        Arc::make_mut(&mut self.inventories).remove(&id);
        self.speeds.remove(&id);
    }

    /// Set the starting weekday and the number of midnights since then. A live GameClock
    /// supplies its own midnight count when the moment is captured.
    pub fn set_calendar(&mut self, start: Weekday, midnights: f64) {
        self.calendar = Some((start, midnights));
    }

    pub(super) fn capture(&mut self, world: &mut World, days: Option<f64>) {
        if let (Some((_, elapsed)), Some(days)) = (&mut self.calendar, days) {
            *elapsed = days;
        }
        // Speed is a graph input in this engine. Duplicate live references are ambiguous.
        let mut drives = world.query::<(&PlacedId, &ActorDrive)>();
        for (id, drive) in drives.iter(world) {
            self.speeds
                .entry(FormId(id.0))
                .and_modify(|speed| *speed = None)
                .or_insert_with(|| drive.animation_speed());
        }
    }

    fn variable(&self, id: FormId, name: &str) -> Option<AnimationValue> {
        if let Some(value) = self.graphs.get(&id).and_then(|graph| graph.get(name)) {
            return Some(*value);
        }
        // GetAnimationVariableFloat (25074) and List of Animation Variables (23193).
        if name == "Speed" {
            return self
                .speeds
                .get(&id)
                .copied()
                .flatten()
                .map(AnimationValue::Float);
        }
        None
    }

    pub(super) fn has_inventory(&self, subject: Option<FormId>) -> bool {
        subject.is_some_and(|id| self.inventories.contains_key(&id))
    }

    pub(super) fn answer(&self, query: RuntimeQuery<'_>) -> Result<f32, UnknownReason> {
        let subject = || query.scope.subject.ok_or(UnknownReason::NoSubject);
        match query.function {
            // GetGraphVariableFloat (23548), GetGraphVariableInt (23107), GetIsInjured (10914).
            447 | 675 | 645
                if !self.graphs.is_empty()
                    || (query.function == 447 && !self.speeds.is_empty()) =>
            {
                let id = subject()?;
                let name = if query.function == 645 {
                    "Injured"
                } else {
                    query.parameters[0]
                        .text
                        .as_deref()
                        .filter(|name| !name.is_empty())
                        .ok_or(UnknownReason::ParameterMissing(0))?
                };
                match (query.function, self.variable(id, name)) {
                    (447, Some(AnimationValue::Float(value))) => Ok(value),
                    (675, Some(AnimationValue::Int(value))) => Ok(single(f64::from(value))),
                    (675 | 645, Some(AnimationValue::Bool(value))) => {
                        Ok(f32::from(u8::from(value)))
                    }
                    _ => Err(UnknownReason::Fact(
                        "the requested animation variable and type",
                    )),
                }
            }
            // GetKeywordItemCount (10963) counts items rather than distinct stacks.
            465 if !self.inventories.is_empty() => {
                if query.uses_aliases || query.uses_package_data {
                    return Err(UnknownReason::Unsettled(
                        "how the keyword argument is bound",
                    ));
                }
                let id = subject()?;
                let keyword = query.parameters[0]
                    .form
                    .ok_or(UnknownReason::ParameterMissing(0))?;
                let stacks = self
                    .inventories
                    .get(&id)
                    .ok_or(UnknownReason::Fact("the complete inventory"))?;
                let count = stacks
                    .iter()
                    .filter(|stack| stack.keywords.contains(&keyword))
                    .try_fold(0_u32, |sum, stack| sum.checked_add(stack.count))
                    .ok_or(UnknownReason::Fact("a representable item count"))?;
                Ok(single(f64::from(count)))
            }
            // GetDayOfWeek (10623). The clock alone does not establish day zero.
            170 => {
                let (start, days) = self.calendar.ok_or(UnknownReason::Function)?;
                if !days.is_finite() || days.fract() != 0.0 || days.abs() >= 9_007_199_254_740_992.0
                {
                    return Err(UnknownReason::Fact("an exact midnight count"));
                }
                Ok(single(
                    (days.rem_euclid(7.0) + f64::from(start as u8)).rem_euclid(7.0),
                ))
            }
            _ => Err(UnknownReason::Function),
        }
    }
}
