//! Condition functions, over plain questions about the game state.
//!
//! By the counts in Mudcrab-Team/mudcrab#648 the first 42 of them cover 90.18% of the 118,971
//! conditions in the vanilla records. An extension can supply functions outside the built-in set.
//!
//! The rules follow the Creation Kit wiki, whose pages are listed at
//! <https://ck.uesp.net/wiki/Condition_Functions>. The page of every function was read in full on
//! 2026-12-26. All rules are unverified: none has been compared with the running game. Cases that
//! the pages leave open answer with [`UnknownReason::Unsettled`].
//!
//! The wiki notes that `GetInFaction` may not work as a condition, for example of a message box.
//! The vanilla records use it often, so it is answered here.

use crate::evaluate::{Call, Facts, Scope, UnknownReason};
use crate::item::{ConditionItem, Flags, FormId, Parameter, RunOn};

/// Something that an actor does or that is done to it, which one condition function reports. The
/// numbers are the ones of the function. 0 always means that nothing of the kind goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Activity {
    /// Whether the actor wants to block.
    WantsToBlock,
    /// 0 not moving, 1 forward, 2 backward, 3 left, 4 right.
    Moving,
    /// 0 not sleeping, 1 loading the idle, 2 getting ready, 3 sleeping, 4 waking up.
    Sleeping,
    /// Whether the actor has ever spoken to the player.
    TalkedToPlayer,
    /// Whether the actor is alarmed.
    Alarmed,
    /// Whether the actor has a weapon, a spell or the fists drawn.
    WeaponOrMagicOut,
    /// Whether the actor has been eaten.
    Eaten,
    /// Number of warnings that the actor has given a trespasser.
    TrespassWarnings,
    /// Whether the actor is restrained.
    Restrained,
    /// 0 nothing drawn, 1 only the fists, 2 a weapon.
    WeaponOut,
    /// Whether the actor is sneaking.
    Sneaking,
    /// Whether the actor is in combat.
    InCombat,
    /// Whether the actor is in an animation with another one.
    PairedAnimation,
    /// Whether the actor is the current victim of a crime.
    CrimeVictim,
    /// Whether the actor rides.
    RidingMount,
    /// Whether the actor flees.
    Fleeing,
    /// Whether the player has bribed the actor.
    BribedByPlayer,
    /// Number of allies that fight with the actor, 0 outside of combat.
    CombatGroupMembers,
    /// Whether a script made the actor a teammate of the player.
    PlayerTeammate,
    /// Whether the actor sprints.
    Sprinting,
    /// Whether the actor blocks.
    Blocking,
    /// 0 for none, otherwise the step of the attack.
    Attack,
    /// Whether the actor is bleeding out.
    BleedingOut,
    /// Whether the actor plays a part in a running scene.
    InScene,
    /// Whether the actor flies.
    Flying,
    /// Whether the actor casts a spell.
    Casting,
    /// 0 for none, otherwise the step of the flight.
    FlyingState,
    /// Whether the player has asked the actor to do something.
    Favor,
    /// Whether the actor is under arrest.
    Arrested,
    /// Whether the actor attacks.
    Attacking,
    /// Whether the actor does a power attack.
    PowerAttacking,
    /// Whether the actor was summoned or raised by a spell.
    Commanded,
    /// Whether the actor is staggered.
    Staggered,
    /// Whether the actor recoils.
    Recoiling,
    /// Whether another actor rides this one.
    Ridden,
    /// Whether the actor rides something that flies.
    OnFlyingMount,
    /// Whether the actor trespasses.
    Trespassing,
    /// Whether the actor swims.
    Swimming,
    /// Whether the package that the actor runs offers services.
    OffersServices,
    /// Whether the actor is starting to use something, by its quick way in.
    EnteringInteractionQuick,
    /// Whether the actor follows a path.
    Pathing,
    /// Whether the actor has a light in the hand.
    TorchOut,
    /// Whether the actor has a shield in the hand.
    ShieldOut,
    /// How fast the actor moves.
    MovementSpeed,
    /// Number of friendly hits that the actor got.
    FriendHits,
    /// 0 not in combat, 1 in combat, 2 searching.
    CombatState,
    /// 0 standing still, 1 forward, 2 right, 3 back, 4 left.
    MovementDirection,
    /// Whether the actor has another one as its target in combat.
    CombatTarget,
    /// Whether a target of the group that the actor fights with has a keyword.
    CombatTargetKeyword,
    /// Whether the actor casts one spell with both hands.
    DualCasting,
    /// How many days the player will serve in jail.
    DaysInJail,
    /// Whether the actor is in an alerted state.
    Alerted,
    /// Whether somebody walks into the actor.
    SmallBump,
    /// Whether the player feeds as a vampire. 0 for everybody else.
    VampireFeed,
    /// Whether the player eats a corpse. 0 for everybody else.
    Cannibal,
    /// Whether the actor has a bound weapon in a hand.
    BoundWeapon,
    /// 0 for bare hands, otherwise the kind of the weapon in the hand.
    WeaponAnimation,
    /// Whether the weapon in the hand is in a form list.
    WeaponInList,
    /// Whether the actor lies, leans or sits on something in a given way.
    FurnitureState,
    /// Whether the actor sits on furniture with a given record.
    FurnitureObject,
    /// Whether the actor sits on a given piece of furniture.
    FurnitureReference,
    /// Whether a given actor killed this one.
    Killer,
}

impl Activity {
    /// Find the activity by the number of its function in the `CTDA` data.
    fn from_number(number: u16) -> Option<Self> {
        Some(match number {
            0 => Self::WantsToBlock,
            25 => Self::Moving,
            49 => Self::Sleeping,
            50 => Self::TalkedToPlayer,
            61 => Self::Alarmed,
            101 => Self::WeaponOrMagicOut,
            127 => Self::Eaten,
            144 => Self::TrespassWarnings,
            244 => Self::Restrained,
            263 => Self::WeaponOut,
            286 => Self::Sneaking,
            289 => Self::InCombat,
            313 => Self::PairedAnimation,
            314 => Self::CrimeVictim,
            327 => Self::RidingMount,
            329 => Self::Fleeing,
            402 => Self::BribedByPlayer,
            415 => Self::CombatGroupMembers,
            453 => Self::PlayerTeammate,
            568 => Self::Sprinting,
            569 => Self::Blocking,
            574 => Self::Attack,
            580 => Self::BleedingOut,
            590 => Self::InScene,
            594 => Self::Flying,
            632 => Self::Casting,
            633 => Self::FlyingState,
            635 => Self::Favor,
            656 => Self::Arrested,
            672 => Self::Attacking,
            673 => Self::PowerAttacking,
            700 => Self::Commanded,
            701 => Self::Staggered,
            702 => Self::Recoiling,
            714 => Self::Ridden,
            730 => Self::OnFlyingMount,
            145 => Self::Trespassing,
            185 => Self::Swimming,
            255 => Self::OffersServices,
            631 => Self::EnteringInteractionQuick,
            704 => Self::Pathing,
            102 => Self::TorchOut,
            103 => Self::ShieldOut,
            623 => Self::MovementSpeed,
            288 => Self::FriendHits,
            323 => Self::CombatState,
            589 => Self::MovementDirection,
            513 => Self::CombatTarget,
            707 => Self::CombatTargetKeyword,
            627 => Self::DualCasting,
            499 => Self::DaysInJail,
            91 => Self::Alerted,
            274 => Self::SmallBump,
            226 => Self::VampireFeed,
            227 => Self::Cannibal,
            706 => Self::BoundWeapon,
            108 => Self::WeaponAnimation,
            398 => Self::WeaponInList,
            644 => Self::FurnitureState,
            163 => Self::FurnitureObject,
            162 => Self::FurnitureReference,
            408 => Self::Killer,
            _ => return None,
        })
    }
}

/// Kinds of weather that a condition function asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WeatherKind {
    /// Neither rain nor snow.
    Pleasant,
    /// It rains.
    Rainy,
    /// It snows.
    Snowy,
}

/// Which crimes of the player are asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Crimes {
    /// Every crime.
    All,
    /// Only violent ones.
    Violent,
    /// Only the others.
    Nonviolent,
}

/// Which references a function counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LifeState {
    /// Living ones.
    Alive,
    /// Dead ones.
    Dead,
}

