<!-- Generated from architecture.toml by generate_tables.py. Do not edit by hand. -->

State: **proposed**. Nothing here is implemented. *p* marks an entry that no approved document fixes.

## Crate layers

| Layer | Crates | Bevy |
|---|---|---|
| L0 data and rules | `shared`, `retail-rules`, `config-core`, `grass-rules`, `script-api`, `scripting`, `condition-rules`, `save-format`, `save-importer`, `forms-rules`, `world-state-rules`, `sky-rules` *p*, `audio-rules` *p*, `physics-rules` *p*, `effects-rules` *p*, `doors-rules` *p*, `inventory-rules` *p*, `animation-rules` *p*, `actor-rules` *p*, `magic-rules` *p*, `ai-rules` *p*, `quests-rules` *p*, `ui-rules` *p* | No |
| L1 foundation | `diagnostics`, `save-core`, `host-api`, `forms`, `world-data`, `collision`, `render-core` *p*, `script-registry` *p*, `conditions` *p*, `test-support` | Yes |
| L2 systems | `world-state`, `materials` *p*, `audio`, `script-host`, `sky`, `streaming`, `effects` *p*, `physics`, `room-culling`, `grass`, `render`, `inventory` *p*, `animation` *p*, `actors`, `doors` *p*, `magic` *p*, `ai` *p*, `quests` *p*, `ui` *p* | Yes |
| L3 tools | `shots`, `capture`, `metrics`, `bug-report`, `console`, `save-orchestrator` | Yes |
| L4 app | `engine` | Yes |

## Crates

