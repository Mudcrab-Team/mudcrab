//! Typed facts for one moment. No console commands are executed by this module.
//! Parameter shapes come from the converter's condition table. For undocumented
//! mechanics the producer supplies the measured quantity, never a guessed formula.

use super::{
    ACBS_PROTECTED, EngineFacts, FormId, GameState, Gift, HashMap, RuntimeQuery, Scope,
    USE_BASE_DATA, UnknownReason,
};

// Keep the previous unsigned range and the observed negative result distinct from no reading.
fn valid_shout_variation(code: i32) -> bool {
    (-1..=i32::from(u16::MAX)).contains(&code)
}

/// Independent readings for one reference. Angles retain the producer's convention.
/// Axis arrays follow X, Y, Z. No component is implied by the presence of another.
#[derive(Clone, Debug, Default)]
pub struct ReferenceActivity {
    /// IsInCombat without its package filter (289).
    pub in_combat: Option<bool>,
    /// GetCombatState (323), including searching.
    pub combat_state: Option<u8>,
    /// Whether the active package ignores combat.
    pub ignores_combat: Option<bool>,
    /// Dangerous water (332).
    pub dangerous_water: Option<bool>,
    /// Emotion (434).
    pub emotion: Option<u16>,
    /// Emotion value (435).
    pub emotion_value: Option<f32>,
    /// Protected (476).
    pub protected: Option<bool>,
    /// Instant exit (637).
    pub instant_exit: Option<bool>,
    /// Friend state (638).
    pub friend_state: Option<bool>,
    /// Bump direction (642).
    pub bump_direction: Option<f32>,
    /// Crash land (646).
    pub crash_land: Option<bool>,
    /// Hasty land (647).
    pub hasty_land: Option<bool>,
    /// Bribe success (654).
    pub bribe_success: Option<bool>,
    /// Arresting (657).
    pub arresting: Option<bool>,
    /// Shout variation (676), including an explicit -1 from GetCurrentShoutVariation.
    pub shout_variation: Option<i32>,
    /// Activator height (680).
    pub activator_height: Option<f32>,
    /// Quick exit (703).
    pub quick_exit: Option<bool>,
    /// Knocked state (725).
    pub knocked_state: Option<u16>,
    /// Patrol queued (732).
    pub patrol_queued: Option<bool>,
    /// Fast travel (733).
    pub fast_travel: Option<bool>,
    /// Target speed (621).
    pub target_speed: Option<f32>,
    /// Current speed (683).
    pub current_speed: Option<f32>,
    /// Velocity components (446).
    pub velocity: [Option<f32>; 3],
    /// Target offset components (620).
    pub target_offset: [Option<f32>; 3],
    /// Target angle components (622).
    pub target_angle: [Option<f32>; 3],
    /// Current angle components (684).
    pub current_angle: [Option<f32>; 3],
    /// Current containing reference. Some(None) means known to be outside a container.
    pub container: Option<Option<FormId>>,
    /// Form type of the item in the use event.
    pub used_type: Option<u32>,
    /// Current ward state code.
    pub ward: Option<u32>,
    /// Individual entry tests, with the original furniture entry mask as key.
    pub entries: HashMap<u32, bool>,
}

/// A single typed member of a story event (Creation Kit wiki GetEventData, revision 10707).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StoryMember {
    /// A reference can also serve as a run-on subject.
    Reference(FormId),
    /// A form such as a keyword, location or item.
    Form(FormId),
    /// A numeric value, including explicit zero.
    Number(f32),
}