/// A condition function that [`Functions`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConditionFunction {
    /// Number of items in the inventory of the subject.
    GetItemCount,
    /// Highest stage that the quest has reached.
    GetStage,
    /// Whether a stage of the quest has been done.
    GetStageDone,
    /// Whether the subject is in a faction.
    GetInFaction,
    /// Whether the subject has a base record.
    GetIsID,
    /// Value of a global.
    GetGlobalValue,
    /// Whether the subject has a voice type, or one of a list.
    GetIsVoiceType,
    /// Whether the subject has a keyword.
    HasKeyword,
    /// Whether the subject fills an alias of the quest that owns the conditions.
    GetIsAliasRef,
    /// Value of a script variable of a quest.
    GetVMQuestVariable,
    /// Distance between the subject and a reference.
    GetDistance,
    /// Current value of an actor value, for example health.
    GetActorValue,
    /// Hour of the game day.
    GetCurrentTime,
    /// Whether the subject is disabled.
    GetDisabled,
    /// Whether the subject is dead.
    GetDead,
    /// Whether a quest is running.
    GetQuestRunning,
    /// Whether the subject is in a cell.
    GetInCell,
    /// Whether the subject is of a race.
    GetIsRace,
    /// Whether the subject is of a sex.
    GetIsSex,
    /// Rank of the subject in a faction.
    GetFactionRank,
    /// A random number.
    GetRandomPercent,
    /// Whether the player is of a sex.
    GetPCIsSex,
    /// Whether the subject is a reference.
    GetIsReference,
    /// How far the subject is with sitting down.
    GetSitting,
    /// Whether the subject has an item equipped, or one of a list.
    GetEquipped,
    /// Whether the subject is talking to the player.
    IsInDialogueWithPlayer,
    /// Whether the subject has a spell.
    HasSpell,
    /// Whether the subject is in a worldspace, or one of a list.
    GetInWorldspace,
    /// Whether the subject is in a location.
    GetInCurrentLoc,
    /// Whether the subject is in the location that fills a quest alias.
    GetInCurrentLocAlias,
    /// Relationship between the subject and a reference.
    GetRelationshipRank,
    /// Whether the subject has a perk.
    HasPerk,
    /// Whether a quest is completed.
    GetQuestCompleted,
    /// Whether an action of a scene is complete.
    IsSceneActionComplete,
    /// Whether the subject has a location reference type.
    HasRefType,
    /// Whether the location of the subject has a keyword.
    LocationHasKeyword,
    /// Whether the subject was placed in the location that fills a quest alias.
    GetIsEditorLocAlias,
    /// Data of the story event.
    GetEventData,
    /// Whether the subject has a shout equipped.
    GetEquippedShout,
    /// Kind of the item that the subject has equipped.
    GetEquippedItemType,
    /// Number that is stored for a keyword of a location.
    GetKeywordDataForLocation,
    /// Whether the item that is being tempered is enchanted.
    EPTemperingItemIsEnchanted,
    /// Whether the subject is in an interior cell.
    IsInInterior,
    /// Level of the subject.
    GetLevel,
    /// Whether the player is of a race.
    GetPCIsRace,
    /// Whether a reference is linked to the subject.
    HasLinkedRef,
    /// Whether a certain reference is linked to the subject.
    IsLinkedTo,
    /// Whether a location fills a quest alias.
    LocAliasIsLocation,
    /// Whether the location that fills a quest alias has a keyword.
    LocAliasHasKeyword,
    /// Whether the subject was placed in a location.
    GetIsEditorLocation,
    /// Whether the subject was placed in the same location as the reference in a quest alias.
    HasSameEditorLocAsRefAlias,
    /// Number of dead actors with a base record.
    GetDeadCount,
    /// Gold that the subject carries.
    GetGold,
    /// Whether the subject is a child.
    IsChild,
    /// Whether the subject cannot be killed.
    IsEssential,
    /// Whether the subject is a ghost.
    GetIsGhost,
    /// Whether the base record of the subject is in a form list.
    IsInList,
    /// Whether the subject and an actor are of one family.
    HasFamilyRelationship,
    /// Whether the subject and an actor have a kind of relationship.
    HasAssociationType,
    /// Number that is stored for a keyword of the location that the subject is in.
    GetKeywordDataForCurrentLocation,
    /// What the subject is doing.
    Activity(Activity),
    /// Whether the current weather is a certain one.
    GetIsCurrentWeather,
    /// Whether the current weather is of a kind.
    IsWeather(WeatherKind),
    /// Whether a scene is playing.
    IsScenePlaying,
    /// Gold that the player owes for crimes.
    GetCrimeGold(Crimes),
    /// Whether the subject is in the same cell as a reference.
    GetInSameCell,
    /// How much higher a reference is than the subject.
    GetTargetHeight,
    /// Actor value without its modifiers.
    GetBaseActorValue,
    /// Part of its maximum that an actor value has, from 0 to 1.
    GetActorValuePercent,
    /// Whether the subject is undead.
    IsUndead,
    /// Whether a spell with a magic effect works on the subject.
    HasMagicEffect,
    /// Whether the subject runs a package.
    GetIsCurrentPackage,
    /// Whether the package of the subject allows it to use the world.
    GetAllowWorldInteractions,
    /// Whether the location of the subject has a reference of a type.
    LocationHasRefType,
    /// Number of living or dead references of a type in a location.
    GetRefTypeCount(LifeState),
    /// Number of living or dead references of a type in the location that fills a quest alias.
    GetLocAliasRefTypeCount(LifeState),
    /// Whether the class of the subject is one of guards.
    IsGuard,
    /// Whether the spell that the subject has equipped has a keyword.
    SpellHasKeyword,
    /// Whether the subject uses furniture of a kind.
    IsFurnitureAnimType,
    /// Value of a script variable of a reference.
    GetVMScriptVariable,
    /// Number, or yes or no, in the data of the package that owns the condition.
    GetNumericPackageData,
    /// Whether the subject has a spell equipped at a casting source.
    HasEquippedSpell,
    /// Part of its health that the subject has, from 0 to 1.
    GetHealthPercentage,
    /// Whether the player is in a loading screen on the way to another place.
    IsPlayerMovingIntoNewSpace,
    /// Whether the subject has armor or a weapon with a keyword equipped.
    WornHasKeyword,
    /// Number of worn pieces of armor with a keyword.
    WornApparelHasKeywordCount,
    /// Whether the cell of the player belongs to a region.
    IsPlayerInRegion,
    /// Whether the player is a member of a faction.
    GetPCInFaction,
    /// Whether the subject is in one of the locations of a form list.
    GetInCurrentLocFormList,
    /// Whether the subject and the reference in a quest alias are in the same location.
    IsInSameCurrentLocAsRefAlias,
    /// Whether the subject is nearer to a reference than a distance.
    GetWithinDistance,
    /// Direct ownership of a placed object.
    IsOwner,
    /// Whether a nullable package input is empty.
    IsNullPackageData,
    /// Whether a placed reference has a loaded model.
    HasLoaded3D,
    /// Whether the active player view is first person.
    IsPC1stPerson,
    /// Lowest rank among an actor's defined relationships.
    GetLowestRelationshipRank,
    /// Class of the base object.
    GetIsObjectType,
    /// Whether the class of the object allows carrying it.
    IsCarryable,
    /// Whether two references share an editor location.
    HasSameEditorLocAsRef,
    /// Signed turn from the subject toward another reference.
    GetHeadingAngle,
    /// Difference of two rotations about an axis.
    GetRelativeAngle,
    /// Position of the subject on an axis.
    GetPos,
    /// Whether the subject is an actor.
    IsActor,
    /// Whether the record of the subject is marked as unique.
    IsUnique,
    /// Whether the subject may fly.
    IsAllowedToFly,
    /// Whether the worldspace of the subject has height data for flying.
    CanFlyHere,
    /// Whether a spell with a magic effect with a keyword works on the subject.
    HasMagicEffectKeyword,
    /// Whether a spell works on the subject.
    IsSpellTarget,
    /// Whether the subject is locked.
    GetLocked,
    /// 0 no door, 1 open, 2 opening, 3 closed, 4 closing.
    GetOpenState,
    /// 0 no marker or a hidden one, 1 visible, 2 ready for travel as well.
    GetMapMarkerVisible,
    /// Whether the subject is destroyed.
    GetDestroyed,
    /// The damage stage of the subject.
    GetDestructionStage,
}

impl ConditionFunction {
    /// Find the function by its number in the `CTDA` data.
    pub fn from_number(number: u16) -> Option<Self> {
        Some(match number {
            1 => Self::GetDistance,
            14 => Self::GetActorValue,
            18 => Self::GetCurrentTime,
            35 => Self::GetDisabled,
            46 => Self::GetDead,
            47 => Self::GetItemCount,
            56 => Self::GetQuestRunning,
            58 => Self::GetStage,
            59 => Self::GetStageDone,
            67 => Self::GetInCell,
            69 => Self::GetIsRace,
            70 => Self::GetIsSex,
            71 => Self::GetInFaction,
            72 => Self::GetIsID,
            73 => Self::GetFactionRank,
            74 => Self::GetGlobalValue,
            77 => Self::GetRandomPercent,
            131 => Self::GetPCIsSex,
            136 => Self::GetIsReference,
            159 => Self::GetSitting,
            182 => Self::GetEquipped,
            249 => Self::IsInDialogueWithPlayer,
            264 => Self::HasSpell,
            310 => Self::GetInWorldspace,
            359 => Self::GetInCurrentLoc,
            360 => Self::GetInCurrentLocAlias,
            403 => Self::GetRelationshipRank,
            426 => Self::GetIsVoiceType,
            448 => Self::HasPerk,
            543 => Self::GetQuestCompleted,
            550 => Self::IsSceneActionComplete,
            560 => Self::HasKeyword,
            561 => Self::HasRefType,
            562 => Self::LocationHasKeyword,
            566 => Self::GetIsAliasRef,
            567 => Self::GetIsEditorLocAlias,
            576 => Self::GetEventData,
            579 => Self::GetEquippedShout,
            597 => Self::GetEquippedItemType,
            606 => Self::GetKeywordDataForLocation,
            629 => Self::GetVMQuestVariable,
            659 => Self::EPTemperingItemIsEnchanted,
            48 => Self::GetGold,
            80 => Self::GetLevel,
            84 => Self::GetDeadCount,
            130 => Self::GetPCIsRace,
            181 => Self::HasSameEditorLocAsRefAlias,
            237 => Self::GetIsGhost,
            258 => Self::HasAssociationType,
            259 => Self::HasFamilyRelationship,
            300 => Self::IsInInterior,
            354 => Self::IsEssential,
            362 => Self::HasLinkedRef,
            365 => Self::IsChild,
            372 => Self::IsInList,
            565 => Self::GetIsEditorLocation,
            605 => Self::LocAliasIsLocation,
            610 => Self::LocAliasHasKeyword,
            650 => Self::IsLinkedTo,
            651 => Self::GetKeywordDataForCurrentLocation,
            32 => Self::GetInSameCell,
            62 => Self::IsWeather(WeatherKind::Rainy),
            75 => Self::IsWeather(WeatherKind::Snowy),
            149 => Self::GetIsCurrentWeather,
            248 => Self::IsScenePlaying,
            266 => Self::IsWeather(WeatherKind::Pleasant),
            375 => Self::GetCrimeGold(Crimes::Violent),
            376 => Self::GetCrimeGold(Crimes::Nonviolent),
            459 => Self::GetCrimeGold(Crimes::All),
            720 => Self::GetTargetHeight,
            161 => Self::GetIsCurrentPackage,
            214 => Self::HasMagicEffect,
            277 => Self::GetBaseActorValue,
            503 => Self::GetAllowWorldInteractions,
            563 => Self::LocationHasRefType,
            591 => Self::GetRefTypeCount(LifeState::Dead),
            592 => Self::GetRefTypeCount(LifeState::Alive),
            600 => Self::GetLocAliasRefTypeCount(LifeState::Dead),
            601 => Self::GetLocAliasRefTypeCount(LifeState::Alive),
            640 => Self::GetActorValuePercent,
            715 => Self::IsUndead,
            125 => Self::IsGuard,
            596 => Self::SpellHasKeyword,
            613 => Self::IsFurnitureAnimType,
            630 => Self::GetVMScriptVariable,
            612 => Self::GetNumericPackageData,
            570 => Self::HasEquippedSpell,
            430 => Self::GetHealthPercentage,
            358 => Self::IsPlayerMovingIntoNewSpace,
            682 => Self::WornHasKeyword,
            722 => Self::WornApparelHasKeywordCount,
            117 => Self::IsPlayerInRegion,
            132 => Self::GetPCInFaction,
            444 => Self::GetInCurrentLocFormList,
            604 => Self::IsInSameCurrentLocAsRefAlias,
            639 => Self::GetWithinDistance,
            278 => Self::IsOwner,
            611 => Self::IsNullPackageData,
            555 => Self::HasLoaded3D,
            391 => Self::IsPC1stPerson,
            616 => Self::GetLowestRelationshipRank,
            432 => Self::GetIsObjectType,
            487 => Self::IsCarryable,
            180 => Self::HasSameEditorLocAsRef,
            99 => Self::GetHeadingAngle,
            584 => Self::GetRelativeAngle,
            6 => Self::GetPos,
            353 => Self::IsActor,
            641 => Self::IsUnique,
            698 => Self::IsAllowedToFly,
            731 => Self::CanFlyHere,
            699 => Self::HasMagicEffectKeyword,
            223 => Self::IsSpellTarget,
            5 => Self::GetLocked,
            157 => Self::GetOpenState,
            491 => Self::GetMapMarkerVisible,
            203 => Self::GetDestroyed,
            470 => Self::GetDestructionStage,
            _ => return Activity::from_number(number).map(Self::Activity),
        })
    }

