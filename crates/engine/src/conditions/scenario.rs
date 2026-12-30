//! One evaluation's observations. No writes to the world or to the source pack.

use super::{EngineFacts, FormId, HashMap, RuntimeQuery, UnknownReason};

/// Observations about two actors in order. A missing observation is never a negative.
#[derive(Clone, Debug, Default)]
pub struct ActorPair {
    /// Detection by the first actor of the second.
    pub detected: Option<bool>,
    /// Hostility of the first actor toward the second.
    pub hostile: Option<bool>,
    /// Reported tendency to attack. Preserve the numeric scale.
    pub attack_desire: Option<f32>,
    /// Resolved actor-level relation, independent of individual faction entries.
    pub relation: Option<Relation>,
}

/// GetFactionRelation (10723).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Relation {
    /// Neutral.
    Neutral = 0,
    /// Enemy.
    Enemy = 1,
    /// Ally.
    Ally = 2,
    /// Friend.
    Friend = 3,
}

/// Facts observed for one actor at the time of the evaluation.
#[derive(Clone, Debug, Default)]
pub struct ActorObservation {
    /// Injury flag sampled on this actor.
    pub injured: Option<bool>,
    /// Disease status when the underlying effects are unavailable.
    pub diseased: Option<bool>,
    /// Current procedure code as observed, without underlying package identifiers.
    pub procedure: Option<i8>,
    /// Current inventory weight and carrying capacity measured together.
    pub load: Option<(f32, f32)>,
    /// Active effects and whether each originates from a disease spell. Supply a complete list.
    pub disease_sources: Option<Vec<bool>>,
    /// Current dialogue speech, excluding scene playback.
    pub speaking: Option<bool>,
    /// Player action being reacted to. Supply zero for an idle AI process.
    pub reaction: Option<u16>,
    /// Previous left and right weapon animation types.
    pub previous_hands: [Option<i32>; 2],
    /// Resolved crime faction. Leave absent for an unknown affiliation.
    pub crime_faction: Option<FormId>,
    /// Final clothing valuation including slot coverage.
    pub clothing: Option<f32>,
    /// Player intimidation capability observed for this actor.
    pub intimidatable: Option<bool>,
}

/// One camera event. The categorical values use the converter's parameter namespace.
#[derive(Clone, Debug, Default)]
pub struct CameraObservation {
    /// Reference from which directional measurements were taken.
    pub target: Option<FormId>,
    /// Measured target distance in game units.
    pub distance: Option<f32>,
    /// Camera event action code.
    pub action: Option<u32>,
    /// Observed projectile category.
    pub projectile: Option<u32>,
    /// Observed delivery category.
    pub delivery: Option<u32>,
    /// Observed casting category.
    pub casting: Option<u32>,
}