| Crate | Layer | Bevy-free | Status | Contents |
|---|---|---|---|---|
| `shared` | L0 | yes | existing | Converter-to-engine contracts, form identity types, decoded condition lists and the function table. |
| `retail-rules` | L0 | yes | existing | Pure retail rules. |
| `config-core` | L0 | yes | extract | Config sections, flag specs, INI values. |
| `grass-rules` | L0 | yes | extract | Pure grass placement rules. |
| `script-api` | L0 | yes | new | Value-only, WIT-shaped script host ports, tickets, event envelopes and their saved record types. |
| `scripting` | L0 | yes | new | Pure-Rust Papyrus VM, its scheduler and its saved record types. |
| `condition-rules` | L0 | yes | existing | Pure condition evaluation over a fact port. |
| `save-format` | L0 | yes | new | Save container, plugin table, on-disk form key encoding, system ids, hashing. |
| `save-importer` | L0 | yes | new | Imports retail saves one way, into L0 record types only. |
| `forms-rules` | L0 | yes | new | Saved record types of `forms`: created ids and directory, 32-bit view bindings, base-form overlays. |
| `world-state-rules` | L0 | yes | new | Saved record types of `world-state`. |
| `sky-rules` *p* | L0 | yes | new | Pure sky rules and saved record types. |
| `audio-rules` *p* | L0 | yes | new | Saved record types of `audio`. |
| `physics-rules` *p* | L0 | yes | new | Saved record types of `physics` (player control flags, camera, projectiles and hazards). |
| `effects-rules` *p* | L0 | yes | new | Saved record types of temporary effects. |
| `doors-rules` *p* | L0 | yes | new | Saved record types of `doors` (fast travel). |
| `inventory-rules` *p* | L0 | yes | new | Pure inventory rules and saved record types. |
| `animation-rules` *p* | L0 | yes | new | Saved record types of `animation`. |
| `actor-rules` *p* | L0 | yes | new | Actor value formulas and saved record types of `actors`. |
| `magic-rules` *p* | L0 | yes | new | Pure magic rules and saved record types. |
| `ai-rules` *p* | L0 | yes | new | Pure AI rules and saved record types. |
| `quests-rules` *p* | L0 | yes | new | Pure quest rules and saved record types. |
| `ui-rules` *p* | L0 | yes | new | Saved record types of `ui`. |
| `diagnostics` | L1 | no | extract | Profiler counters only. |
| `save-core` | L1 | no | new | SaveContributor, registry, load contexts, save requests and save-allowed holds. |
| `host-api` | L1 | no | extract | Console and settings registries. |
| `forms` | L1 | no | new | Record store, shared record aspects, reference index, created-form allocator, 32-bit view pool, base-form overlays and globals. |
| `world-data` | L1 | no | extract | Cells, worldspaces, reference tables, database, caches, catalogs. |
| `collision` | L1 | no | extract | Collider construction, no ECS systems. |
| `render-core` *p* | L1 | no | extract | Shared render registration and types. |
| `script-registry` *p* | L1 | no | new | Native registry, script event inbox, completion inbox, subscriptions, script sets. |
| `conditions` *p* | L1 | no | new | Fact provider port, registry, evaluation entry points, unknown report. |
| `test-support` | L1 | no | extract | Shared test app and builders. Dev-dependency only. |
| `world-state` | L2 | no | new | Persistent reference state, game clock, locations, encounter zones, pause holds. |
| `materials` *p* | L2 | no | extract | Surface, water and light types. |
| `audio` | L2 | no | new | Sound and music. |
| `script-host` | L2 | no | new | Runs the VM, script clocks and timers, engine-level natives, VM save state. |
| `sky` | L2 | no | extract | Climate, weather, ambient, sun, fog values, image space modifiers, sky objects. |
| `streaming` | L2 | no | extract | Cell residency, spawn and retire, level of detail, terrain. |
| `effects` *p* | L2 | no | new | Temporary effects: effect shaders, visual effects, impact effects and decals. `render` draws them. |
| `physics` | L2 | no | extract | Physics world, character controller, player control flags, camera control, projectiles and hazards. |
| `room-culling` | L2 | no | extract | Interior room and portal visibility. |
| `grass` | L2 | no | extract | Grass providers, placement and drawing. |
| `render` | L2 | no | extract | Frame, HDR, shadows, fog pass, composite. |
| `inventory` *p* | L2 | no | new | Item containers and inventory changes. |
| `animation` *p* | L2 | no | new | Animation graphs and animation events. |
| `actors` | L2 | no | extract | Actor core, life state, actor values, factions, equipment, process tier. |
| `doors` *p* | L2 | no | extract | Door activation, crossing and fast travel. |
| `magic` *p* | L2 | no | new | Spells, active effects, perks, created magic items. |
| `ai` *p* | L2 | no | new | Packages, combat, detection, crime. |
| `quests` *p* | L2 | no | new | Quests, aliases, scenes, dialogue, story manager. |
| `ui` *p* | L2 | no | new | Menus and HUD. |
| `shots` | L3 | no | extract | Shot capture runs and the settle counts that other capture tools read. |
| `capture` | L3 | no | extract | Frame capture and its natives. |
| `metrics` | L3 | no | extract | Reports from per-system counters. |
| `bug-report` | L3 | no | extract | Bug report bundle. |
| `console` | L3 | no | extract | Developer console. |
| `save-orchestrator` | L3 | no | new | Save and load I/O. Names no L2 crate. |
| `engine` | L4 | no | existing | Binary, app wiring, command line. |

## L2 direction table

A crate may name only the `api` of the L2 crates in its row. Every row may also name the L0 and L1 crates that its duties need.

| L2 crate | May name |
|---|---|
| `world-state` | no other L2 crate |
| `materials` | no other L2 crate |
| `audio` | `world-state` |
| `script-host` | `world-state` |
| `sky` | `world-state`, `materials`, `audio` |
| `streaming` | `world-state`, `materials`, `audio`, `sky` |
| `effects` | `world-state`, `streaming` |
| `physics` | `world-state`, `streaming`, `effects` |
| `room-culling` | `streaming` |
| `grass` | `world-state`, `materials`, `sky`, `streaming` |
| `render` | `world-state`, `materials`, `sky`, `streaming`, `room-culling`, `effects` |
| `inventory` | `world-state`, `streaming` |
| `animation` | `world-state`, `audio`, `streaming` |
| `actors` | `world-state`, `materials`, `audio`, `sky`, `streaming`, `physics`, `effects`, `inventory`, `animation` |
| `doors` | `world-state`, `audio`, `sky`, `streaming`, `physics`, `actors` |
| `magic` | `world-state`, `materials`, `audio`, `sky`, `streaming`, `physics`, `effects`, `inventory`, `animation`, `actors` |
| `ai` | `world-state`, `streaming`, `physics`, `inventory`, `actors`, `doors`, `magic` |
| `quests` | `world-state`, `audio`, `streaming`, `inventory`, `actors`, `doors`, `magic`, `ai` |
| `ui` | every other L2 crate except `script-host` |