    /// Whether the first parameter names a reference.
    fn takes_reference(self) -> bool {
        matches!(
            self,
            Self::GetDistance
                | Self::GetIsReference
                | Self::GetRelationshipRank
                | Self::IsLinkedTo
                | Self::HasFamilyRelationship
                | Self::HasAssociationType
                | Self::GetInSameCell
                | Self::HasSameEditorLocAsRef
                | Self::GetHeadingAngle
                | Self::GetRelativeAngle
                | Self::GetTargetHeight
                | Self::GetVMScriptVariable
                | Self::GetWithinDistance
        )
    }

    /// Whether the flags for aliases and package data have nothing to change: the function has no
    /// parameter, or the parameter is the number of a quest alias anyway.
    fn ignores_reference_flags(self) -> bool {
        matches!(
            self,
            Self::GetDead
                | Self::HasLoaded3D
                | Self::IsPC1stPerson
                | Self::GetLowestRelationshipRank
                | Self::IsCarryable
                | Self::Activity(Activity::OffersServices)
                | Self::GetIsAliasRef
                | Self::LocAliasIsLocation
                | Self::IsInSameCurrentLocAsRefAlias
        )
    }
}

/// Items of one kind in an inventory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ItemCount {
    /// Items that are carried but not worn.
    pub carried: u32,
    /// Items that are worn.
    pub worn: u32,
}

/// Sex of an actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Sex {
    /// 0 in the parameter.
    Male,
    /// 1 in the parameter.
    Female,
}

/// The reference of the player. Every load order has it under this id.
const PLAYER: FormId = FormId(0x14);

/// The number of the health among the actor values.
const HEALTH: i32 = 24;

/// The record of a gold coin.
const GOLD: FormId = FormId(0xF);

/// Questions about the game state. The engine implements them, and tests use a fake one.
///
/// The outer `None` always means "not available", and the condition is then reported as unknown. So
/// an engine can implement only the systems that it has, and the defaults answer nothing.
pub trait GameState {
    /// Ask the runtime about a function without a built-in rule. An absent provider leaves the
    /// function unknown. The evaluator still owns scope resolution and comparison.
    fn runtime_function(&self, _query: RuntimeQuery<'_>) -> Result<f32, UnknownReason> {
        Err(UnknownReason::Function)
    }

    /// The base record of a reference. For an actor from a leveled list this is the actor record
    /// that was picked.
    fn base_record(&self, _reference: FormId) -> Option<FormId> {
        None
    }

    /// Direct membership reading, independent of the rank stored on an actor.
    fn observed_membership(&self, _reference: FormId, _faction: FormId) -> Option<bool> {
        None
    }

    /// The rank of a reference in a faction. `Some(None)` when the faction is not in its list.
    fn faction_rank(&self, _reference: FormId, _faction: FormId) -> Option<Option<i8>> {
        None
    }

    /// The voice type of a reference. `Some(None)` when it has none.
    fn voice_type(&self, _reference: FormId) -> Option<Option<FormId>> {
        None
    }

    /// Whether the base record of a reference has a keyword. An actor also has the keywords of its
    /// race.
    fn has_keyword(&self, _reference: FormId, _keyword: FormId) -> Option<bool> {
        None
    }

    /// How many items of one kind a reference has. The item is never a form list.
    fn item_count(&self, _reference: FormId, _item: FormId) -> Option<ItemCount> {
        None
    }

    /// The entries of a form list, or the record itself when it is no form list.
    fn form_list(&self, _record: FormId) -> Option<Vec<FormId>> {
        None
    }

    /// The highest stage that a quest has reached. A lower stage that is set later does not change
    /// it.
    fn quest_stage(&self, _quest: FormId) -> Option<u16> {
        None
    }

    /// Whether a stage was set at some time. A stage that was skipped is not done.
    fn quest_stage_done(&self, _quest: FormId, _stage: i32) -> Option<bool> {
        None
    }

    /// The reference that fills an alias of a quest. `Some(None)` when the alias is empty.
    fn alias_reference(&self, _quest: FormId, _alias: i32) -> Option<Option<FormId>> {
        None
    }

    /// Whether a reference is in an alias of a quest. This can be known without knowing what fills the
    /// alias: an alias for one actor never holds another one.
    fn is_in_alias(&self, quest: FormId, alias: i32, reference: FormId) -> Option<bool> {
        let filled = self.alias_reference(quest, alias)?;
        Some(filled == Some(reference))
    }

    /// The value of a script variable of a quest. The name is passed on exactly as authored.
    fn quest_variable(&self, _quest: FormId, _name: &str) -> Option<f32> {
        None
    }

    /// The current value of a global.
    fn global_value(&self, _global: FormId) -> Option<f32> {
        None
    }

    /// Owner named on the reference itself. An unowned reference gives Some(None).
    fn direct_owner(&self, _reference: FormId) -> Option<Option<FormId>> {
        None
    }

    /// Whether a package input is known to be null.
    fn null_package_data(&self, _scope: Scope, _input: i32) -> Option<bool> {
        None
    }