/// State for a single condition invocation. Actor keys refer to placed references.
#[derive(Clone, Debug, Default)]
pub struct ConditionScenario {
    /// Optional snapshot of typed activity, spell and named graph readings.
    pub inputs: super::RuntimeInputs,
    /// Direct HasLoaded3D results, including explicit player observations.
    pub loaded_models: HashMap<FormId, bool>,
    /// Reference distances in game units, keyed by the calling reference and its target.
    pub distances: HashMap<(FormId, FormId), f32>,
    /// Direct GetInFaction readings by actor and faction, independent of rank.
    pub memberships: HashMap<(FormId, FormId), bool>,
    /// Direct GetDead readings keyed by actor reference.
    pub dead: HashMap<FormId, bool>,
    /// Base values before modifiers, keyed by actor and actor value number.
    pub base_values: HashMap<(FormId, i32), f32>,
    /// Current modified values keyed by actor and actor value number.
    pub current_values: HashMap<(FormId, i32), f32>,
    /// Counts with carried and worn quantities reported separately.
    pub inventory: HashMap<(FormId, FormId), super::ItemCount>,
    /// Direct GetEquipped results for individual items.
    pub equipped: HashMap<(FormId, FormId), bool>,
    /// Highest stage reported for each observed quest.
    pub stages: HashMap<FormId, u16>,
    /// Explicit completion flags, including skipped stages.
    pub stage_flags: HashMap<(FormId, i32), bool>,
    /// Running status is independent of stage progress.
    pub running: HashMap<FormId, bool>,
    /// Observed day of the week, zero for Sunday. Independent of the calendar anchor.
    pub weekday: Option<super::Weekday>,
    /// Observed player camera mode, independent of the actor being evaluated.
    pub first_person: Option<bool>,
    /// Decimal hour within the current day. Only validated values can be applied.
    pub hour: Option<f64>,
    /// Opponent by subject.
    pub opponents: HashMap<FormId, FormId>,
    /// Actors observed without an opponent. Missing observations leave live targets intact.
    pub no_opponent: super::HashSet<FormId>,
    /// Event references by signed run-on argument.
    pub events: HashMap<i32, FormId>,
    /// Directed pairs, keyed by observer then observed actor.
    pub pairs: HashMap<(FormId, FormId), ActorPair>,
    /// Per-actor observations.
    pub actors: HashMap<FormId, ActorObservation>,
    /// The explicitly observed actor greeting the player. Separate from general speech.
    pub player_greeter: Option<FormId>,
    /// Target and projected survival for one incoming physical hit on the player's evaluation.
    pub physical_hit: Option<(FormId, bool)>,
    /// Most recent hostile actor in combat with the player.
    pub last_hostile: Option<FormId>,
    /// The effect instance being evaluated and its dual-cast flag.
    pub effect: Option<(FormId, bool)>,
    /// Numeric legacy variables by quest and exact name. Separate from VM properties.
    pub legacy: HashMap<FormId, HashMap<String, f32>>,
    /// Data for this camera event only.
    pub camera: CameraObservation,
    /// Obstacle distances from the camera target, right, left, back and front, in game units.
    pub clearance: HashMap<FormId, [Option<f32>; 4]>,
}

fn truth(value: bool) -> f32 {
    f32::from(u8::from(value))
}