/// Facts supplied by a single observation or captured from a runtime resource.
#[derive(Clone, Debug, Default)]
pub struct ActivityContext {
    /// Current opponents by actor.
    pub opponents: HashMap<FormId, FormId>,
    /// Actors observed with no combat target in this snapshot.
    pub no_opponent: super::HashSet<FormId>,
    /// Observed links by source and optional keyword. A present empty entry clears the link.
    pub links: HashMap<(FormId, Option<FormId>), Option<FormId>>,
    /// Reference-valued members of the current story event.
    pub events: HashMap<i32, FormId>,
    /// Event members by owning quest and member number. None denotes an unowned list.
    pub story: HashMap<(Option<FormId>, u16), StoryMember>,
    /// Known quest alias fills. An absent key retains the engine lookup.
    pub aliases: HashMap<(FormId, u16), Option<FormId>>,
    /// Known location alias fills, kept distinct from reference aliases.
    pub location_aliases: HashMap<(FormId, u16), Option<FormId>>,
    /// Reference-valued package inputs, by package and input number.
    pub package_refs: HashMap<(FormId, u32), Option<FormId>>,
    /// Inputs observed on a particular actor running a shared package.
    pub actor_package_refs: HashMap<(FormId, FormId, u32), Option<FormId>>,
    /// Each actor or object owns its own readings.
    pub references: HashMap<FormId, ReferenceActivity>,
    /// Base identities selected for spawned or leveled references.
    pub resolved_bases: HashMap<FormId, FormId>,
    /// Observed sex, independent of template resolution.
    pub actor_sexes: HashMap<FormId, super::Sex>,
    /// Current locations and original editor placements are separate bindings.
    pub current_locations: HashMap<FormId, Option<FormId>>,
    /// Explicit absence of a placement differs from a missing observation.
    pub editor_locations: HashMap<FormId, Option<FormId>>,
    /// Direct editor-location tests, including containment in a parent location.
    pub editor_matches: HashMap<(FormId, FormId), bool>,
    /// Direct current-location tests, kept distinct from original placement.
    pub current_matches: HashMap<(FormId, FormId), bool>,
    /// Individual location reference tags, keyed by reference and type.
    pub reference_types: HashMap<(FormId, FormId), bool>,
    /// Measured range in game units for the ordered caller and target.
    pub distances: HashMap<(FormId, FormId), f32>,
    /// Signed faction ranks, independent of direct membership observations.
    pub faction_ranks: HashMap<(FormId, FormId), i8>,
    /// Line of sight from the observer to the target.
    pub sight: HashMap<(FormId, FormId), bool>,
    /// Inside a package location, by subject, owning package and input index.
    pub within: HashMap<(FormId, FormId, u32), bool>,
    /// Whether a location has been cleared.
    pub cleared: HashMap<FormId, bool>,
    /// Whether a location is loaded, independent of the objects in it.
    pub loaded: HashMap<FormId, bool>,
    /// Player's most recently ridden mount. Some(None) means no mount.
    pub last_mount: Option<Option<FormId>>,
    /// Target used when the camera parameter is zero.
    pub camera_target: Option<FormId>,
    /// Visibility on the right and left for each camera target.
    pub visible: HashMap<FormId, [Option<bool>; 2]>,
}

fn flag(v: bool) -> f32 {
    f32::from(u8::from(v))
}

fn axis(raw: u32) -> Option<usize> {
    match u8::try_from(raw) {
        Ok(b'X') => Some(0),
        Ok(b'Y') => Some(1),
        Ok(b'Z') => Some(2),
        _ => None,
    }
}

impl EngineFacts<'_> {
    /// One reading of a reference.
    fn reading<T>(&self, id: FormId, read: impl Fn(&ReferenceActivity) -> Option<T>) -> Option<T> {
        self.binding(|c| c.references.get(&id).and_then(&read))
    }

    /// The target of the camera: from the scenario in either of its forms, then the live one.
    fn camera_target(&self) -> Option<FormId> {
        let given = self.scenario.as_ref();
        given
            .and_then(|s| s.inputs.activity()?.camera_target)
            .or_else(|| given?.camera.target)
            .or_else(|| self.providers?.inputs.activity()?.camera_target)
    }

    pub(super) fn protected_actor(&self, id: FormId) -> Option<bool> {
        if self.actor_flags(id, USE_BASE_DATA)? & ACBS_PROTECTED != 0 {
            return Some(true);
        }
        (!self.may_be_given(id, Gift::Protected)).then_some(false)
    }
}

impl ActivityContext {
    /// Record a target change or a confirmed absence without keeping the previous state.
    pub fn set_opponent(&mut self, actor: FormId, opponent: Option<FormId>) {
        if let Some(target) = opponent {
            self.no_opponent.remove(&actor);
            self.opponents.insert(actor, target);
        } else {
            self.opponents.remove(&actor);
            self.no_opponent.insert(actor);
        }
    }