## State ownership

Each item has one writing system and one state class. Others read it or send a request.

| Writer | Persistent | Derived | Transient |
|---|---|---|---|
| `conditions` | - | `FactProviderRegistry` | `UnknownFactReport`, `ConditionRandomSource` *p* |
| `diagnostics` | - | - | `ProfilerCounters` |
| `forms` | `CreatedFormAllocator`, `CreatedFormDirectory`, `ViewPoolBindings`, `BaseFormOverlays` | `RecordStore`, `ReferenceIndex` | - |
| `host-api` | - | `ConsoleRegistry`, `SettingsRegistry` | `SettingOverrideRequests` *p* |
| `save-core` | - | `SaveRegistry` | `SaveRequestQueue`, `SaveAllowedHolds` |
| `script-registry` | `ScriptEventInbox`, `ScriptCompletionInbox`, `QueuedHostCalls`, `ScriptSubscriptions`, `ScriptTicketCounter`, `ScheduleRunCounter`, `ExtensionScriptData` *p* | `NativeRegistry` | - |
| `world-data` | - | `CellDataCaches` | - |
| `actors` | `ActorRuntimeState`, `ActorValues`, `LeveledActorRolls`, `FactionState` *p* | `ActorLightLevel` *p*, `ActorVisuals` | - |
| `ai` | `PackageRuntimeState` *p*, `CombatState` *p*, `DetectionState` *p*, `CrimeState` *p* | - | - |
| `animation` | `AnimatedObjectAttachments` *p* | - | `AnimationGraphState` *p* |
| `audio` | `AudioPersistentState` *p* | - | `AudioPlayback` |
| `doors` | `FastTravelState` *p* | - | `DoorTransition` *p* |
| `effects` | `TemporaryEffects` *p* | - | - |
| `grass` | - | `GrassInstances` | `GrassProviders` |
| `inventory` | `InventoryChanges` | - | - |
| `magic` | `ActiveEffects`, `KnownSpellsAndPerks` *p*, `CreatedMagicDefinitions`, `IngredientKnowledge` *p* | - | - |
| `materials` | - | `MaterialCaches` | - |
| `physics` | `ProjectilesAndHazards` *p*, `CameraState` *p*, `PlayerControlFlags` *p* | `PhysicsWorld`, `CharacterControllerState` *p* | `PhysicsCounters` |
| `quests` | `QuestState`, `AliasMembership`, `SceneState`, `DialogueState` *p*, `StoryManagerQueue`, `MiscStats` *p* | - | - |
| `render` | - | `FrameResources` | `ExposureAdaptation` *p* |
| `room-culling` | - | `RoomVisibility` | - |
| `script-host` | `ScriptVmState`, `ScriptTimers` *p* | `LoadedScriptPrograms` | `ScriptFrameBudget` |
| `sky` | `WeatherState`, `ImageSpaceModifierList` | `SkyEnvironment`, `SkyCurrentSpace` | - |
| `streaming` | - | `ResidencyState`, `ActiveSpace`, `RenderOrigin`, `CommittedSurface` | `CoverageRequests`, `LoadingHolds`, `StreamingCounters` |
| `ui` | `InterfaceState` *p* | - | `MenuStack` |
| `world-state` | `ReferenceChangeLog`, `GameClock`, `LocationState`, `EncounterZoneState`, `CellResetState` *p*, `VisitedWorldspaces` *p* | `PublishedReferenceState` *p* | `PauseHolds` |
| `bug-report` | - | - | `BugReportState` |
| `capture` | - | - | `CaptureState` |
| `console` | - | - | `ConsoleSession` |
| `metrics` | - | - | `MetricsReport` |
| `save-orchestrator` | - | `CleanChunkCache` | `SaveFence` |
| `shots` | - | - | `ShotRunState` |