impl ConditionScenario {
    pub(super) fn answer(
        &self,
        facts: &EngineFacts<'_>,
        query: RuntimeQuery<'_>,
    ) -> Result<f32, UnknownReason> {
        let subject = || query.scope.subject.ok_or(UnknownReason::NoSubject);
        let missing = UnknownReason::Fact("the requested scenario observation");
        let actor = |id| self.actors.get(&id).ok_or(missing);
        let parameter = &query.parameters[0];
        let direct = || {
            if query.uses_package_data || query.uses_aliases {
                return Err(UnknownReason::Unsettled(
                    "the binding of the scenario parameter",
                ));
            }
            Ok(())
        };
        match query.function {
            447 | 571 | 572 | 675 if self.inputs.has_reading(query) => self.inputs.answer(query),
            645 if self.inputs.has_reading(query) => {
                let answer = self.inputs.answer(query)?;
                if let Some(explicit) = self.actors.get(&subject()?).and_then(|r| r.injured)
                    && explicit != (answer != 0.0)
                {
                    return Err(UnknownReason::Unsettled("conflicting injury observations"));
                }
                Ok(answer)
            }
            // GetDetected (22914), GetShouldAttack (11465), GetFactionRelation (10723),
            // IsHostileToActor (12340), GetInSharedCrimeFaction (22818, tentative).
            45 | 66 | 449 | 719 | 652 => {
                let from = subject()?;
                let to = facts.observed_reference(query)?;
                if query.function == 652 {
                    let left = actor(from)?.crime_faction.ok_or(missing)?;
                    let right = actor(to)?.crime_faction.ok_or(missing)?;
                    return Ok(truth(left == right));
                }
                let pair = self.pairs.get(&(from, to)).ok_or(missing)?;
                match query.function {
                    45 => pair.detected.map(truth),
                    66 => pair.attack_desire.filter(|v| v.is_finite()),
                    449 => pair.relation.map(|r| f32::from(r as u8)),
                    _ => pair.hostile.map(truth),
                }
                .ok_or(missing)
            }
            // GetQuestVariable (11405) is deprecated. Never substitute a VM variable.
            79 => {
                direct()?;
                let quest = parameter.form.ok_or(UnknownReason::ParameterMissing(0))?;
                let name = query.parameters[1]
                    .text
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .ok_or(UnknownReason::ParameterMissing(1))?;
                self.legacy
                    .get(&quest)
                    .and_then(|vars| vars.get(name))
                    .copied()
                    .filter(|v| v.is_finite())
                    .ok_or(missing)
            }
            // GetDayOfWeek (10623). A direct observation does not change day zero.
            170 => self
                .weekday
                .map(|day| f32::from(day as u8))
                .ok_or(UnknownReason::Function),
            // MenuMode (13129) has no reliable result even when a menu is visible.
            36 => Err(UnknownReason::Unsettled("what the MenuMode no-op returns")),
            // GetVATSValue (11623). Selector numbers from the converter's vats_function enum.
            407 => {
                direct()?;
                let observed = match parameter.raw.ok_or(UnknownReason::ParameterMissing(0))? {
                    4 => {
                        return self
                            .camera
                            .distance
                            .filter(|v| v.is_finite() && *v >= 0.0)
                            .ok_or(missing);
                    }
                    6 => self.camera.action,
                    18 => self.camera.projectile,
                    19 => self.camera.delivery,
                    20 => self.camera.casting,
                    _ => return Err(UnknownReason::Unsettled("the camera value selector")),
                };
                let expected = query.parameters[1]
                    .raw
                    .ok_or(UnknownReason::ParameterMissing(1))?;
                Ok(truth(observed.ok_or(missing)? == expected))
            }
            // Camera clearances (11616, 11611, 11605, 11608).
            515..=518 => {
                let target = if parameter.raw == Some(0)
                    && parameter.form.is_none()
                    && !query.uses_aliases
                    && !query.uses_package_data
                {
                    self.camera.target.ok_or(missing)?
                } else {
                    facts.observed_reference(query)?
                };
                let index = usize::from(query.function - 515);
                self.clearance
                    .get(&target)
                    .and_then(|values| values[index])
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or(missing)
            }
            // IsGreetingPlayer (12329) gives no timing rule. Require an explicit greeter.
            123 => Ok(truth(subject()? == self.player_greeter.ok_or(missing)?)),
            // ShouldAttackKill (15837). Accept only a player-scoped physical hit forecast.
            678 => {
                if subject()? != FormId(super::PLAYER_REFERENCE) {
                    return Err(UnknownReason::Unsettled(
                        "the attack forecast on a non-player subject",
                    ));
                }
                let target = facts.observed_reference(query)?;
                self.physical_hit
                    .filter(|(id, _)| *id == target)
                    .map(|(_, survives)| truth(!survives))
                    .ok_or(missing)
            }
            // IsLastHostileActor (12421), EffectWasDualCast (23211).
            674 => Ok(truth(self.last_hostile.ok_or(missing)? == subject()?)),
            724 => {
                let id = subject()?;
                self.effect
                    .filter(|(owner, _)| *owner == id)
                    .map(|(_, dual)| truth(dual))
                    .ok_or(missing)
            }
            // GetReplacedItemType (24688). Only answer for a recorded hand.
            664 => {
                direct()?;
                let hand = match parameter.raw {
                    Some(0) => 0,
                    Some(1) => 1,
                    None => return Err(UnknownReason::ParameterMissing(0)),
                    _ => return Err(UnknownReason::Unsettled("the previous weapon source")),
                };
                actor(subject()?)?.previous_hands[hand]
                    .map(|n| super::single(f64::from(n)))
                    .ok_or(missing)
            }
            // GetIsInjured (10914), GetCurrentAIProcedure (26313), IsOverEncumbered (26370).
            // No observation for this actor leaves the existing live input reader in charge.
            143 | 645 | 734 => {
                let state = query
                    .scope
                    .subject
                    .and_then(|id| self.actors.get(&id))
                    .ok_or(UnknownReason::Function)?;
                match query.function {
                    143 => {
                        let code = state.procedure.ok_or(UnknownReason::Function)?;
                        (-1..=54)
                            .contains(&code)
                            .then_some(f32::from(code))
                            .ok_or(missing)
                    }
                    645 => state.injured.map(truth).ok_or(UnknownReason::Function),
                    _ => {
                        let (weight, limit) = state.load.ok_or(UnknownReason::Function)?;
                        (weight.is_finite() && limit.is_finite())
                            .then(|| truth(weight > limit))
                            .ok_or(missing)
                    }
                }
            }
            // GetDisease (10649), GetClothingValue (10534), IsTalking (12587),
            // GetPlayerAction (23452) and GetIntimidateSuccess (23188).
            39 | 41 | 141 | 305 | 655 => {
                let state = actor(subject()?)?;
                match query.function {
                    39 => {
                        let derived = state.disease_sources.as_ref().map(|v| v.contains(&true));
                        if let (Some(a), Some(b)) = (derived, state.diseased)
                            && a != b
                        {
                            return Err(UnknownReason::Unsettled(
                                "conflicting disease observations",
                            ));
                        }
                        derived.or(state.diseased).map(truth)
                    }
                    41 => state.clothing.filter(|v| (0.0..=100.0).contains(v)),
                    141 => state.speaking.map(truth),
                    305 => state.reaction.map(f32::from),
                    _ => state.intimidatable.map(truth),
                }
                .ok_or(missing)
            }
            _ => Err(UnknownReason::Function),
        }
    }
}