    /// Replace one complete payload. None selects the current event. Quest snapshots
    /// persist independently when the next event arrives.
    pub fn replace_story_event(
        &mut self,
        owner: Option<FormId>,
        members: HashMap<u16, StoryMember>,
    ) {
        if owner.is_none() {
            self.events.clear();
        }
        self.story.retain(|(quest, _), _| *quest != owner);
        self.story.extend(
            members
                .into_iter()
                .map(|(index, member)| ((owner, index), member)),
        );
    }

    /// Retain the triggering event when the Story Manager starts a quest (wiki 10707).
    /// Typed members take precedence over legacy reference slots.
    pub fn retain_story_event(&mut self, quest: FormId) {
        let mut members = HashMap::new();
        for (&slot, &reference) in &self.events {
            if let Ok(index) = u16::try_from(slot) {
                members.insert(index, StoryMember::Reference(reference));
            }
        }
        for (&(owner, index), &member) in &self.story {
            if owner.is_none() {
                members.insert(index, member);
            }
        }
        self.replace_story_event(Some(quest), members);
    }

    /// Forget all readings involving this reference, including incoming links.
    pub fn remove_reference(&mut self, id: FormId) {
        self.opponents.retain(|a, b| *a != id && *b != id);
        self.no_opponent.remove(&id);
        self.links
            .retain(|(source, _), target| *source != id && *target != Some(id));
        self.events.retain(|_, v| *v != id);
        self.story
            .retain(|_, member| !matches!(member,StoryMember::Reference(r) if *r==id));
        self.aliases.retain(|_, v| *v != Some(id));
        self.package_refs.retain(|_, v| *v != Some(id));
        self.actor_package_refs
            .retain(|(actor, _, _), value| *actor != id && *value != Some(id));
        self.references.remove(&id);
        self.resolved_bases.remove(&id);
        self.actor_sexes.remove(&id);
        self.current_locations.remove(&id);
        self.editor_locations.remove(&id);
        self.editor_matches.retain(|(who, _), _| *who != id);
        self.current_matches.retain(|(who, _), _| *who != id);
        self.reference_types
            .retain(|(reference, _), _| *reference != id);
        for r in self.references.values_mut() {
            if r.container == Some(Some(id)) {
                r.container = None;
            }
        }
        self.distances.retain(|(a, b), _| *a != id && *b != id);
        self.faction_ranks.retain(|(actor, _), _| *actor != id);
        self.sight.retain(|(a, b), _| *a != id && *b != id);
        self.within.retain(|(a, p, _), _| *a != id && *p != id);
        self.visible.remove(&id);
        if self.camera_target == Some(id) {
            self.camera_target = None;
        }
        if self.last_mount == Some(Some(id)) {
            self.last_mount = None;
        }
    }
}