Kept verbatim by the save orchestrator: `SavePluginTable`, `UnclaimedSections`, `ModifiedOrDamagedFlag`.

Persistent state with no owner yet: none.

## Save contributors

Load order follows `Loads after`. It is separate from the crate direction.

| Crate | System id | Record types (L0) | Loads after | Saves |
|---|---|---|---|---|
| `forms` | `mudcrab.forms` | `forms-rules` | - | `CreatedFormAllocator`, `CreatedFormDirectory`, `ViewPoolBindings`, `BaseFormOverlays` |
| `world-state` | `mudcrab.world-state` | `world-state-rules` | `forms` | `ReferenceChangeLog`, `GameClock`, `LocationState`, `EncounterZoneState`, `CellResetState`, `VisitedWorldspaces` |
| `script-registry` *p* | `mudcrab.script-registry` | `script-api` | `forms` | `ScriptEventInbox`, `ScriptCompletionInbox`, `QueuedHostCalls`, `ScriptSubscriptions`, `ScriptTicketCounter`, `ScheduleRunCounter`, `ExtensionScriptData` |
| `script-host` | `mudcrab.script-host` | `scripting` | `world-state`, `actors`, `quests`, `magic`, `script-registry` | `ScriptVmState`, `ScriptTimers` |
| `sky` | `mudcrab.sky` | `sky-rules` | `world-state` | `WeatherState`, `ImageSpaceModifierList` |
| `audio` | `mudcrab.audio` | `audio-rules` | `world-state` | `AudioPersistentState` |
| `physics` *p* | `mudcrab.physics` | `physics-rules` | `forms`, `world-state` | `PlayerControlFlags`, `CameraState`, `ProjectilesAndHazards` |
| `effects` *p* | `mudcrab.effects` | `effects-rules` | `world-state` | `TemporaryEffects` |
| `doors` *p* | `mudcrab.doors` | `doors-rules` | `world-state` | `FastTravelState` |
| `inventory` | `mudcrab.inventory` | `inventory-rules` | `forms`, `world-state` | `InventoryChanges` |
| `animation` *p* | `mudcrab.animation` | `animation-rules` | `world-state` | `AnimatedObjectAttachments` |
| `actors` | `mudcrab.actors` | `actor-rules` | `world-state`, `inventory` | `ActorRuntimeState`, `ActorValues`, `LeveledActorRolls`, `FactionState` |
| `magic` | `mudcrab.magic` | `magic-rules` | `actors` | `ActiveEffects`, `KnownSpellsAndPerks`, `CreatedMagicDefinitions`, `IngredientKnowledge` |
| `ai` | `mudcrab.ai` | `ai-rules` | `actors`, `magic` | `PackageRuntimeState`, `CombatState`, `DetectionState`, `CrimeState` |
| `quests` | `mudcrab.quests` | `quests-rules` | `actors`, `inventory`, `magic`, `ai` | `QuestState`, `AliasMembership`, `SceneState`, `DialogueState`, `StoryManagerQueue`, `MiscStats` |
| `ui` *p* | `mudcrab.ui` | `ui-rules` | `quests` | `InterfaceState` |

## Papyrus native ownership

686 natives in 44 classes. Counts only: the names come from a converted pack and are not committed. An owner choice stays open until the system exists.