/// Parse only the optional observations trailing the ordinary console arguments.
pub(super) fn console_scenario(args: &[&str]) -> Result<Option<ConditionScenario>, String> {
    if args.is_empty() {
        return Ok(None);
    }
    let mut state = ConditionScenario::default();
    for token in args {
        let bad = || format!("invalid or repeated scenario observation {token}");
        let (key, value) = token.split_once('=').ok_or_else(bad)?;
        let id = |text: &str| {
            let raw = u32::from_str_radix(text, 16).map_err(|_| bad())?;
            (raw != 0).then_some(FormId(raw)).ok_or_else(bad)
        };
        let flag = || match value {
            "1" => Ok(true),
            "0" => Ok(false),
            _ => Err(bad()),
        };
        let parts: Vec<_> = key.split('.').collect();
        let repeated = match parts.as_slice() {
            ["spell", who, source] => {
                use super::{CastingType, DeliveryType, EquippedSpell, SpellSlot};
                let who = id(who)?;
                let (slot, index) = match *source {
                    "left" => (SpellSlot::Left, 0),
                    "right" => (SpellSlot::Right, 1),
                    "voice" => (SpellSlot::Voice, 2),
                    _ => return Err(bad()),
                };
                let (casting, delivery) = value.split_once(',').ok_or_else(bad)?;
                let casting = match casting {
                    "0" => CastingType::Constant,
                    "1" => CastingType::FireAndForget,
                    "2" => CastingType::Concentration,
                    _ => return Err(bad()),
                };
                let delivery = match delivery {
                    "0" => DeliveryType::Caster,
                    "1" => DeliveryType::Contact,
                    "2" => DeliveryType::Aimed,
                    "3" => DeliveryType::Actor,
                    "4" => DeliveryType::Location,
                    _ => return Err(bad()),
                };
                if state.inputs.spell(who, index).is_some() {
                    return Err(bad());
                }
                state.inputs.set_spell(
                    who,
                    slot,
                    Some(EquippedSpell {
                        casting,
                        delivery,
                        keywords: None,
                    }),
                );
                false
            }
            ["graph-int" | "graph-bool" | "graph-float", who, name] if !name.is_empty() => {
                use super::AnimationValue;
                let reading = match parts[0] {
                    "graph-int" => AnimationValue::Int(value.parse().map_err(|_| bad())?),
                    "graph-bool" => AnimationValue::Bool(flag()?),
                    _ => {
                        let v: f32 = value.parse().map_err(|_| bad())?;
                        if !v.is_finite() {
                            return Err(bad());
                        }
                        AnimationValue::Float(v)
                    }
                };
                state.inputs.insert_graph_value(id(who)?, name, reading)
            }
            ["member", actor, faction] => state
                .memberships
                .insert((id(actor)?, id(faction)?), flag()?)
                .is_some(),
            ["dead", reference] => state.dead.insert(id(reference)?, flag()?).is_some(),
            ["loaded", reference] => state
                .loaded_models
                .insert(id(reference)?, flag()?)
                .is_some(),
            ["relation", from, to] => {
                let relation = match value {
                    "0" => Relation::Neutral,
                    "1" => Relation::Enemy,
                    "2" => Relation::Ally,
                    "3" => Relation::Friend,
                    _ => return Err(bad()),
                };
                let pair = state.pairs.entry((id(from)?, id(to)?)).or_default();
                pair.relation.replace(relation).is_some()
            }
            ["range", from, to] => {
                let distance: f32 = value.parse().map_err(|_| bad())?;
                if !distance.is_finite() || distance < 0.0 {
                    return Err(bad());
                }
                state
                    .distances
                    .insert((id(from)?, id(to)?), distance)
                    .is_some()
            }
            [kind @ ("av" | "base-av"), who, name] => {
                let number = super::actor_value_number(name).ok_or_else(bad)?;
                let current: f32 = value.parse().map_err(|_| bad())?;
                if !current.is_finite() {
                    return Err(bad());
                }
                let values = if *kind == "base-av" {
                    &mut state.base_values
                } else {
                    &mut state.current_values
                };
                values.insert((id(who)?, number), current).is_some()
            }
            ["inventory", who, item] => {
                let (carried, worn) = value.split_once(',').ok_or_else(bad)?;
                let count = super::ItemCount {
                    carried: carried.parse().map_err(|_| bad())?,
                    worn: worn.parse().map_err(|_| bad())?,
                };
                state
                    .inventory
                    .insert((id(who)?, id(item)?), count)
                    .is_some()
            }
            ["equipped", who, item] => state
                .equipped
                .insert((id(who)?, id(item)?), flag()?)
                .is_some(),
            ["replaced", who, hand] => {
                let index = match *hand {
                    "left" => 0,
                    "right" => 1,
                    _ => return Err(bad()),
                };
                state.actors.entry(id(who)?).or_default().previous_hands[index]
                    .replace(value.parse().map_err(|_| bad())?)
                    .is_some()
            }
            ["intimidatable", who] => state
                .actors
                .entry(id(who)?)
                .or_default()
                .intimidatable
                .replace(flag()?)
                .is_some(),
            ["stage", quest] => state
                .stages
                .insert(id(quest)?, value.parse().map_err(|_| bad())?)
                .is_some(),
            ["done", quest, index] => {
                let index: u16 = index.parse().map_err(|_| bad())?;
                state
                    .stage_flags
                    .insert((id(quest)?, i32::from(index)), flag()?)
                    .is_some()
            }
            ["running", quest] => state.running.insert(id(quest)?, flag()?).is_some(),
            ["first-person"] => state.first_person.replace(flag()?).is_some(),
            ["hour"] => {
                let hour: f64 = value.parse().map_err(|_| bad())?;
                if !(0.0..24.0).contains(&hour) || super::single(hour) >= 24.0 {
                    return Err(bad());
                }
                state.hour.replace(hour).is_some()
            }
            ["weekday"] => {
                use super::Weekday;
                let day = match value {
                    "0" => Weekday::Sunday,
                    "1" => Weekday::Monday,
                    "2" => Weekday::Tuesday,
                    "3" => Weekday::Wednesday,
                    "4" => Weekday::Thursday,
                    "5" => Weekday::Friday,
                    "6" => Weekday::Saturday,
                    _ => return Err(bad()),
                };
                state.weekday.replace(day).is_some()
            }
            ["camera"] => state.camera.target.replace(id(value)?).is_some(),
            ["distance"] => {
                let number: f32 = value.parse().map_err(|_| bad())?;
                if !number.is_finite() || number < 0.0 {
                    return Err(bad());
                }
                state.camera.distance.replace(number).is_some()
            }
            [name @ ("camera-action" | "projectile" | "delivery" | "casting")] => {
                let field = match *name {
                    "camera-action" => &mut state.camera.action,
                    "projectile" => &mut state.camera.projectile,
                    "delivery" => &mut state.camera.delivery,
                    _ => &mut state.camera.casting,
                };
                field.replace(value.parse().map_err(|_| bad())?).is_some()
            }
            ["clearance", who] => {
                let mut distances = [None; 4];
                let mut values = value.split(',');
                for slot in &mut distances {
                    let text = values.next().ok_or_else(bad)?;
                    if text != "-" {
                        let number: f32 = text.parse().map_err(|_| bad())?;
                        if !number.is_finite() || number < 0.0 {
                            return Err(bad());
                        }
                        *slot = Some(number);
                    }
                }
                if values.next().is_some() {
                    return Err(bad());
                }
                state.clearance.insert(id(who)?, distances).is_some()
            }
            ["combat", who] => {
                let actor = id(who)?;
                if value == "none" {
                    state.opponents.contains_key(&actor) || !state.no_opponent.insert(actor)
                } else {
                    state.no_opponent.contains(&actor)
                        || state.opponents.insert(actor, id(value)?).is_some()
                }
            }
            ["event", arg] => state
                .events
                .insert(arg.parse().map_err(|_| bad())?, id(value)?)
                .is_some(),
            ["attack-desire", from, to] => {
                let value: f32 = value.parse().map_err(|_| bad())?;
                if !value.is_finite() {
                    return Err(bad());
                }
                let pair = state.pairs.entry((id(from)?, id(to)?)).or_default();
                pair.attack_desire.replace(value).is_some()
            }
            ["detected" | "hostile", from, to] => {
                let pair = state.pairs.entry((id(from)?, id(to)?)).or_default();
                let field = if parts[0] == "detected" {
                    &mut pair.detected
                } else {
                    &mut pair.hostile
                };
                field.replace(flag()?).is_some()
            }
            ["injured", who] => state
                .actors
                .entry(id(who)?)
                .or_default()
                .injured
                .replace(flag()?)
                .is_some(),
            ["diseased", who] => state
                .actors
                .entry(id(who)?)
                .or_default()
                .diseased
                .replace(flag()?)
                .is_some(),
            ["clothing", who] => {
                let price: f32 = value.parse().map_err(|_| bad())?;
                if !(0.0..=100.0).contains(&price) {
                    return Err(bad());
                }
                state
                    .actors
                    .entry(id(who)?)
                    .or_default()
                    .clothing
                    .replace(price)
                    .is_some()
            }
            ["procedure", who] => {
                let code: i8 = value.parse().map_err(|_| bad())?;
                if !(-1..=54).contains(&code) {
                    return Err(bad());
                }
                state
                    .actors
                    .entry(id(who)?)
                    .or_default()
                    .procedure
                    .replace(code)
                    .is_some()
            }
            ["load", who] => {
                let (weight, limit) = value.split_once(',').ok_or_else(bad)?;
                let weight: f32 = weight.parse().map_err(|_| bad())?;
                let limit: f32 = limit.parse().map_err(|_| bad())?;
                if !weight.is_finite() || !limit.is_finite() {
                    return Err(bad());
                }
                state
                    .actors
                    .entry(id(who)?)
                    .or_default()
                    .load
                    .replace((weight, limit))
                    .is_some()
            }
            ["speaking", who] => state
                .actors
                .entry(id(who)?)
                .or_default()
                .speaking
                .replace(flag()?)
                .is_some(),
            ["greeter"] => state.player_greeter.replace(id(value)?).is_some(),
            ["survives", target] => state.physical_hit.replace((id(target)?, flag()?)).is_some(),
            ["last-hostile"] => state.last_hostile.replace(id(value)?).is_some(),
            ["dual", who] => state.effect.replace((id(who)?, flag()?)).is_some(),
            ["action", who] => state
                .actors
                .entry(id(who)?)
                .or_default()
                .reaction
                .replace(value.parse().map_err(|_| bad())?)
                .is_some(),
            _ => {
                state
                    .inputs
                    .activity_mut()
                    .insert_observation(&parts, value)
                    .map_err(|()| bad())?;
                false
            }
        };
        if repeated {
            return Err(bad());
        }
    }
    for (&(quest, index), &done) in &state.stage_flags {
        if let Some(&highest) = state.stages.get(&quest) {
            let highest = i32::from(highest);
            if (done && index > highest) || (!done && index == highest && highest > 0) {
                return Err(format!("conflicting stage observations for {quest:?}"));
            }
        }
    }
    Ok(Some(state))
}