    /// Loaded models include those currently culled from the view.
    fn loaded_3d(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// The player's current camera mode.
    fn first_person(&self) -> Option<bool> {
        None
    }

    /// Minimum defined rank, or zero for a known empty set.
    fn lowest_relationship_rank(&self, _reference: FormId) -> Option<i8> {
        None
    }

    /// Numeric form type of the base object.
    fn object_type(&self, _reference: FormId) -> Option<i32> {
        None
    }

    /// Rotation in degrees around the three placement axes.
    fn angles(&self, _reference: FormId) -> Option<[f32; 3]> {
        None
    }

    /// Horizontal displacement in a shared coordinate space, east and north.
    fn horizontal_offset(&self, _from: FormId, _to: FormId) -> Option<[f32; 2]> {
        None
    }

    /// The distance between two references in game units. Whether it is defined between two cells or
    /// worldspaces is unverified, so return `None` there.
    fn distance(&self, _from: FormId, _to: FormId) -> Option<f32> {
        None
    }

    /// The current value of an actor value, by its number. The wiki says that health stopped working
    /// in this function with update 1.5, but not what it gives, so return `None` for health.
    fn actor_value(&self, _reference: FormId, _value: i32) -> Option<f32> {
        None
    }

    /// An actor value without its modifiers.
    fn base_actor_value(&self, _reference: FormId, _value: i32) -> Option<f32> {
        None
    }

    /// The part of its maximum that an actor value has, from 0 to 1.
    fn actor_value_part(&self, _reference: FormId, _value: i32) -> Option<f32> {
        None
    }

    /// Whether an actor other than the player has the keyword for undead or was reanimated.
    fn is_undead(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// Whether a spell that can apply the magic effect works on a reference.
    fn has_magic_effect(&self, _reference: FormId, _effect: FormId) -> Option<bool> {
        None
    }

    /// The package that an actor runs, or `None` when it runs none.
    fn package(&self, _reference: FormId) -> Option<Option<FormId>> {
        None
    }

    /// Whether the package of an actor allows it to use the world. True for everything else.
    fn allows_world_interactions(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// Whether a location has a reference of a type. The subject is the location itself, or a
    /// reference in it.
    fn location_has_reference_type(&self, _subject: FormId, _kind: FormId) -> Option<bool> {
        None
    }

    /// How many references of a type a location has. Only the ones that were placed there count.
    fn reference_count(&self, _location: FormId, _kind: FormId, _state: LifeState) -> Option<u32> {
        None
    }

    /// The hour of the game day, from 0 up to 24, with minutes as the fraction.
    fn hour(&self) -> Option<f32> {
        None
    }

    /// The next number for `GetRandomPercent`. The caller chooses the source, so that tests and
    /// replays can repeat it. The wiki gives a whole number from 0 to 99.
    fn random_percent(&self) -> Option<f32> {
        None
    }

    /// Whether a reference is disabled now.
    fn is_disabled(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// Whether a reference is dead.
    fn is_dead(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// The race of a reference. `Some(None)` when it has none.
    fn race(&self, _reference: FormId) -> Option<Option<FormId>> {
        None
    }

    /// The sex of a reference. `None` also for one that is not an actor.
    fn sex(&self, _reference: FormId) -> Option<Sex> {
        None
    }

    /// Whether the actor ignores combat under its active package.
    fn ignores_combat(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// What a reference is doing, as the number that the function gives.
    fn activity(&self, _reference: FormId, _activity: Activity) -> Option<f32> {
        None
    }

    /// The same for a question about one other reference or record: the victim, the furniture or
    /// the keyword of the target.
    fn activity_with(
        &self,
        _reference: FormId,
        _activity: Activity,
        _about: FormId,
    ) -> Option<f32> {
        None
    }

    /// The current weather. During a change it is the new one.
    fn weather(&self) -> Option<FormId> {
        None
    }

    /// How much of the current weather is of a kind, from 0 to 1. Only a change gives a fraction.
    fn weather_share(&self, _kind: WeatherKind) -> Option<f32> {
        None
    }

    /// Whether a scene is playing.
    fn is_scene_playing(&self, _scene: FormId) -> Option<bool> {
        None
    }

    /// Gold that the player owes a faction. Without one it is the crime faction of the reference.
    fn crime_gold(
        &self,
        _reference: FormId,
        _faction: Option<FormId>,
        _crimes: Crimes,
    ) -> Option<u32> {
        None
    }

    /// How much higher `other` is than `reference`.
    fn height_difference(&self, _reference: FormId, _other: FormId) -> Option<f32> {
        None
    }

    /// 0 not sitting, 1 loading the sitting idle, 2 getting ready to sit, 3 sitting, 4 getting ready
    /// to stand up. On a horse 11 to 14 stand for the same four steps, but the wiki warns that the
    /// game does not always give them. The player never has 1 or 11.
    fn sitting(&self, _reference: FormId) -> Option<u8> {
        None
    }

    /// Whether a reference is talking to the player.
    fn is_talking_to_player(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// The cell that a reference is in now.
    fn cell(&self, _reference: FormId) -> Option<FormId> {
        None
    }

    /// The worldspace that a reference is in now. `Some(None)` inside an interior.
    fn worldspace(&self, _reference: FormId) -> Option<Option<FormId>> {
        None
    }

    /// Whether a reference is in a location now, also when it is in a part of that location.
    fn is_in_location(&self, _reference: FormId, _location: FormId) -> Option<bool> {
        None
    }

    /// Whether a reference was placed in a location, also when it was placed in a part of it.
    fn is_placed_in_location(&self, _reference: FormId, _location: FormId) -> Option<bool> {
        None
    }

    /// The innermost location that a reference is in now. `Some(None)` when it is in none.
    fn location(&self, _reference: FormId) -> Option<Option<FormId>> {
        None
    }

    /// The innermost location where a reference was placed. `Some(None)` when that place has none.
    fn placed_location(&self, _reference: FormId) -> Option<Option<FormId>> {
        None
    }

    /// The nearest location with a keyword, from a location outwards. `Some(None)` when there is
    /// none.
    fn enclosing_location(&self, _location: FormId, _keyword: FormId) -> Option<Option<FormId>> {
        None
    }

    /// Whether a location itself has a keyword.
    fn is_location_of_kind(&self, _location: FormId, _keyword: FormId) -> Option<bool> {
        None
    }

    /// Whether a reference is in an interior cell now.
    fn is_in_interior(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// The reference that is linked to a reference with a keyword, or without one. `Some(None)` when
    /// there is no such link.
    fn linked_reference(
        &self,
        _reference: FormId,
        _keyword: Option<FormId>,
    ) -> Option<Option<FormId>> {
        None
    }

    /// The current level of an actor.
    fn level(&self, _reference: FormId) -> Option<u16> {
        None
    }

    /// How many actors with a base record are dead.
    fn dead_count(&self, _base: FormId) -> Option<u32> {
        None
    }

    /// Whether an actor is a child.
    fn is_child(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// Whether an actor is essential.
    fn is_essential(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// Whether an actor is a ghost.
    fn is_ghost(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// Whether two actors have a relationship with an association type, or without one with any type
    /// that is marked as family.
    fn has_association(
        &self,
        _reference: FormId,
        _other: FormId,
        _kind: Option<FormId>,
    ) -> Option<bool> {
        None
    }

    /// Whether the actor has this association with anyone, or any family tie for no kind.
    fn has_any_association(&self, _reference: FormId, _kind: Option<FormId>) -> Option<bool> {
        None
    }

    /// Whether the location that a reference is in now has a keyword.
    fn location_has_keyword(&self, _reference: FormId, _keyword: FormId) -> Option<bool> {
        None
    }

    /// The number stored for a keyword of a location. The wiki gives 0 when none was stored.
    fn location_keyword_data(&self, _location: FormId, _keyword: FormId) -> Option<f32> {
        None
    }

    /// Whether a reference has a location reference type.
    fn has_reference_type(&self, _reference: FormId, _kind: FormId) -> Option<bool> {
        None
    }

    /// Whether a reference has an item equipped. The item is never a form list. The wiki says that
    /// the function misses items in the left hand, so return `None` for an item that is only there.
    fn is_equipped(&self, _reference: FormId, _item: FormId) -> Option<bool> {
        None
    }

    /// The number for the kind of item in a hand, by the number of the casting source: 0 nothing,
    /// 1 sword, 2 dagger, 3 axe, 4 mace, 5 two-handed sword, 6 two-handed axe or mace, 7 bow,
    /// 8 staff, 9 spell, 10 shield, 11 torch, 12 crossbow.
    fn equipped_item_type(&self, _reference: FormId, _source: i32) -> Option<u8> {
        None
    }

    /// The shout that a reference has equipped. `Some(None)` when it has none.
    fn equipped_shout(&self, _reference: FormId) -> Option<Option<FormId>> {
        None
    }

    /// Whether the spell of a casting source has a keyword. `Some(false)` when no spell is equipped
    /// there.
    fn equipped_spell_has_keyword(
        &self,
        _reference: FormId,
        _source: i32,
        _keyword: FormId,
    ) -> Option<bool> {
        None
    }

    /// Whether a reference has a spell equipped at a casting source.
    fn has_equipped_spell(&self, _reference: FormId, _source: i32) -> Option<bool> {
        None
    }

    /// Number of the armor and weapons with a keyword that an actor has equipped.
    fn worn_with_keyword(&self, _reference: FormId, _keyword: FormId) -> Option<u32> {
        None
    }

    /// Whether the cell of a reference belongs to a region.
    fn is_cell_in_region(&self, _reference: FormId, _region: FormId) -> Option<bool> {
        None
    }

    /// The position of a reference in its cell or worldspace.
    fn place(&self, _reference: FormId) -> Option<[f32; 3]> {
        None
    }

    /// Whether a reference is an actor.
    fn is_actor(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// Whether the record of an actor is marked as unique.
    fn is_unique(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// Whether an actor may fly: its race can, and nothing keeps it on the ground.
    fn may_fly(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// Whether a reference is in a worldspace that has height data for flying.
    fn has_flight_heights(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// Whether a spell that can apply a magic effect with the keyword works on a reference.
    fn has_magic_effect_keyword(&self, _reference: FormId, _keyword: FormId) -> Option<bool> {
        None
    }

    /// Whether a spell, an enchantment, an ingredient or a potion works on a reference.
    fn is_spell_target(&self, _reference: FormId, _spell: FormId) -> Option<bool> {
        None
    }

    /// Whether a reference is locked.
    fn is_locked(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// 0 for no door, 1 open, 2 opening, 3 closed, 4 closing.
    fn open_state(&self, _reference: FormId) -> Option<u8> {
        None
    }

    /// 0 for no map marker or a hidden one, 1 for a visible one, 2 for one to travel to as well.
    fn map_marker(&self, _reference: FormId) -> Option<u8> {
        None
    }

    /// The damage stage of a reference, 0 without damage.
    fn destruction_stage(&self, _reference: FormId) -> Option<u8> {
        None
    }

    /// Whether the player is in a loading screen on the way to another place.
    fn is_player_changing_place(&self) -> Option<bool> {
        None
    }

    /// The number in an input of a package: the value of a whole or a decimal number, 1 or 0 for
    /// yes or no, and 0 for an input of another kind.
    fn package_number(&self, _package: FormId, _input: i32) -> Option<f32> {
        None
    }

    /// The reference in an input of the package in the scope. The subject of the scope is the actor
    /// that runs the package. `Some(None)` when the input names no reference.
    fn package_reference(&self, _scope: Scope, _input: i32) -> Option<Option<FormId>> {
        None
    }

    /// Whether the class of a reference is one of guards.
    fn is_guard(&self, _reference: FormId) -> Option<bool> {
        None
    }

    /// The value of a script variable of a reference, by the name that the compiled script has.
    fn script_variable(&self, _reference: FormId, _name: &str) -> Option<f32> {
        None
    }

    /// Whether a reference has a spell.
    fn has_spell(&self, _reference: FormId, _spell: FormId) -> Option<bool> {
        None
    }

    /// Whether a reference has a perk.
    fn has_perk(&self, _reference: FormId, _perk: FormId) -> Option<bool> {
        None
    }

    /// The relationship between two references, from 4 (lover) to -4 (archnemesis).
    fn relationship_rank(&self, _reference: FormId, _other: FormId) -> Option<i8> {
        None
    }

    /// Whether a quest is running.
    fn is_quest_running(&self, _quest: FormId) -> Option<bool> {
        None
    }

    /// Whether a quest is completed.
    fn is_quest_completed(&self, _quest: FormId) -> Option<bool> {
        None
    }

    /// The location that fills an alias of a quest. `Some(None)` when the alias is empty.
    fn alias_location(&self, _quest: FormId, _alias: i32) -> Option<Option<FormId>> {
        None
    }

    /// Whether an action of a scene is complete.
    fn is_scene_action_complete(&self, _scene: FormId, _action: i32) -> Option<bool> {
        None
    }

    /// Whether the item that is being tempered is enchanted.
    fn is_tempering_enchanted_item(&self) -> Option<bool> {
        None
    }

    /// The answer of `GetEventData`. The first parameter names the function and the member of the
    /// story event, the second one is its argument.
    fn event_data(&self, _parameters: &[Parameter; 2]) -> Option<f32> {
        None
    }

    /// Read the event retained by this quest, or the current event for an unowned list.
    /// Providers with a single event can keep implementing event_data.
    fn scoped_event_data(&self, _scope: Scope, parameters: &[Parameter; 2]) -> Option<f32> {
        self.event_data(parameters)
    }

    /// Find the reference for a run-on, as [`Facts::run_on`] describes.
    fn run_on(&self, call: Call<'_>) -> Result<Option<FormId>, UnknownReason> {
        Err(UnknownReason::RunOn(call.item.run_on))
    }
}

/// Inputs available to an extension after run-on and swap. The provider returns a raw number
/// independently of the comparison, the global used by it and the surrounding list.
#[derive(Clone, Copy, Debug)]
pub struct RuntimeQuery<'a> {
    /// Number from the converted condition.
    pub function: u16,
    /// Subject and target are already resolved. Either can still be absent.
    pub scope: Scope,
    /// Unmodified parameters, including any missing fields.
    pub parameters: &'a [Parameter; 2],
    /// Reference arguments name quest aliases.
    pub uses_aliases: bool,
    /// Reference arguments name package inputs.
    pub uses_package_data: bool,
    /// Whether the subject is still the actor that runs the package, after run-on and swap.
    pub subject_runs_package: bool,
}

/// Answers the functions of [`ConditionFunction`] from a [`GameState`].
#[derive(Clone, Copy, Debug)]
pub struct Functions<'a, G: ?Sized>(pub &'a G);

impl<G: GameState + ?Sized> Facts for Functions<'_, G> {
    fn function(&self, call: Call<'_>) -> Result<f32, UnknownReason> {
        let game = self.0;
        let flags = call.item.flags;
        let Some(function) = ConditionFunction::from_number(call.item.function) else {
            let value = game.runtime_function(RuntimeQuery {
                function: call.item.function,
                scope: call.scope,
                parameters: &call.item.parameters,
                uses_aliases: flags.contains(Flags::USE_ALIASES),
                uses_package_data: flags.contains(Flags::USE_PACKAGE_DATA),
                subject_runs_package: subject_runs_package(call.item),
            })?;
            return if value.is_finite() {
                Ok(value)
            } else {
                Err(UnknownReason::Fact("a finite runtime value"))
            };
        };
        // These flags change only parameters that name a reference; `reference` handles them.
        if !(function.takes_reference() || function.ignores_reference_flags())
            && (flags.contains(Flags::USE_ALIASES) || flags.contains(Flags::USE_PACKAGE_DATA))
        {
            return Err(UnknownReason::Unsettled(
                "whether the alias and package data flags change this function",
            ));
        }
        match function {
            ConditionFunction::GetItemCount => {
                let subject = subject(call)?;
                let mut total = 0_u64;
                for item in expand(game, record(call, 0)?)? {
                    let count = fact(game.item_count(subject, item), "the item count")?;
                    if count.worn > 0 {
                        return Err(UnknownReason::Unsettled("whether worn items are counted"));
                    }
                    total += u64::from(count.carried);
                }
                Ok(whole_number(total))
            }
            ConditionFunction::GetStage => {
                fact(game.quest_stage(record(call, 0)?), "the quest stage").map(f32::from)
            }
            ConditionFunction::GetStageDone => {
                let stage = number(call, 1)?;
                fact(
                    game.quest_stage_done(record(call, 0)?, stage),
                    "whether the quest stage is done",
                )
                .map(truth)
            }
            // A resolved empty slot cannot supply an actor or object that matches
            // a particular form. Still require the comparison operand.
            ConditionFunction::GetInFaction
            | ConditionFunction::HasKeyword
            | ConditionFunction::GetIsRace
            | ConditionFunction::GetInCell
            | ConditionFunction::GetInCurrentLoc
                if empty_run_on(call) =>
            {
                record(call, 0)?;
                Ok(truth(false))
            }
            ConditionFunction::GetInFaction => is_member(game, subject(call)?, record(call, 0)?),
            // Creation Kit wiki, `WornHasKeyword` (revision 18055).
            ConditionFunction::WornHasKeyword => {
                let count = game.worn_with_keyword(subject(call)?, record(call, 0)?);
                Ok(truth(fact(count, "what the subject wears")? > 0))
            }
            // Creation Kit wiki, `WornApparelHasKeywordCount` (revision 23314): without shields,
            // amulets and necklaces.
            ConditionFunction::WornApparelHasKeywordCount => {
                let count = game.worn_with_keyword(subject(call)?, record(call, 0)?);
                match fact(count, "what the subject wears")? {
                    0 => Ok(0.0),
                    _ => Err(UnknownReason::Unsettled(
                        "which of the worn pieces are shields or amulets",
                    )),
                }
            }
            // Creation Kit wiki, `IsPlayerInRegion` (revision 12501): only the cell counts.
            ConditionFunction::IsPlayerInRegion => yes_no(
                game.is_cell_in_region(PLAYER, record(call, 0)?),
                "the regions of the cell of the player",
            ),
            ConditionFunction::GetPCInFaction => is_member(game, PLAYER, record(call, 0)?),
            // Creation Kit wiki, `GetInCurrentLocFormList` (revision 10867): parent locations count.
            ConditionFunction::GetInCurrentLocFormList => {
                let list = record(call, 0)?;
                let subject = subject(call)?;
                let mut open = false;
                for location in expand(game, list)? {
                    match game.is_in_location(subject, location) {
                        Some(true) => return Ok(truth(true)),
                        Some(false) => {}
                        None => open = true,
                    }
                }
                yes_no((!open).then_some(false), "the current location")
            }
            ConditionFunction::IsInSameCurrentLocAsRefAlias => {
                same_location(game, call, |reference| game.location(reference))
            }
            // Creation Kit wiki, `GetWithinDistance` (revision 23574): the same distance is no.
            ConditionFunction::GetWithinDistance => {
                let subject = subject(call)?;
                let other = reference(game, call)?;
                let limit = if call.item.flags.contains(Flags::USE_PACKAGE_DATA) {
                    // The records name two inputs of the package then.
                    let input = number(call, 1)?;
                    fact(
                        game.package_number(package(call)?, input),
                        "the package data",
                    )?
                } else {
                    let raw = parameter(call, 1).raw;
                    f32::from_bits(raw.ok_or(UnknownReason::ParameterMissing(1))?)
                };
                let distance = fact(game.distance(subject, other), "the distance")?;
                // A comparison with NaN or infinity would look like a real answer.
                let limit = fact(
                    limit.is_finite().then_some(limit),
                    "a finite distance limit",
                )?;
                let distance = fact(
                    distance.is_finite().then_some(distance),
                    "a finite distance",
                )?;
                Ok(truth(distance < limit))
            }
            // IsOwner (12478). An omitted owner asks about an unowned reference.
            ConditionFunction::IsOwner => {
                let wanted = optional_record(call, 0)?;
                let owner = fact(game.direct_owner(subject(call)?), "the direct owner")?;
                Ok(truth(owner == wanted))
            }
            // IsNullPackageData (12460). An unreadable input is not a null value.
            ConditionFunction::IsNullPackageData => {
                let input = number(call, 0)?;
                package(call)?;
                subject(call)?;
                if !subject_runs_package(call.item) {
                    return Err(UnknownReason::Fact("the actor running the package"));
                }
                yes_no(
                    game.null_package_data(call.scope, input),
                    "whether the package input is null",
                )
            }
            // Creation Kit wiki, HasLoaded3D (11833), Is3DLoaded - ObjectReference (25388).
            ConditionFunction::HasLoaded3D => yes_no(
                game.loaded_3d(subject(call)?),
                "whether the model is loaded",
            ),
            // IsPC1stPerson (12480) asks about the player regardless of the subject.
            ConditionFunction::IsPC1stPerson => {
                yes_no(game.first_person(), "the player camera mode")
            }
            // GetLowestRelationshipRank (11023).
            ConditionFunction::GetLowestRelationshipRank => fact(
                game.lowest_relationship_rank(subject(call)?),
                "the lowest relationship rank",
            )
            .map(f32::from),
            // Creation Kit wiki, GetIsObjectType (10918) and GetType - Form (25329).
            ConditionFunction::GetIsObjectType => {
                let wanted = number(call, 0)?;
                let actual = fact(game.object_type(subject(call)?), "the base object type")?;
                Ok(truth(actual == wanted))
            }
            // IsCarryable (23601) includes every light, regardless of its flags.
            ConditionFunction::IsCarryable => {
                let kind = fact(game.object_type(subject(call)?), "the base object type")?;
                Ok(truth(matches!(
                    kind,
                    23 | 26 | 27 | 30..=33 | 41 | 42 | 45 | 46 | 48 | 49 | 52 | 53
                )))
            }
            // HasSameEditorLocAsRef (11862).
            ConditionFunction::HasSameEditorLocAsRef => {
                let other = reference(game, call)?;
                compare_locations(
                    game,
                    subject(call)?,
                    optional_record(call, 1)?,
                    Some(other),
                    |id| game.placed_location(id),
                )
            }
            // GetRelativeAngle (11445) subtracts the target angle and wraps at 360.
            ConditionFunction::GetRelativeAngle => {
                let named = parameter(call, 0);
                let is_bound =
                    flags.contains(Flags::USE_ALIASES) || flags.contains(Flags::USE_PACKAGE_DATA);
                let other = if named.raw == Some(0) && named.form.is_none() && !is_bound {
                    // The same page: an empty reference is the target.
                    call.scope.target.ok_or(UnknownReason::Unsettled(
                        "what an empty reference gives without a target",
                    ))?
                } else {
                    reference(game, call)?
                };
                let axis = axis(call, 1)?;
                let own = fact(game.angles(subject(call)?), "the subject rotation")?;
                let target = fact(game.angles(other), "the target rotation")?;
                Ok((own[axis] - target[axis]).rem_euclid(360.0) % 360.0)
            }
            // GetHeadingAngle (10813) and GetHeadingAngle - ObjectReference (25162).
            ConditionFunction::GetHeadingAngle => {
                let from = subject(call)?;
                let to = reference(game, call)?;
                let [east, north] =
                    fact(game.horizontal_offset(from, to), "the horizontal offset")?;
                if east == 0.0 && north == 0.0 {
                    return Err(UnknownReason::Unsettled(
                        "the heading to a coincident point",
                    ));
                }
                let yaw = fact(game.angles(from), "the subject rotation")?[2];
                let turn = (east.atan2(north).to_degrees() - yaw) % 360.0;
                if matches!(turn.abs(), 180.0) {
                    return Err(UnknownReason::Unsettled("the sign of an exact half turn"));
                }
                Ok(if turn.abs() > 180.0 {
                    turn - turn.signum() * 360.0
                } else {
                    turn
                })
            }
            ConditionFunction::GetPos => {
                let axis = axis(call, 0)?;
                Ok(fact(game.place(subject(call)?), "the position")?[axis])
            }
            ConditionFunction::IsActor => yes_no(
                game.is_actor(subject(call)?),
                "whether the subject is an actor",
            ),
            ConditionFunction::IsUnique => yes_no(
                game.is_unique(subject(call)?),
                "whether the subject is unique",
            ),
            // Creation Kit wiki, `IsAllowedToFly` (revision 12202).
            ConditionFunction::IsAllowedToFly => {
                yes_no(game.may_fly(subject(call)?), "whether the subject may fly")
            }
            // Creation Kit wiki, `CanFlyHere` (revision 8207).
            ConditionFunction::CanFlyHere => yes_no(
                game.has_flight_heights(subject(call)?),
                "the height data of the worldspace",
            ),
            // Creation Kit wiki, `HasMagicEffectKeyword` (revision 11845): an effect counts also when
            // its conditions are not met.
            ConditionFunction::HasMagicEffectKeyword => yes_no(
                game.has_magic_effect_keyword(subject(call)?, record(call, 0)?),
                "the magic effects on the subject",
            ),
            ConditionFunction::IsSpellTarget => yes_no(
                game.is_spell_target(subject(call)?, record(call, 0)?),
                "the spells that work on the subject",
            ),
            ConditionFunction::GetLocked => yes_no(
                game.is_locked(subject(call)?),
                "whether the subject is locked",
            ),
            ConditionFunction::GetOpenState => {
                let state = game.open_state(subject(call)?);
                fact(state, "whether the subject is open").map(f32::from)
            }
            ConditionFunction::GetMapMarkerVisible => {
                let state = game.map_marker(subject(call)?);
                fact(state, "the map marker").map(f32::from)
            }
            ConditionFunction::GetDestroyed => {
                let stage = game.destruction_stage(subject(call)?);
                match fact(stage, "the damage of the subject")? {
                    0 => Ok(truth(false)),
                    _ => Err(UnknownReason::Unsettled("which damage stage is destroyed")),
                }
            }
            ConditionFunction::GetDestructionStage => {
                let stage = game.destruction_stage(subject(call)?);
                fact(stage, "the damage of the subject").map(f32::from)
            }
            ConditionFunction::GetIsID => {
                let expected = record(call, 0)?;
                if empty_run_on(call) {
                    return Ok(truth(false));
                }
                let base = fact(game.base_record(subject(call)?), "the base record")?;
                Ok(truth(base == expected))
            }
            ConditionFunction::GetGlobalValue => {
                let global = record(call, 0)?;
                game.global_value(global)
                    .ok_or(UnknownReason::Global(global))
            }
            ConditionFunction::GetIsVoiceType => {
                let expected = record(call, 0)?;
                let voice = fact(game.voice_type(subject(call)?), "the voice type")?;
                let accepted = expand(game, expected)?;
                Ok(truth(voice.is_some_and(|voice| accepted.contains(&voice))))
            }
            ConditionFunction::HasKeyword => fact(
                game.has_keyword(subject(call)?, record(call, 0)?),
                "whether the subject has the keyword",
            )
            .map(truth),
            ConditionFunction::GetIsAliasRef => {
                let quest = call.scope.quest.ok_or(UnknownReason::NoQuest)?;
                if empty_run_on(call) {
                    fact(
                        game.alias_reference(quest, number(call, 0)?),
                        "the reference in the quest alias",
                    )?
                    .ok_or(EMPTY_ALIAS)?;
                    return Ok(truth(false));
                }
                let subject = subject(call)?;
                let is_in_alias = game.is_in_alias(quest, number(call, 0)?, subject);
                fact(is_in_alias, "the reference in the quest alias").map(truth)
            }
            ConditionFunction::GetVMQuestVariable => {
                let name = parameter(call, 1)
                    .text
                    .as_deref()
                    .ok_or(UnknownReason::ParameterMissing(1))?;
                fact(
                    game.quest_variable(record(call, 0)?, name),
                    "the quest variable",
                )
            }
            // Creation Kit wiki, `GetVMScriptVariable` (revision 25341).
            ConditionFunction::GetVMScriptVariable => {
                let name = parameter(call, 1)
                    .text
                    .as_deref()
                    .ok_or(UnknownReason::ParameterMissing(1))?;
                fact(
                    game.script_variable(reference(game, call)?, name),
                    "the script variable",
                )
            }
            // Creation Kit wiki, `IsGuard` (revision 12330).
            ConditionFunction::IsGuard => {
                yes_no(game.is_guard(subject(call)?), "the class of the subject")
            }
            // Creation Kit wiki, `GetNumericPackageData` (revision 24711).
            ConditionFunction::GetNumericPackageData => {
                let input = number(call, 0)?;
                let package = package(call)?;
                fact(game.package_number(package, input), "the package data")
            }
            // Creation Kit wiki, `HasEquippedSpell` (revision 23531). The condition cannot name the
            // spell, and the page calls it broken for that, so only "no spell" has an answer.
            ConditionFunction::HasEquippedSpell => {
                let source = number(call, 0)?;
                let has = game.has_equipped_spell(subject(call)?, source);
                match fact(has, "the equipped spell")? {
                    false => Ok(truth(false)),
                    true => Err(UnknownReason::Unsettled("which spell the condition means")),
                }
            }
            // Creation Kit wiki, `GetHealthPercentage` (revision 10816).
            ConditionFunction::GetHealthPercentage => {
                let part = game.actor_value_part(subject(call)?, HEALTH);
                fact(part, "the part of the health")
            }
            // Creation Kit wiki, `IsPlayerMovingIntoNewSpace` (revision 12504).
            ConditionFunction::IsPlayerMovingIntoNewSpace => yes_no(
                game.is_player_changing_place(),
                "whether the player changes the place",
            ),
            // Creation Kit wiki, `SpellHasKeyword` (revision 16048).
            ConditionFunction::SpellHasKeyword => {
                let (source, keyword) = (number(call, 0)?, record(call, 1)?);
                yes_no(
                    game.equipped_spell_has_keyword(subject(call)?, source, keyword),
                    "the equipped spell",
                )
            }
            // The numbers of the kinds are not described, so only "none" has an answer.
            ConditionFunction::IsFurnitureAnimType => {
                number(call, 0)?;
                match fact(game.sitting(subject(call)?), "whether the subject sits")? {
                    0 => Ok(truth(false)),
                    _ => Err(UnknownReason::Unsettled("the kind of the furniture")),
                }
            }
            ConditionFunction::GetDistance => {
                let subject = subject(call)?;
                let other = reference(game, call)?;
                fact(game.distance(subject, other), "the distance")
            }
            ConditionFunction::GetActorValue => {
                let value = number(call, 0)?;
                fact(game.actor_value(subject(call)?, value), "the actor value")
            }
            ConditionFunction::GetBaseActorValue => {
                let value = number(call, 0)?;
                let base = game.base_actor_value(subject(call)?, value);
                fact(base, "the base actor value")
            }
            ConditionFunction::GetActorValuePercent => {
                let value = number(call, 0)?;
                let part = game.actor_value_part(subject(call)?, value);
                fact(part, "the part of the actor value")
            }
            ConditionFunction::IsUndead => {
                let subject = subject(call)?;
                // Creation Kit wiki, `IsUndead` (revision 12602).
                if subject == PLAYER {
                    return Ok(truth(false));
                }
                yes_no(game.is_undead(subject), "whether the subject is undead")
            }
            ConditionFunction::HasMagicEffect => yes_no(
                game.has_magic_effect(subject(call)?, record(call, 0)?),
                "the magic effects on the subject",
            ),
            ConditionFunction::GetIsCurrentPackage => {
                let expected = record(call, 0)?;
                let package = fact(game.package(subject(call)?), "the current package")?;
                Ok(truth(package == Some(expected)))
            }
            ConditionFunction::GetAllowWorldInteractions => yes_no(
                game.allows_world_interactions(subject(call)?),
                "whether the subject may use the world",
            ),
            ConditionFunction::LocationHasRefType => yes_no(
                game.location_has_reference_type(subject(call)?, record(call, 0)?),
                "the reference types of the location",
            ),
            ConditionFunction::GetRefTypeCount(state) => {
                let count = game.reference_count(record(call, 0)?, record(call, 1)?, state);
                fact(count, "the references of the location")
                    .map(|count| whole_number(count.into()))
            }
            ConditionFunction::GetLocAliasRefTypeCount(state) => {
                let kind = record(call, 1)?;
                // Only references assigned to the alias's editor location qualify.
                let Some(location) = alias_location(game, call)? else {
                    return Ok(0.0);
                };
                fact(
                    game.reference_count(location, kind, state),
                    "the references of the location",
                )
                .map(|count| whole_number(count.into()))
            }
            ConditionFunction::GetCurrentTime => fact(game.hour(), "the game hour"),
            ConditionFunction::GetRandomPercent => fact(game.random_percent(), "a random number"),
            ConditionFunction::GetDisabled => yes_no(
                game.is_disabled(subject(call)?),
                "whether the subject is disabled",
            ),
            ConditionFunction::GetDead => {
                yes_no(game.is_dead(subject(call)?), "whether the subject is dead")
            }
            ConditionFunction::GetIsRace => {
                let expected = record(call, 0)?;
                let race = fact(game.race(subject(call)?), "the race")?;
                Ok(truth(race == Some(expected)))
            }
            ConditionFunction::GetIsSex => {
                let expected = sex(call)?;
                if empty_run_on(call) {
                    return Ok(truth(false));
                }
                let actual = fact(game.sex(subject(call)?), "the sex of the subject")?;
                Ok(truth(actual == expected))
            }
            ConditionFunction::GetPCIsSex => {
                let expected = sex(call)?;
                let actual = fact(game.sex(PLAYER), "the sex of the player")?;
                Ok(truth(actual == expected))
            }
            ConditionFunction::GetFactionRank => {
                let faction = record(call, 0)?;
                // Creation Kit wiki 10718 gives -1 for a non-actor. Extend that
                // case only to a confirmed empty binding, never an unknown one.
                if empty_run_on(call) || game.is_actor(subject(call)?) == Some(false) {
                    return Ok(-1.0);
                }
                fact(
                    game.faction_rank(subject(call)?, faction),
                    "the faction rank",
                )
                // retail-default: Creation Kit wiki, GetFactionRank: -1 outside the faction.
                .map(|rank| rank.map_or(-1.0, f32::from))
            }
            ConditionFunction::GetIsReference => {
                if empty_run_on(call) {
                    // Two empty slots have no established identity comparison.
                    reference(game, call)?;
                    return Ok(truth(false));
                }
                let subject = subject(call)?;
                match reference(game, call) {
                    // GetIsReference (Creation Kit wiki 10921) tests reference identity.
                    // A present subject cannot equal a known empty reference input.
                    Err(EMPTY_ALIAS | EMPTY_PACKAGE_REFERENCE) => Ok(truth(false)),
                    other => Ok(truth(subject == other?)),
                }
            }
            ConditionFunction::GetSitting => {
                fact(game.sitting(subject(call)?), "the sitting state").map(f32::from)
            }
            ConditionFunction::IsInDialogueWithPlayer => yes_no(
                game.is_talking_to_player(subject(call)?),
                "whether the subject is talking to the player",
            ),
            ConditionFunction::GetInCell => {
                let expected = record(call, 0)?;
                let cell = fact(game.cell(subject(call)?), "the current cell")?;
                Ok(truth(cell == expected))
            }
            ConditionFunction::GetInWorldspace => {
                let expected = record(call, 0)?;
                let world = fact(game.worldspace(subject(call)?), "the current worldspace")?;
                let accepted = expand(game, expected)?;
                Ok(truth(world.is_some_and(|world| accepted.contains(&world))))
            }
            ConditionFunction::GetInCurrentLoc => {
                let location = record(call, 0)?;
                yes_no(
                    game.is_in_location(subject(call)?, location),
                    "the current location",
                )
            }
            ConditionFunction::GetInCurrentLocAlias => {
                if empty_run_on(call) {
                    alias_location(game, call)?.ok_or(EMPTY_LOCATION_ALIAS)?;
                    return Ok(truth(false));
                }
                let subject = subject(call)?;
                let Some(location) = alias_location(game, call)? else {
                    return not_in_empty_alias(game.location(subject), "the current location");
                };
                yes_no(
                    game.is_in_location(subject, location),
                    "the current location",
                )
            }
            ConditionFunction::GetIsEditorLocAlias => {
                let subject = subject(call)?;
                let Some(location) = alias_location(game, call)? else {
                    return not_in_empty_alias(
                        game.placed_location(subject),
                        "the location where the subject was placed",
                    );
                };
                yes_no(
                    game.is_placed_in_location(subject, location),
                    "the location where the subject was placed",
                )
            }
            ConditionFunction::LocationHasKeyword => {
                let keyword = record(call, 0)?;
                yes_no(
                    game.location_has_keyword(subject(call)?, keyword),
                    "whether the current location has the keyword",
                )
            }
            ConditionFunction::GetKeywordDataForLocation => fact(
                game.location_keyword_data(record(call, 0)?, record(call, 1)?),
                "the keyword data of the location",
            ),
            ConditionFunction::HasRefType => {
                let kind = record(call, 0)?;
                yes_no(
                    game.has_reference_type(subject(call)?, kind),
                    "the location reference type",
                )
            }
            ConditionFunction::GetEquipped => {
                let item = record(call, 0)?;
                let subject = subject(call)?;
                let mut equipped = Some(false);
                for item in expand(game, item)? {
                    match game.is_equipped(subject, item) {
                        Some(true) => return Ok(truth(true)),
                        Some(false) => {}
                        None => equipped = None,
                    }
                }
                yes_no(equipped, "whether the item is equipped")
            }
            ConditionFunction::GetEquippedItemType => {
                let source = number(call, 0)?;
                fact(
                    game.equipped_item_type(subject(call)?, source),
                    "the kind of the equipped item",
                )
                .map(f32::from)
            }
            ConditionFunction::GetEquippedShout => {
                // An empty parameter asks for any shout. A lost one has no number at all.
                let expected = match number(call, 0)? {
                    0 => None,
                    _ => Some(record(call, 0)?),
                };
                let shout = fact(game.equipped_shout(subject(call)?), "the equipped shout")?;
                Ok(truth(shout.is_some_and(|shout| {
                    expected.is_none_or(|expected| shout == expected)
                })))
            }
            ConditionFunction::HasSpell => {
                let spell = record(call, 0)?;
                yes_no(
                    game.has_spell(subject(call)?, spell),
                    "whether the subject has the spell",
                )
            }
            ConditionFunction::HasPerk => {
                let perk = record(call, 0)?;
                if number(call, 1)? != 0 {
                    return Err(UnknownReason::Unsettled(
                        "what the second parameter of HasPerk does",
                    ));
                }
                yes_no(
                    game.has_perk(subject(call)?, perk),
                    "whether the subject has the perk",
                )
            }
            ConditionFunction::GetRelationshipRank => {
                let subject = subject(call)?;
                let other = reference(game, call)?;
                fact(
                    game.relationship_rank(subject, other),
                    "the relationship rank",
                )
                .map(f32::from)
            }
            ConditionFunction::GetQuestRunning => yes_no(
                game.is_quest_running(record(call, 0)?),
                "whether the quest is running",
            ),
            ConditionFunction::GetQuestCompleted => yes_no(
                game.is_quest_completed(record(call, 0)?),
                "whether the quest is completed",
            ),
            ConditionFunction::IsSceneActionComplete => yes_no(
                game.is_scene_action_complete(record(call, 0)?, number(call, 1)?),
                "whether the scene action is complete",
            ),
            ConditionFunction::EPTemperingItemIsEnchanted => yes_no(
                game.is_tempering_enchanted_item(),
                "whether the tempered item is enchanted",
            ),
            ConditionFunction::GetEventData => {
                number(call, 0)?;
                fact(
                    game.scoped_event_data(call.scope, &call.item.parameters),
                    "the story event data",
                )
            }
            ConditionFunction::Activity(activity) => {
                // A question about something in particular needs to name it.
                let about = if matches!(activity, Activity::Killer | Activity::FurnitureReference) {
                    Some(reference(game, call)?)
                } else if matches!(
                    activity,
                    Activity::FurnitureObject | Activity::CombatTargetKeyword
                ) {
                    Some(record(call, 0)?)
                } else {
                    None
                };
                if let Some(about) = about {
                    return fact(
                        game.activity_with(subject(call)?, activity, about),
                        "what the subject is doing with it",
                    );
                }
                // Not 0: a fight that the actor ignores does not count.
                let not_ignored = activity == Activity::InCombat && number(call, 0)? != 0;
                let state = fact(
                    game.activity(subject(call)?, activity),
                    "what the subject is doing",
                )?;
                if not_ignored && state != 0.0 {
                    // IsInCombat (23447), IsIgnoringCombat (23448).
                    if fact(
                        game.ignores_combat(subject(call)?),
                        "whether the subject ignores the combat",
                    )? {
                        return Ok(0.0);
                    }
                }
                Ok(state)
            }
            ConditionFunction::GetIsCurrentWeather => {
                let expected = record(call, 0)?;
                Ok(truth(
                    fact(game.weather(), "the current weather")? == expected,
                ))
            }
            ConditionFunction::IsWeather(kind) => {
                fact(game.weather_share(kind), "the kind of the current weather")
            }
            ConditionFunction::IsScenePlaying => yes_no(
                game.is_scene_playing(record(call, 0)?),
                "whether the scene is playing",
            ),
            ConditionFunction::GetCrimeGold(crimes) => {
                let faction = optional_record(call, 0)?;
                let gold = game.crime_gold(subject(call)?, faction, crimes);
                Ok(whole_number(u64::from(fact(gold, "the crime gold")?)))
            }
            ConditionFunction::GetInSameCell => {
                let cell = |reference| fact(game.cell(reference), "the current cell");
                if empty_run_on(call) {
                    cell(reference(game, call)?)?;
                    return Ok(truth(false));
                }
                let subject = subject(call)?;
                match reference(game, call) {
                    Err(EMPTY_ALIAS | EMPTY_PACKAGE_REFERENCE) => {
                        cell(subject)?;
                        Ok(truth(false))
                    }
                    other => {
                        let other = other?;
                        Ok(truth(cell(subject)? == cell(other)?))
                    }
                }
            }
            ConditionFunction::GetTargetHeight => {
                let subject = subject(call)?;
                let other = reference(game, call)?;
                fact(game.height_difference(subject, other), "the height")
            }
            ConditionFunction::GetKeywordDataForCurrentLocation => {
                let keyword = record(call, 0)?;
                let location = fact(game.location(subject(call)?), "the current location")?;
                let Some(location) = location else {
                    // retail-default: Creation Kit wiki, GetKeywordDataForCurrentLocation (revision
                    // 23373): 0 without a current location.
                    return Ok(0.0);
                };
                fact(
                    game.location_keyword_data(location, keyword),
                    "the keyword data of the location",
                )
            }
            ConditionFunction::IsInInterior => yes_no(
                game.is_in_interior(subject(call)?),
                "whether the subject is in an interior",
            ),
            ConditionFunction::GetLevel => {
                fact(game.level(subject(call)?), "the level").map(f32::from)
            }
            ConditionFunction::GetPCIsRace => {
                let expected = record(call, 0)?;
                let race = fact(game.race(PLAYER), "the race of the player")?;
                Ok(truth(race == Some(expected)))
            }
            ConditionFunction::HasLinkedRef => {
                let keyword = optional_record(call, 0)?;
                let linked = game.linked_reference(subject(call)?, keyword);
                Ok(truth(fact(linked, "the linked reference")?.is_some()))
            }
            ConditionFunction::IsLinkedTo => {
                // Creation Kit wiki IsLinkedTo (12433) compares the two references for
                // equality. GetLinkedRef (25191) returns None when the link is absent.
                let expected = match reference(game, call) {
                    Err(EMPTY_ALIAS) => None,
                    other => Some(other?),
                };
                let keyword = optional_record(call, 1)?;
                let linked = game.linked_reference(subject(call)?, keyword);
                Ok(truth(fact(linked, "the linked reference")? == expected))
            }
            ConditionFunction::LocAliasIsLocation => {
                let expected = record(call, 1)?;
                Ok(truth(alias_location(game, call)? == Some(expected)))
            }
            ConditionFunction::LocAliasHasKeyword => {
                let keyword = record(call, 1)?;
                let Some(location) = alias_location(game, call)? else {
                    // No location has no keyword.
                    return Ok(truth(false));
                };
                yes_no(
                    game.is_location_of_kind(location, keyword),
                    "whether the location in the quest alias has the keyword",
                )
            }
            ConditionFunction::GetIsEditorLocation => {
                let location = record(call, 0)?;
                yes_no(
                    game.is_placed_in_location(subject(call)?, location),
                    "the location where the subject was placed",
                )
            }
            ConditionFunction::HasSameEditorLocAsRefAlias => {
                same_location(game, call, |reference| game.placed_location(reference))
            }
            ConditionFunction::GetDeadCount => fact(
                game.dead_count(record(call, 0)?),
                "how many of the actors are dead",
            )
            .map(|count| whole_number(u64::from(count))),
            ConditionFunction::GetGold => {
                let gold = fact(game.item_count(subject(call)?, GOLD), "the gold")?;
                Ok(whole_number(u64::from(gold.carried)))
            }
            ConditionFunction::IsChild => yes_no(
                game.is_child(subject(call)?),
                "whether the subject is a child",
            ),
            ConditionFunction::IsEssential => yes_no(
                game.is_essential(subject(call)?),
                "whether the subject is essential",
            ),
            ConditionFunction::GetIsGhost => yes_no(
                game.is_ghost(subject(call)?),
                "whether the subject is a ghost",
            ),
            ConditionFunction::IsInList => {
                let list = record(call, 0)?;
                if empty_run_on(call) {
                    expand(game, list)?;
                    return Ok(truth(false));
                }
                let base = fact(game.base_record(subject(call)?), "the base record")?;
                let list = expand(game, list)?;
                Ok(truth(list.contains(&base)))
            }
            ConditionFunction::HasFamilyRelationship | ConditionFunction::HasAssociationType => {
                let kind = if function == ConditionFunction::HasAssociationType {
                    Some(record(call, 1)?)
                } else {
                    None
                };
                let actor = subject(call)?;
                let answer = match reference(game, call) {
                    Ok(other) => game.has_association(actor, other, kind),
                    // Infer the optional actor semantics of the corresponding Actor methods.
                    Err(EMPTY_ALIAS) => game.has_any_association(actor, kind),
                    Err(reason) => return Err(reason),
                };
                yes_no(answer, "the relationship")
            }
        }
    }

    fn global(&self, global: FormId) -> Option<f32> {
        self.0.global_value(global)
    }

    fn run_on(&self, call: Call<'_>) -> Result<Option<FormId>, UnknownReason> {
        self.0.run_on(call)
    }
}

/// Name a fact that is not available.
fn fact<T>(answer: Option<T>, name: &'static str) -> Result<T, UnknownReason> {
    answer.ok_or(UnknownReason::Fact(name))
}

/// These lookups return an error for an unknown binding. Only a successful
/// lookup of an empty slot reaches dispatch without a subject.
fn empty_run_on(call: Call<'_>) -> bool {
    call.scope.subject.is_none()
        && matches!(
            call.item.run_on,
            RunOn::QuestAlias | RunOn::PackageData | RunOn::LinkedReference | RunOn::CombatTarget
        )
        && !call.item.flags.contains(Flags::SWAP_SUBJECT_TARGET)
}

/// The reference that the function is about.
fn subject(call: Call<'_>) -> Result<FormId, UnknownReason> {
    call.scope.subject.ok_or(UnknownReason::NoSubject)
}

/// The package that owns the condition. Only its own conditions can ask for its data.
fn package(call: Call<'_>) -> Result<FormId, UnknownReason> {
    fact(call.scope.package, "the package of the condition")
}

/// Parameter 0 or 1.
fn parameter(call: Call<'_>, slot: usize) -> &Parameter {
    &call.item.parameters[slot]
}

/// The record that a parameter names.
fn record(call: Call<'_>, slot: usize) -> Result<FormId, UnknownReason> {
    parameter(call, slot)
        .form
        .ok_or(UnknownReason::ParameterMissing(slot))
}

/// The parameter holds the letter of the axis.
fn axis(call: Call<'_>, slot: usize) -> Result<usize, UnknownReason> {
    match u8::try_from(number(call, slot)?) {
        Ok(b'X') => Ok(0),
        Ok(b'Y') => Ok(1),
        Ok(b'Z') => Ok(2),
        _ => Err(UnknownReason::Unsettled("which axis the parameter names")),
    }
}

/// The signed number in a parameter.
fn number(call: Call<'_>, slot: usize) -> Result<i32, UnknownReason> {
    parameter(call, slot)
        .raw
        .map(u32::cast_signed)
        .ok_or(UnknownReason::ParameterMissing(slot))
}

/// The records that a parameter stands for: itself, or the entries of a form list.
fn expand(game: &(impl GameState + ?Sized), record: FormId) -> Result<Vec<FormId>, UnknownReason> {
    fact(game.form_list(record), "the form list")
}

/// The record that a parameter names, or `None` for a parameter that was left empty.
fn optional_record(call: Call<'_>, slot: usize) -> Result<Option<FormId>, UnknownReason> {
    match number(call, slot)? {
        0 => Ok(None),
        _ => record(call, slot).map(Some),
    }
}

const EMPTY_LOCATION_ALIAS: UnknownReason =
    UnknownReason::Unsettled("what an empty location alias gives");

const EMPTY_ALIAS: UnknownReason =
    UnknownReason::Unsettled("what an empty alias in a parameter gives");

const EMPTY_PACKAGE_REFERENCE: UnknownReason =
    UnknownReason::Unsettled("what package data without a reference gives");

/// Whether the subject is still the actor that runs the package. A run-on or a swap puts someone else
/// in its place, except when `RunOn::Target` and `SWAP_SUBJECT_TARGET` cancel each other out.
fn subject_runs_package(item: &ConditionItem) -> bool {
    match item.run_on {
        RunOn::Subject => !item.flags.contains(Flags::SWAP_SUBJECT_TARGET),
        RunOn::Target => item.flags.contains(Flags::SWAP_SUBJECT_TARGET),
        RunOn::Reference
        | RunOn::CombatTarget
        | RunOn::LinkedReference
        | RunOn::QuestAlias
        | RunOn::PackageData
        | RunOn::EventData
        | RunOn::Unrecognized(_) => false,
    }
}

/// The reference that the first parameter names: directly, or by an alias of the quest.
fn reference(game: &(impl GameState + ?Sized), call: Call<'_>) -> Result<FormId, UnknownReason> {
    let flags = call.item.flags;
    if flags.contains(Flags::USE_ALIASES) {
        let alias = number(call, 0)?;
        let quest = call.scope.quest.ok_or(UnknownReason::NoQuest)?;
        return fact(
            game.alias_reference(quest, alias),
            "the reference in the quest alias",
        )?
        .ok_or(EMPTY_ALIAS);
    }
    if flags.contains(Flags::USE_PACKAGE_DATA) {
        let input = number(call, 0)?;
        package(call)?;
        let is_owner = subject_runs_package(call.item);
        let scope = Scope {
            subject: call.scope.subject.filter(|_| is_owner),
            ..call.scope
        };
        return fact(game.package_reference(scope, input), "the package data")?
            .ok_or(EMPTY_PACKAGE_REFERENCE);
    }
    let named = parameter(call, 0);
    if named.raw == Some(0) && named.form.is_none() {
        // The Creation Kit wiki tells this only for `GetRelativeAngle` (revision 11445).
        return Err(UnknownReason::Unsettled("what an empty reference gives"));
    }
    record(call, 0)
}

/// The location in the quest alias that the first parameter names. `None` when the alias is empty.
fn alias_location(
    game: &(impl GameState + ?Sized),
    call: Call<'_>,
) -> Result<Option<FormId>, UnknownReason> {
    let alias = number(call, 0)?;
    let quest = call.scope.quest.ok_or(UnknownReason::NoQuest)?;
    fact(
        game.alias_location(quest, alias),
        "the location in the quest alias",
    )
}

/// Whether a reference in this location is in the location of an empty alias. A location is not a
/// missing one, but it is open how two missing ones compare.
fn not_in_empty_alias(
    location: Option<Option<FormId>>,
    name: &'static str,
) -> Result<f32, UnknownReason> {
    match fact(location, name)? {
        Some(_) => Ok(truth(false)),
        None => Err(EMPTY_LOCATION_ALIAS),
    }
}

/// Whether a reference is a member of a faction.
fn is_member(
    game: &(impl GameState + ?Sized),
    reference: FormId,
    faction: FormId,
) -> Result<f32, UnknownReason> {
    if let Some(member) = game.observed_membership(reference, faction) {
        return Ok(truth(member));
    }
    match fact(game.faction_rank(reference, faction), "the faction rank")? {
        Some(rank) if rank < 0 => Err(UnknownReason::Unsettled(
            "whether a negative rank is membership",
        )),
        rank => Ok(truth(rank.is_some())),
    }
}

/// Creation Kit wiki, `HasSameEditorLocAsRef` (revision 11862) and `IsInSameCurrentLocAsRefAlias`
/// (12393): the locations are the same, or with a
/// keyword both are in the same location that has the keyword.
fn same_location(
    game: &(impl GameState + ?Sized),
    call: Call<'_>,
    location_of: impl Fn(FormId) -> Option<Option<FormId>>,
) -> Result<f32, UnknownReason> {
    let alias = number(call, 0)?;
    let keyword = optional_record(call, 1)?;
    let quest = call.scope.quest.ok_or(UnknownReason::NoQuest)?;
    let subject = subject(call)?;
    let filled = fact(
        game.alias_reference(quest, alias),
        "the reference in the quest alias",
    )?;
    compare_locations(game, subject, keyword, filled, location_of)
}

fn compare_locations(
    game: &(impl GameState + ?Sized),
    subject: FormId,
    keyword: Option<FormId>,
    filled: Option<FormId>,
    location_of: impl Fn(FormId) -> Option<Option<FormId>>,
) -> Result<f32, UnknownReason> {
    let place = |reference| {
        let name = "the location of a reference";
        let Some(location) = fact(location_of(reference), name)? else {
            return Ok(None);
        };
        match keyword {
            None => Ok(Some(location)),
            Some(keyword) => fact(game.enclosing_location(location, keyword), name),
        }
    };
    let own = place(subject)?;
    let other = filled.map_or(Ok(None), place)?;
    match (own, other) {
        (None, None) => Err(UnknownReason::Unsettled(
            "whether two missing locations are the same",
        )),
        (own, other) => Ok(truth(own == other)),
    }
}

/// The sex that the first parameter names.
fn sex(call: Call<'_>) -> Result<Sex, UnknownReason> {
    match number(call, 0)? {
        0 => Ok(Sex::Male),
        1 => Ok(Sex::Female),
        _ => Err(UnknownReason::Unsettled("which sex the parameter names")),
    }
}

/// Answer a yes or no question, or name the fact that is not available.
fn yes_no(answer: Option<bool>, name: &'static str) -> Result<f32, UnknownReason> {
    fact(answer, name).map(truth)
}

/// Condition functions answer yes with 1 and no with 0.
fn truth(yes: bool) -> f32 {
    f32::from(u8::from(yes))
}

/// The comparison is made on 32-bit floats, so a count above 2^24 is rounded.
#[expect(
    clippy::cast_precision_loss,
    reason = "the comparison value is a 32-bit float as well"
)]
fn whole_number(count: u64) -> f32 {
    count as f32
}