impl EngineFacts<'_> {
    /// Every reading is looked up for itself, so that a scenario with one of them does not hide the
    /// live ones.
    pub(super) fn activity_answer(&self, query: RuntimeQuery<'_>) -> Result<f32, UnknownReason> {
        let p = &query.parameters[0];
        let subject = || query.scope.subject.ok_or(UnknownReason::NoSubject);
        let missing = UnknownReason::ParameterMissing(0);
        let raw = || p.raw.ok_or(missing);
        let direct = || {
            if query.uses_aliases || query.uses_package_data {
                return Err(UnknownReason::Unsettled(
                    "the binding of the activity parameter",
                ));
            }
            raw()
        };
        let answer = match query.function {
            27 | 624 | 522 | 523 => {
                let camera = matches!(query.function, 522 | 523);
                let other = if camera
                    && p.raw == Some(0)
                    && p.form.is_none()
                    && !query.uses_aliases
                    && !query.uses_package_data
                {
                    Some(
                        self.camera_target()
                            .ok_or(UnknownReason::Fact("the camera target"))?,
                    )
                } else if query.uses_package_data && !query.uses_aliases {
                    let scope = Scope {
                        subject: query.scope.subject.filter(|_| query.subject_runs_package),
                        ..query.scope
                    };
                    self.package_reference(scope, raw()?.cast_signed())
                        .ok_or(UnknownReason::Fact("the package reference"))?
                } else {
                    self.observed_reference_slot(query)?
                };
                let Some(other) = other else {
                    // GetLOS (10975) requires an actor target for non-player actors.
                    if query.function == 27 {
                        let from = subject()?;
                        if from.0 != super::PLAYER_REFERENCE && self.is_actor(from) == Some(true) {
                            return Ok(0.0);
                        }
                    }
                    return Err(UnknownReason::Unsettled(if query.uses_package_data {
                        "an empty package reference"
                    } else {
                        "what an empty alias in a parameter gives"
                    }));
                };
                match query.function {
                    27 => {
                        // GetLOS (10975). Only the player can test a non-actor target.
                        let from = subject()?;
                        if self.is_actor(from) == Some(false) {
                            return Err(UnknownReason::Unsettled("line of sight from a non-actor"));
                        }
                        if from.0 != super::PLAYER_REFERENCE
                            && self.is_actor(from) == Some(true)
                            && self.is_actor(other) == Some(false)
                        {
                            Some(0.0)
                        } else {
                            self.binding(|c| c.sight.get(&(from, other)).copied())
                                .map(flag)
                        }
                    }
                    624 => self
                        .reading(subject()?, |r| r.container)
                        .map(|owner| flag(owner == Some(other))),
                    _ => self
                        .binding(|c| c.visible.get(&other)?[usize::from(query.function - 522)])
                        .map(flag),
                }
            }
            250 | 625 => {
                if query.uses_package_data {
                    return Err(UnknownReason::Unsettled("a package location argument"));
                }
                let location = if query.uses_aliases {
                    self.alias_location(
                        query.scope.quest.ok_or(UnknownReason::NoQuest)?,
                        raw()?.cast_signed(),
                    )
                    .ok_or(UnknownReason::Fact("the location alias"))?
                    .ok_or(UnknownReason::Unsettled("an empty location alias"))?
                } else {
                    p.form.ok_or(missing)?
                };
                self.binding(|c| {
                    let table = if query.function == 250 {
                        &c.cleared
                    } else {
                        &c.loaded
                    };
                    table.get(&location).copied()
                })
                .map(flag)
            }
            325 => {
                if query.uses_aliases {
                    return Err(UnknownReason::Unsettled("an alias as a package location"));
                }
                let package = query
                    .scope
                    .package
                    .ok_or(UnknownReason::Fact("the owning package"))?;
                let key = (subject()?, package, raw()?);
                self.binding(|c| c.within.get(&key).copied()).map(flag)
            }
            339 => {
                let id = subject()?;
                self.binding(|c| c.last_mount)
                    .map(|mount| flag(mount == Some(id)))
            }
            247 | 602 | 614 => {
                let code = direct()?;
                let id = subject()?;
                match query.function {
                    247 => self.reading(id, |r| r.used_type).map(|v| flag(v == code)),
                    602 => self.reading(id, |r| r.ward).map(|v| flag(v == code)),
                    _ => self
                        .reading(id, |r| r.entries.get(&code).copied())
                        .map(flag),
                }
            }
            446 | 620 | 622 | 684 => {
                let i = axis(direct()?)
                    .ok_or(UnknownReason::Unsettled("which axis the parameter names"))?;
                let id = subject()?;
                match query.function {
                    446 => self.reading(id, |r| r.velocity[i]),
                    620 => self.reading(id, |r| r.target_offset[i]),
                    622 => self.reading(id, |r| r.target_angle[i]),
                    _ => self.reading(id, |r| r.current_angle[i]),
                }
            }
            476 => {
                let id = subject()?;
                self.reading(id, |r| r.protected)
                    .or_else(|| self.protected_actor(id))
                    .map(flag)
            }
            332 => self.reading(subject()?, |r| r.dangerous_water).map(flag),
            434 => self.reading(subject()?, |r| r.emotion).map(f32::from),
            435 => self.reading(subject()?, |r| r.emotion_value),
            637 => self.reading(subject()?, |r| r.instant_exit).map(flag),
            638 => self.reading(subject()?, |r| r.friend_state).map(flag),
            642 => self.reading(subject()?, |r| r.bump_direction),
            646 => self.reading(subject()?, |r| r.crash_land).map(flag),
            647 => self.reading(subject()?, |r| r.hasty_land).map(flag),
            654 => self.reading(subject()?, |r| r.bribe_success).map(flag),
            657 => self.reading(subject()?, |r| r.arresting).map(flag),
            676 => self
                .reading(subject()?, |r| r.shout_variation)
                .filter(|v| valid_shout_variation(*v))
                .map(|v| super::single(f64::from(v))),
            680 => self.reading(subject()?, |r| r.activator_height),
            703 => self.reading(subject()?, |r| r.quick_exit).map(flag),
            725 => self.reading(subject()?, |r| r.knocked_state).map(f32::from),
            732 => self.reading(subject()?, |r| r.patrol_queued).map(flag),
            733 => self.reading(subject()?, |r| r.fast_travel).map(flag),
            621 => self
                .reading(subject()?, |r| r.target_speed)
                .filter(|v| *v >= 0.0),
            683 => self
                .reading(subject()?, |r| r.current_speed)
                .filter(|v| *v >= 0.0),
            _ => return Err(UnknownReason::Function),
        };
        answer
            .filter(|v| v.is_finite())
            .ok_or(UnknownReason::Fact("the requested activity measurement"))
    }
}