| Owner | Natives |
|---|---|
| `actors` | 167 |
| `world-state` | 74 |
| `script-host` | 73 |
| `ai` | 72 |
| `quests` | 63 |
| `magic` | 46 |
| `physics` | 31 |
| `animation` | 28 |
| `inventory` | 25 |
| `ui` | 25 |
| `sky` | 22 |
| `forms` | 19 |
| `audio` | 12 |
| `streaming` | 12 |
| `effects` | 7 |
| `render` | 4 |
| `doors` | 3 |
| `unassigned` | 2 |
| `capture` | 1 |

## Event families and raisers

One raiser per family. A central source is a source of the retail event source holder. Their names are not committed. A script source is one that the retail script VM receives. Other families are listed by name; `(script)` marks a script source.

| Raiser | Central sources | Of them script sources | Other families |
|---|---|---|---|
| `actors` | 11 | 11 | - |
| `ai` | 2 | 2 | `LineOfSightResults` (script) |
| `animation` | 0 | 0 | `AnimationGraphEvent` |
| `doors` | 1 | 1 | - |
| `forms` | 1 | 1 | - |
| `inventory` | 4 | 4 | - |
| `magic` | 5 | 5 | - |
| `physics` | 6 | 6 | - |
| `quests` | 10 | 7 | `StoryEvents` |
| `save-orchestrator` | 1 | 1 | `SaveDurable`, `SaveLoaded` |
| `script-host` | 1 | 1 | `ScriptUpdateTimers` (script) |
| `streaming` | 5 | 4 | `CellCommitted`, `CellRetired`, `ModelReady`, `OriginShifted`, `PlayerCellAndPositionEvents` (script) |
| `ui` | 0 | 0 | `MenuOpenCloseAndModeChange` (script) |
| `world-state` | 7 | 5 | - |

## Condition function ownership

402 decoded functions. All owner choices stay open.

