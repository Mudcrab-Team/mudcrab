# Mod integration registry

The current fork adds no third-party mod code or assets. Treat feature references as independent design inputs unless an entry identifies existing integration or an optional legacy import. Verify the exact release, author, license, source tree and transitive dependencies before copying anything. Source availability alone grants no asset permissions.

The classifications are **Engine** for a native engine implementation, **Gameplay** for native gameplay, **Package** for original official content, **Import** for optional legacy import, **Direct** for permitted integration, and **Reference** for independent implementation inspired by a feature.

## Engine and tooling

| Reference and author/source | Feature and existing dependency | License and source | Approach and status |
| --- | --- | --- | --- |
| [SKSE](https://skse.silverlock.org/) · SKSE team | Native hooks and Papyrus extensions for Bethesda executables | [Source](https://github.com/ianpatt/skse64). Terms review pending. | Engine. Versioned native and scripting APIs. Planned. |
| [CommonLibSSE NG](https://github.com/CharmedBaryon/CommonLibSSE-NG) · Ryan McKenzie, CharmedBaryon and contributors | C++ bindings and relocations for SKSE runtimes | Source, MIT at linked project. Other forks use different terms. | Reference. Design a Rust/FFI SDK against engine-owned types. Planned. |
| [Address Library](https://www.nexusmods.com/skyrimspecialedition/mods/32444) · meh321 | Address tables for SKSE plugins | Distribution terms pending. | Engine. Provide stable interfaces that resolve capabilities and named records. Planned. |
| [SSE Engine Fixes](https://github.com/aers/EngineFixesSkyrim64) · aers and contributors | Engine fixes, SKSE and Address Library | Source available. Verify exact file and release terms before reuse. | Reference. Test relevant defects against this runtime. Planned. |
| [powerofthree's Tweaks](https://github.com/powerof3/po3-Tweaks) · powerofthree | Engine and scripting fixes, SKSE and Address Library | Source available. Verify exact file terms. | Reference. Adopt useful behavior through native APIs. Planned. |
| [SPID](https://github.com/powerof3/Spell-Perk-Item-Distributor) · powerofthree | Filtered item, spell and perk distribution, SKSE | Source, MIT. Separate configuration permissions. | Engine. Native rules and an optional config reader. Planned. |
| [KID](https://www.nexusmods.com/skyrimspecialedition/mods/55728) · powerofthree | Keyword distribution, SKSE | Source and release terms pending review. | Engine. Layer tags through package rules. Planned. |
| [Base Object Swapper](https://www.nexusmods.com/skyrimspecialedition/mods/60805) · powerofthree | Conditional base replacements, SKSE | Separate review for source and config terms. | Engine. Resolve replacements through stable record keys. Planned. |
| [SkyPatcher](https://www.nexusmods.com/skyrimspecialedition/mods/106659) · Zzyxzz | Declarative record edits, SKSE | Source and release terms pending review. | Engine. Typed field patches and conflict reporting. Planned. |
| [Open Animation Replacer](https://www.nexusmods.com/skyrimspecialedition/mods/92109) · Ershin | Condition-driven animation selection, SKSE | [Source](https://github.com/ersh1/OpenAnimationReplacer). Verify config and animation terms separately. | Engine. Native animation selection and optional compatible condition import. Planned. |
| [Pandora](https://github.com/Monitor221hz/Pandora-Behaviour-Engine-Plus) · Monitor221hz and contributors | Behavior, character and skeleton project patching | Source available. Verify terms and graph inputs. | Reference. Validate native graph inputs and compose registered behaviors. Planned. |
| [Nemesis](https://github.com/ShikyoKira/Project-New-Reign---Nemesis-Main) · ShikyoKira and contributors | Behavior patching | Source available. Verify terms and graph inputs. | Reference. Prefer data-driven native animation behavior. Planned. |
| [DynDOLOD](https://dyndolod.info/) · sheson and contributors | Terrain/object/tree LOD and dynamic references, tool and runtime dependencies vary | Terms and source review pending. | Reference. Extend existing LOD generation and acceptance tests. Partial upstream LOD. |
| [Community Shaders](https://github.com/community-shaders/skyrim-community-shaders) · contributors | Terrain, actor and material effects, SKSE/Direct3D in upstream | Source, GPL-3.0 with exceptions. Mudcrab's derived files preserve per-file terms. | Direct for the existing [documented port](../../THIRD_PARTY.md). Further features require review and fallback tests. |
| [MCM](https://www.nexusmods.com/skyrimspecialedition/mods/12604) · SkyUI team | Mod configuration and UI controls, SkyUI and SKSE | Review code, scripts and UI art separately. | Engine. Build native schema-driven settings. Planned. |
| [MCM Helper](https://github.com/Exit-9B/MCM-Helper) · Exit-9B | Declarative configuration, settings and keybinds, SKSE/SkyUI | Source, MIT. Mod-supplied configurations have separate terms. | Engine. Candidate input format and native settings UI. Planned. |
| [LOOT](https://github.com/loot/loot) · LOOT team | Dependency ordering, metadata and diagnostics | Source available. Review executable and masterlist terms separately. | Reference. Native dependency resolver and optional legacy order input. Planned. |
| [xEdit](https://github.com/TES5Edit/TES5Edit) · ElminsterAU and contributors | Bethesda record editing and comparison | Source available. Review each reused definition or artifact. | Reference. Use as a legacy comparison tool and expose a separate typed editor. Planned. |
| [Mod Organizer 2](https://github.com/ModOrganizer2/modorganizer) · MO2 team | Virtual file/profile management | Source available. Integration is by profile input. | Import. Partial upstream MO2 handling. |
| [Vortex](https://github.com/Nexus-Mods/Vortex) · Nexus Mods | Deployment and mod profiles | Source available. Review profile/version compatibility. | Import. Planned. |

## Gameplay design references

Each row below has status **research queue**, with no redistribution approval. Author or release details, exact dependencies, source availability and licenses are pending for entries without verified release metadata. Source links identify a starting release page, not a permission grant. Test native systems with original data. If an entry has an engine-bound dependency, qualify its data and any independent gameplay behavior separately.

| Reference | Feature to study | Approach |
| --- | --- | --- |
| [Precision](https://www.nexusmods.com/skyrimspecialedition/mods/72347) | Weapon sweep collision and interaction geometry | Engine |
| [True Directional Movement](https://www.nexusmods.com/skyrimspecialedition/mods/51614) · Ershin | Directional locomotion and target lock | Engine |
| [SmoothCam](https://github.com/mwilsnd/SkyrimSE-SmoothCam) · mwilsnd | Camera following, framing and collision | Engine |
| [Improved Camera](https://github.com/ArranzCNL/ImprovedCameraSE) · ArranzCNL and contributors | First-person body and camera behavior | Engine |
| [Valhalla Combat](https://www.nexusmods.com/skyrimspecialedition/mods/64741) | Stamina and timed defensive actions | Gameplay |
| [Wildcat](https://www.nexusmods.com/skyrimspecialedition/mods/1368) | Combat consequences and tactics | Gameplay |
| [SkyClimb](https://www.nexusmods.com/skyrimspecialedition/mods/97253) | Context-sensitive climbing and traversal | Engine |
| [Ordinator](https://www.nexusmods.com/skyrimspecialedition/mods/1137) | Skill depth and build diversity | Gameplay |
| [Imperious](https://www.nexusmods.com/skyrimspecialedition/mods/1315) | Ancestry traits | Gameplay |
| [Andromeda](https://www.nexusmods.com/skyrimspecialedition/mods/14910) | Standing-stone abilities | Gameplay |
| [Wintersun](https://www.nexusmods.com/skyrimspecialedition/mods/22506) | Religions and devotion | Gameplay |
| [RaceMenu](https://www.nexusmods.com/skyrimspecialedition/mods/19080) | Character editing and morph controls | Engine |
| [Alternate Start](https://www.nexusmods.com/skyrimspecialedition/mods/272) · Arthmoor | Starts outside the primary story | Reference |
| [Alternate Perspective](https://www.nexusmods.com/skyrimspecialedition/mods/50307) | Optional introduction and delayed world events | Gameplay |
| [Proteus](https://www.nexusmods.com/skyrimspecialedition/mods/62934) | Character switching and profile state | Gameplay |
| [Apocalypse](https://www.nexusmods.com/skyrimspecialedition/mods/1090) | Spell interactions and build variety | Gameplay |
| [Odin](https://www.nexusmods.com/skyrimspecialedition/mods/46000) | Coherent spell schools and balancing | Gameplay |
| [Spell Research](https://www.nexusmods.com/skyrimspecialedition/mods/20983) | Research and spell construction | Gameplay |
| [Summermyst](https://www.nexusmods.com/skyrimspecialedition/mods/6285) | Extensible enchantment effects | Gameplay |
| [Thunderchild](https://www.nexusmods.com/skyrimspecialedition/mods/1460) | Voice-related abilities and progression | Gameplay |
| [Sacrosanct](https://www.nexusmods.com/skyrimspecialedition/mods/3928) | Vampire progression | Gameplay |
| [Growl](https://www.nexusmods.com/skyrimspecialedition/mods/31245) | Werecreature progression | Gameplay |
| [AI Overhaul](https://www.nexusmods.com/skyrimspecialedition/mods/21654) | Daily schedules and danger responses | Gameplay |
| [Interesting NPCs](https://www.nexusmods.com/skyrimspecialedition/mods/29194) | Contextual dialogue and character depth | Reference |
| Relationship Dialogue Overhaul | Social context and dialogue selection | Gameplay |
| [Skyrim Reputation](https://www.nexusmods.com/skyrimspecialedition/mods/22374) | Individual and faction reputation | Gameplay |
| [Immersive World Encounters](https://www.nexusmods.com/skyrimspecialedition/mods/18330) | Encounter variety and context | Gameplay |
| [Immersive Patrols](https://www.nexusmods.com/skyrimspecialedition/mods/718) | Patrol simulation and military encounters | Gameplay |
| Immersive Creatures | Wildlife diversity and regional encounters | Reference |
| Lawbringer | Territorial claims at small locations | Gameplay |
| Missives | Local contracts and repeatable work | Gameplay |
| [JK's Skyrim](https://www.nexusmods.com/skyrimspecialedition/mods/6289) | Settlement density and readable streets | Reference |
| JK's Interiors | Interior placement and businesses across multiple releases | Reference |
| The Great Cities | Region-specific settlement identities | Reference |
| Capital Whiterun Expansion | Large settlement districts and activities | Reference |
| Capital Windhelm Expansion | Dense urban districts and consequences | Reference |
| Expanded Towns and Cities | Rural settlement differentiation | Reference |
| Northern Roads | Connected roads and regional travel detail | Reference |
| [Open Cities Skyrim](https://www.nexusmods.com/skyrimspecialedition/mods/87707) | Worldspace transitions and city streaming | Engine |
| Helgen Reborn | Settlement restoration and construction progression | Reference |
| [Open Civil War](https://www.nexusmods.com/skyrimspecialedition/mods/11076) · simtam | Campaign simulation and territorial ownership | Gameplay |
| [Complete Crafting Overhaul Remastered](https://www.nexusmods.com/skyrimspecialedition/mods/28608) · kryptopyr | Crafting dependencies and material recipes | Gameplay |
| [Complete Alchemy and Cooking Overhaul](https://www.nexusmods.com/skyrimspecialedition/mods/19924) | Ingredient and recipe depth | Gameplay |
| Honed Metal | NPC crafting commissions | Gameplay |
| [Trade and Barter](https://www.nexusmods.com/skyrimspecialedition/mods/23081) · kryptopyr | Price and merchant behavior | Gameplay |
| Trade Routes | Regional price differences and logistics | Gameplay |
| [Your Market Stall](https://www.nexusmods.com/skyrimspecialedition/mods/15814) | Player commerce and stalls | Gameplay |
| Hunterborn | Hunting and carcass processing | Gameplay |
| Convenient Horses | Mounted travel and companion mounts | Gameplay |
| Blackthorn | Construction and town ownership | Reference |
| [Campfire](https://github.com/chesko256/Campfire) · Chesko | Portable camp systems | Gameplay |
| [Frostfall](https://www.nexusmods.com/skyrim/mods/11163) · Chesko | Exposure and insulation | Gameplay |
| SunHelm | Configurable physiological needs | Gameplay |
| Seasons of Skyrim | Seasonal climate and material/asset changes | Engine |
| [BodySlide](https://github.com/ousnius/BodySlide-and-Outfit-Studio) · ousnius and Caliente | Body morph tooling | Engine |
| [Outfit Studio](https://www.nexusmods.com/skyrimspecialedition/mods/201) · ousnius and Caliente | Morph transfer and fitting | Engine |
| CBBE | Modular body morph layout | Reference |
| HIMBO | Modular body variants | Reference |
| HDT-SMP | Cloth and hair physics. Identify the chosen implementation during review. | Reference |
| CBPC | Configurable character collision | Reference |
| [INIGO](https://www.nexusmods.com/skyrimspecialedition/mods/1461) | Companion responsiveness | Reference |
| Lucien | Companion progression | Reference |
| [Nether's Follower Framework](https://www.nexusmods.com/skyrimspecialedition/mods/55653) | Follower commands and roles | Gameplay |
| [Legacy of the Dragonborn](https://www.nexusmods.com/skyrimspecialedition/mods/11802) · icecreamassassin and team | Museum systems, discovery, collection and research | Reference |
| Beyond Skyrim: Bruma | Regional worldspace packages | Import |
| Wyrmstooth | Exploration-focused quest and worldspace package | Import |
| Falskaar | Standalone region and long-form quests | Import |
| The Forgotten City | Branching investigation and consequences | Reference |
| [Project AHO](https://www.nexusmods.com/skyrimspecialedition/mods/15996) · Haem Projects | Distinct setting and exploration | Import |
| Clockwork | Environmental storytelling | Import |
| Moonpath to Elsweyr | Travel between separate regions | Import |
| The Gray Cowl of Nocturnal | Artifact-themed regional exploration | Import |
| [SkyUI](https://www.nexusmods.com/skyrimspecialedition/mods/12604) | Search, sorting and inventory accessibility | Engine |
| [TrueHUD](https://www.nexusmods.com/skyrimspecialedition/mods/62775) · Ershin | Layered contextual HUD | Engine |
| QuickLoot | Quick access to container contents. Identify the chosen fork during review. | Engine |

`Import` entries are prospective compatibility profiles for user-supplied packages. New official packages could exercise the same technical concepts with original worlds, text and art. [Milestones](ROADMAP.md) · [Distribution policy](../../LEGAL.md)