impl ActivityContext {
    pub(super) fn insert_observation(&mut self, parts: &[&str], value: &str) -> Result<(), ()> {
        let id = |s: &str| {
            let raw = u32::from_str_radix(s, 16).map_err(|_| ())?;
            (raw != 0).then_some(FormId(raw)).ok_or(())
        };
        let optional = || {
            if value == "none" {
                Ok(None)
            } else {
                id(value).map(Some)
            }
        };
        let flag = || match value {
            "1" => Ok(true),
            "0" => Ok(false),
            _ => Err(()),
        };
        let number = || {
            value
                .parse::<f32>()
                .map_err(|_| ())
                .and_then(|v| v.is_finite().then_some(v).ok_or(()))
        };
        let speed = || {
            let n = number()?;
            (n >= 0.0).then_some(n).ok_or(())
        };
        let repeated = match parts {
            ["story", owner, index, kind] => {
                let owner = if *owner == "current" {
                    None
                } else {
                    Some(id(owner)?)
                };
                let member = match *kind {
                    "ref" => StoryMember::Reference(id(value)?),
                    "form" => StoryMember::Form(id(value)?),
                    "number" => StoryMember::Number(number()?),
                    _ => return Err(()),
                };
                self.story
                    .insert((owner, index.parse().map_err(|_| ())?), member)
                    .is_some()
            }
            ["resolved-base", who] => self.resolved_bases.insert(id(who)?, id(value)?).is_some(),
            ["actor-sex", who] => {
                let sex = match value {
                    "0" => super::Sex::Male,
                    "1" => super::Sex::Female,
                    _ => return Err(()),
                };
                self.actor_sexes.insert(id(who)?, sex).is_some()
            }
            ["current-location", who] => self
                .current_locations
                .insert(id(who)?, optional()?)
                .is_some(),
            ["editor-location", who] => self
                .editor_locations
                .insert(id(who)?, optional()?)
                .is_some(),
            ["ref-type", who, kind] => self
                .reference_types
                .insert((id(who)?, id(kind)?), flag()?)
                .is_some(),
            ["editor-match", who, location] => self
                .editor_matches
                .insert((id(who)?, id(location)?), flag()?)
                .is_some(),
            ["current-match", who, location] => self
                .current_matches
                .insert((id(who)?, id(location)?), flag()?)
                .is_some(),
            ["link", source] => self
                .links
                .insert((id(source)?, None), optional()?)
                .is_some(),
            ["link", source, keyword] => self
                .links
                .insert((id(source)?, Some(id(keyword)?)), optional()?)
                .is_some(),
            ["alias", quest, index] => self
                .aliases
                .insert((id(quest)?, index.parse().map_err(|_| ())?), optional()?)
                .is_some(),
            ["location-alias", quest, index] => self
                .location_aliases
                .insert((id(quest)?, index.parse().map_err(|_| ())?), optional()?)
                .is_some(),
            ["package-ref", actor, package, index] => self
                .actor_package_refs
                .insert(
                    (id(actor)?, id(package)?, index.parse().map_err(|_| ())?),
                    optional()?,
                )
                .is_some(),
            ["package-ref", package, index] => self
                .package_refs
                .insert((id(package)?, index.parse().map_err(|_| ())?), optional()?)
                .is_some(),
            ["last-mount"] => self.last_mount.replace(optional()?).is_some(),
            ["faction-rank", actor, faction] => self
                .faction_ranks
                .insert((id(actor)?, id(faction)?), value.parse().map_err(|_| ())?)
                .is_some(),
            ["sight", a, b] => self.sight.insert((id(a)?, id(b)?), flag()?).is_some(),
            ["within", a, p, i] => self
                .within
                .insert((id(a)?, id(p)?, i.parse().map_err(|_| ())?), flag()?)
                .is_some(),
            ["cleared", l] => self.cleared.insert(id(l)?, flag()?).is_some(),
            ["location-loaded", l] => self.loaded.insert(id(l)?, flag()?).is_some(),
            ["visible", target, side] => {
                let i = match *side {
                    "right" => 0,
                    "left" => 1,
                    _ => return Err(()),
                };
                self.visible.entry(id(target)?).or_default()[i]
                    .replace(flag()?)
                    .is_some()
            }
            ["entry", who, mask] => self
                .references
                .entry(id(who)?)
                .or_default()
                .entries
                .insert(mask.parse().map_err(|_| ())?, flag()?)
                .is_some(),
            [key, who, component] => {
                let [letter] = component.as_bytes() else {
                    return Err(());
                };
                let i = axis(u32::from(*letter)).ok_or(())?;
                let r = self.references.entry(id(who)?).or_default();
                let field = match *key {
                    "velocity" => &mut r.velocity,
                    "target-offset" => &mut r.target_offset,
                    "target-angle" => &mut r.target_angle,
                    "current-angle" => &mut r.current_angle,
                    _ => return Err(()),
                };
                field[i].replace(number()?).is_some()
            }
            [key, who] => {
                let r = self.references.entry(id(who)?).or_default();
                match *key {
                    "container" => r.container.replace(optional()?).is_some(),
                    "ward" => r.ward.replace(value.parse().map_err(|_| ())?).is_some(),
                    "used-type" => r
                        .used_type
                        .replace(value.parse().map_err(|_| ())?)
                        .is_some(),
                    "in-combat" => r.in_combat.replace(flag()?).is_some(),
                    "ignoring-combat" => r.ignores_combat.replace(flag()?).is_some(),
                    "combat-state" => {
                        let state = value.parse::<u8>().map_err(|_| ())?;
                        if state > 2 {
                            return Err(());
                        }
                        r.combat_state.replace(state).is_some()
                    }
                    "dangerous-water" => r.dangerous_water.replace(flag()?).is_some(),
                    "emotion" => r.emotion.replace(value.parse().map_err(|_| ())?).is_some(),
                    "emotion-value" => r.emotion_value.replace(number()?).is_some(),
                    "protected" => r.protected.replace(flag()?).is_some(),
                    "instant-exit" => r.instant_exit.replace(flag()?).is_some(),
                    "friend-state" => r.friend_state.replace(flag()?).is_some(),
                    "bump-direction" => r.bump_direction.replace(number()?).is_some(),
                    "crash-land" => r.crash_land.replace(flag()?).is_some(),
                    "hasty-land" => r.hasty_land.replace(flag()?).is_some(),
                    "bribe-success" => r.bribe_success.replace(flag()?).is_some(),
                    "arresting" => r.arresting.replace(flag()?).is_some(),
                    "shout-variation" => {
                        let code = value.parse().map_err(|_| ())?;
                        if !valid_shout_variation(code) {
                            return Err(());
                        }
                        r.shout_variation.replace(code).is_some()
                    }
                    "activator-height" => r.activator_height.replace(number()?).is_some(),
                    "quick-exit" => r.quick_exit.replace(flag()?).is_some(),
                    "knocked-state" => r
                        .knocked_state
                        .replace(value.parse().map_err(|_| ())?)
                        .is_some(),
                    "patrol-queued" => r.patrol_queued.replace(flag()?).is_some(),
                    "fast-travel" => r.fast_travel.replace(flag()?).is_some(),
                    "target-speed" => r.target_speed.replace(speed()?).is_some(),
                    "current-speed" => r.current_speed.replace(speed()?).is_some(),
                    _ => return Err(()),
                }
            }
            _ => return Err(()),
        };
        if repeated { Err(()) } else { Ok(()) }
    }
}