| Owner | Group | Count | Functions |
|---|---|---|---|
| `forms` | forms | 13 | `DoesNotExist`, `Exists`, `GetDefaultOpen`, `GetGlobalValue`, `GetIsID`, `GetIsObjectType`, `GetIsReference`, `HasKeyword`, `HasRefType`, `IsActor`, `IsCarryable`, `IsInList`, `IsWaterObject` |
| `conditions` | evaluator | 1 | `GetRandomPercent` |
| `conditions` | perk entry payload | 9 | `EPAlchemyEffectHasKeyword`, `EPAlchemyGetMakingPoison`, `EPMagic_IsAdvanceSkill`, `EPMagic_SpellHasKeyword`, `EPMagic_SpellHasSkill`, `EPModSkillUsage_AdvanceObjectHasKeyword`, `EPModSkillUsage_IsAdvanceAction`, `EPTemperingItemHasKeyword`, `EPTemperingItemIsEnchanted` |
| `world-state` | reference state | 27 | `GetAngle`, `GetDestroyed`, `GetDestructionStage`, `GetDisabled`, `GetDistance`, `GetHeadingAngle`, `GetInCell`, `GetInCellParam`, `GetInSameCell`, `GetInWorldspace`, `GetLocked`, `GetLockIsBroken`, `GetLockLevel`, `GetMapMarkerVisible`, `GetOpenState`, `GetPos`, `GetRelativeAngle`, `GetStartingAngle`, `GetStartingPos`, `GetWithinDistance`, `HasLinkedRef`, `IsCellOwner`, `IsCloserToAThanB`, `IsInInterior`, `IsLinkedTo`, `IsPlayerInRegion`, `IsUnlockedDoor` |
| `world-state` | locations | 19 | `GetInCurrentLoc`, `GetInCurrentLocAlias`, `GetInCurrentLocFormList`, `GetInZone`, `GetIsEditorLocAlias`, `GetIsEditorLocation`, `GetKeywordDataForAlias`, `GetKeywordDataForCurrentLocation`, `GetKeywordDataForLocation`, `GetLocationAliasCleared`, `GetLocationCleared`, `HasSameEditorLocAsRef`, `HasSameEditorLocAsRefAlias`, `IsInSameCurrentLocAsRef`, `IsInSameCurrentLocAsRefAlias`, `LocAliasHasKeyword`, `LocAliasIsLocation`, `LocationHasKeyword`, `LocationHasRefType` |
| `world-state` | calendar | 5 | `GetCurrentTime`, `GetDayOfWeek`, `GetRealHoursPassed`, `GetSecondsPassed`, `IsTimePassing` |
| `streaming` | residency | 3 | `HasLoaded3D`, `IsLocAliasLoaded`, `IsLocationLoaded` |
| `sky` | sky | 7 | `GetCurrentWeatherPercent`, `GetIsCurrentWeather`, `GetWindSpeed`, `IsCloudy`, `IsPleasant`, `IsRaining`, `IsSnowing` |
| `physics` | physics and player controls | 4 | `GetPlayerControlsDisabled`, `GetVelocity`, `IsPC1stPerson`, `IsPlayerGrabbedRef` |
| `animation` | animation | 7 | `GetAnimAction`, `GetGraphVariableFloat`, `GetGraphVariableInt`, `GetIdleDoneOnce`, `GetPairedAnimation`, `IsIdlePlaying`, `IsLastIdlePlayed` |
| `actors` *p* | light level | 1 | `GetLightLevel` |
| `inventory` | inventory | 14 | `GetClothingValue`, `GetEquipped`, `GetGold`, `GetHasNote`, `GetInContainer`, `GetItemCount`, `GetItemHealthPercent`, `GetKeywordItemCount`, `GetWeaponAnimType`, `HasTwoHandedWeaponEquipped`, `IsWeaponInList`, `IsWeaponSkillType`, `WornApparelHasKeywordCount`, `WornHasKeyword` |
| `actors` | actors | 110 | `CanFlyHere`, `GetActivatorHeight`, `GetActorWarmth`, `GetAttackState`, `GetCauseofDeath`, `GetConcussed`, `GetDead`, `GetDeadCount`, `GetDisease`, `GetFlyingState`, `GetHealthPercentage`, `GetHitLocation`, `GetIsAlignment`, `GetIsClass`, `GetIsCrashLandRequest`, `GetIsCreature`, `GetIsCreatureType`, `GetIsFlying`, `GetIsGhost`, `GetIsHastyLandRequest`, `GetIsInjured`, `GetIsPlayableRace`, `GetIsRace`, `GetIsSex`, `GetIsUsedItem`, `GetIsUsedItemEquipType`, `GetIsUsedItemType`, `GetIsVoiceType`, `GetKillingBlowLimb`, `GetKnockedState`, `GetKnockedStateEnum`, `GetLastBumpDirection`, `GetLastHitCritical`, `GetLastPlayerAction`, `GetLevel`, `GetMovementDirection`, `GetMovementSpeed`, `GetNoBleedoutRecovery`, `GetPCIsClass`, `GetPCIsRace`, `GetPCIsSex`, `GetPlayerAction`, `GetRestrained`, `GetScale`, `GetSitting`, `GetSleeping`, `GetStaminaPercentage`, `GetTargetHeight`, `GetTimeDead`, `GetUnconscious`, `GetWalkSpeed`, `GetXPForNextLevel`, `IsActorUsingATorch`, `IsAllowedToFly`, `IsAttacking`, `IsAttackType`, `IsBeingRidden`, `IsBleedingOut`, `IsBlocking`, `IsChild`, `IsCommandedActor`, `IsCurrentFurnitureObj`, `IsCurrentFurnitureRef`, `IsEnteringInteractionQuick`, `IsEssential`, `IsExitingInstant`, `IsExitingInteractionQuick`, `IsFacingUp`, `IsFlyingMountFastTravelling`, `IsFlyingMountPatrolQueud`, `IsFurnitureAnimType`, `IsFurnitureEntryType`, `IsGuard`, `IsInCriticalStage`, `IsInDangerousWater`, `IsInFurnitureState`, `IsKiller`, `IsKillerObject`, `IsLeftUp`, `IsLimbGone`, `IsMoving`, `IsOnFlyingMount`, `IsOverEncumbered`, `IsPCSleeping`, `IsPlayerActionActive`, `IsPlayerMovingIntoNewSpace`, `IsPlayersLastRiddenMount`, `IsPoison`, `IsPowerAttacking`, `IsProtected`, `IsRecoiling`, `IsRidingMount`, `IsRotating`, `IsRunning`, `IsShieldOut`, `IsSmallBump`, `IsSneaking`, `IsSprinting`, `IsStaggered`, `IsSwimming`, `IsTorchOut`, `IsTurning`, `IsUndead`, `IsUnique`, `IsWeaponMagicOut`, `IsWeaponOut`, `SameRace`, `SameRaceAsPC`, `SameSex`, `SameSexAsPC` |
| `actors` | ownership | 2 | `IsInMyOwnedCell`, `IsOwner` |
| `actors` | actor values | 4 | `GetActorValue`, `GetActorValuePercent`, `GetBaseActorValue`, `GetPermanentActorValue` |
| `actors` | factions and relationships | 22 | `GetFactionCombatReaction`, `GetFactionRank`, `GetFactionRankDifference`, `GetFactionRelation`, `GetHighestRelationshipRank`, `GetInFaction`, `GetInSharedCrimeFaction`, `GetIsCrimeFaction`, `GetLowestRelationshipRank`, `GetPCExpelled`, `GetPCInFaction`, `GetPlayerTeammate`, `GetPlayerTeammateCount`, `GetRelationshipRank`, `HasAssociationType`, `HasAssociationTypeAny`, `HasFamilyRelationship`, `HasFamilyRelationshipAny`, `HasParentRelationship`, `IsInFriendStateWithPlayer`, `SameFaction`, `SameFactionAsPC` |
| `actors` | location population | 5 | `GetActorsInHigh`, `GetLocAliasRefTypeAliveCount`, `GetLocAliasRefTypeDeadCount`, `GetRefTypeAliveCount`, `GetRefTypeDeadCount` |
| `magic` | magic and perks | 23 | `EffectWasDualCast`, `GetCurrentCastingType`, `GetCurrentDeliveryType`, `GetCurrentShoutVariation`, `GetEquippedItemType`, `GetEquippedShout`, `GetReplacedItemType`, `GetSpellUsageNum`, `HasBoundWeaponEquipped`, `HasEquippedSpell`, `HasMagicEffect`, `HasMagicEffectKeyword`, `HasPerk`, `HasShout`, `HasSpell`, `IsCasting`, `IsCurrentSpell`, `IsDualCasting`, `IsSpellTarget`, `IsWardState`, `PlayerKnows`, `SpellHasCastingPerk`, `SpellHasKeyword` |
| `ai` | ai: packages, combat, detection | 45 | `GetActorAggroRadiusViolated`, `GetAlarmed`, `GetAllowWorldInteractions`, `GetAttacked`, `GetCombatGroupMemberCount`, `GetCombatState`, `GetCombatTargetHasKeyword`, `GetCurrentAIPackage`, `GetCurrentAIProcedure`, `GetDetected`, `GetFriendHit`, `GetGroupMemberCount`, `GetGroupTargetCount`, `GetIgnoreFriendlyHits`, `GetIsAlerted`, `GetIsCurrentPackage`, `GetLineOfSight`, `GetNoRumors`, `GetNumericPackageData`, `GetOffersServicesNow`, `GetPathingCurrentSpeed`, `GetPathingCurrentSpeedAngle`, `GetPathingTargetAngleOffset`, `GetPathingTargetOffset`, `GetPathingTargetSpeed`, `GetPathingTargetSpeedAngle`, `GetShouldAttack`, `GetShouldHelp`, `GetThreatRatio`, `GetWantBlocking`, `GetWithinPackageLocation`, `IsCombatTarget`, `IsContinuingPackagePCNear`, `IsFleeing`, `IsHostileToActor`, `IsIgnoringCombat`, `IsInCombat`, `IsInFavorState`, `IsIntimidatedbyPlayer`, `IsLastHostileActor`, `IsNullPackageData`, `IsPathing`, `IsWaiting`, `IsWarningAbout`, `ShouldAttackKill` |
| `ai` *p* | crime | 23 | `CanPayCrimeGold`, `GetActorCrimePlayerEnemy`, `GetAmountSoldStolen`, `GetArrestedState`, `GetArrestingActor`, `GetCrime`, `GetCrimeGold`, `GetCrimeGoldNonviolent`, `GetCrimeGoldViolent`, `GetDaysInJail`, `GetIgnoreCrime`, `GetInfamy`, `GetInfamyNonViolent`, `GetInfamyViolent`, `GetPCEnemyofFaction`, `GetPCFactionAttack`, `GetPCFactionMurder`, `GetStolenItemValue`, `GetStolenItemValueNoCrime`, `GetTrespassWarningLevel`, `IsHorseStolen`, `IsPCAMurderer`, `IsTrespassing` |
| `quests` | quests, scenes, dialogue | 22 | `GetBribeSuccess`, `GetDialogueEmotion`, `GetDialogueEmotionValue`, `GetEventData`, `GetIntimidateSuccess`, `GetIsAliasRef`, `GetPCMiscStat`, `GetQuestCompleted`, `GetQuestRunning`, `GetStage`, `GetStageDone`, `GetTalkedToPC`, `GetTalkedToPCParam`, `IsBribedbyPlayer`, `IsGreetingPlayer`, `IsInDialogueWithPlayer`, `IsInScene`, `IsSceneActionComplete`, `IsScenePackageRunning`, `IsScenePlaying`, `IsTalking`, `IsTalkingActivatorActor` |
| `ui` | ui | 1 | `MenuMode` |
| `script-host` | script variables | 4 | `GetQuestVariable`, `GetScriptVariable`, `GetVMQuestVariable`, `GetVMScriptVariable` |
| unassigned | no owner yet | 31 | `CanHaveFlames`, `ClearInvalidRegistrations`, `GetCannibal`, `GetClassDefaultMatch`, `GetIsClassDefault`, `GetPersuasionNumber`, `GetPlantedExplosive`, `GetSKSERelease`, `GetSKSEVersion`, `GetSKSEVersionBeta`, `GetSKSEVersionMinor`, `GetTotalPersuasionNumber`, `GetVATSBackAreaFree`, `GetVATSBackTargetVisible`, `GetVATSFrontAreaFree`, `GetVATSFrontTargetVisible`, `GetVATSLeftAreaFree`, `GetVATSLeftTargetVisible`, `GetVATSMode`, `GetVATSRightAreaFree`, `GetVATSRightTargetVisible`, `GetVATSValue`, `GetVampireFeed`, `GetVatsTargetHeight`, `HasBeenEaten`, `HasFlames`, `IsActorAVictim`, `IsGoreDisabled`, `IsPS3`, `IsWin32`, `IsXBox` |

## Ports and providers

| Point | Defined in | Kind | Implemented by |
|---|---|---|---|
| `SaveContributor` | `save-core` | port | every save contributor |
| `NativeRegistry` | `script-registry` | port | every native registrar |
| `GlobalValueSource` | `conditions` | port | `forms` |
| `FactProvider` | `conditions` | port | every condition registrar |
| `ScriptHostPort` | `script-api` | port | `script-host` |
| `ScriptFormReadPort` | `script-api` | port | `script-host` |
| `ScriptEventRelay` | `script-registry` | port | `quests`, `magic` |
| `RunOnCombatTarget` | `conditions` | port | `ai` |
| `RunOnLinkedReference` | `conditions` | port | `world-state` |
| `RunOnQuestAlias` | `conditions` | port | `quests` |
| `RunOnPackageData` | `conditions` | port | `ai` |
| `RunOnEventData` | `conditions` | port | `quests` |
| `ConsoleAndSettings` | `host-api` | port | `streaming`, `physics`, `grass`, `render`, `room-culling`, `sky`, `effects` |
| `GrassProvider` | `grass` | feature provider, default `Skyrim` | `grass` |
