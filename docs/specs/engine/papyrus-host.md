# Mudcrab Papyrus Host: Running Converted Scripts

How the engine runs the Luau scripts the converter emits from Skyrim's Papyrus scripts. The code is
`crates/engine/src/papyrus_host.rs` (the host, the natives and the world state),
`crates/engine/src/papyrus_plugin.rs` (the Bevy systems), `crates/engine/src/papyrus_runtime.rs`
(the sandboxed VM and its budgets) and `crates/shared/src/papyrus_runtime.luau` (the runtime the
scripts call). Issue #632 sizes the slice.

Scripts are **opt-in**: nothing in this document happens unless the engine is run with
`--papyrus-scripts`. The flag only takes effect in an interactive run (a window with the player), so
`--headless` and `--hidden-window` do not install the plugin.

---

## 1. What runs

**Load.** The host reads `<assets>/scripts/<lowercase name>.luau` the first time a script or class
is named. The runtime built into the engine is used, not the copy the converter writes into the pack
(`scripts/papyrus_runtime.luau`).

**Attach.** When the streamer spawns a reference, the host looks up the scripts on the reference and
on its base record (`scripts`, `script_properties`, `script_property_values`). Base values apply
first and the reference's override them. A script attaches only if its name is in the allowlist
(`SLICE_SCRIPTS`) and its class extends `ObjectReference`. Each attach logs one `info` line.

**Property rows.** `script_properties.status` holds the VMAD property flag, which xEdit names
1 (Edited) and 3 (Removed). The host seeds an Edited row. A Removed row sets nothing (#1052). When
two Edited rows name one property, the later one runs. The earlier one runs only if the later value
cannot be built or the script's setter rejects it, and the host logs that. Each type needs its own
value column.
These make a property unreadable: a NULL or out-of-range column, a value count that does not match,
a `value_index` that does not run from 0 with no gap, or an undefined status or type. The host logs
it and does not set it (#1095). A Removed row's values are checked the same way and damage is logged.
Row damage is logged when the rows are read, so a script that cannot attach reports it too.
A `scripts` row that cannot be read is logged too. A stored 0, empty string or false is a value.
`crates/engine/tests/sqlite_null_guard.rs` rejects a new NULL-to-literal coercion in the engine's
SQLite readers.

**Quest scripts.** The scripts of a quest are attached when another script first needs one of them, or
when a stage runs its functions ([quests](quests.md)). `SLICE_SCRIPTS` does not limit that. A quest
can have several scripts. Other scripts get the quest as an object without a script of its own, and a
cast gives the script of the wanted type (Quest Stage Fragments, 25742, uses such a cast for
`kmyQuest`). A call or a property that the object does not have goes to the one script of the quest
that has it. When two have it, the engine logs an error and does not pick. The script name in a line
or stage is matched without regard to upper and lower case. A cast to a type that no
script of the quest has gives the object back; Papyrus would give `None`.

**Quest aliases.** An object value with an alias id other than `0xFFFF` names a quest alias (#1051).
A property typed `ReferenceAlias`, `LocationAlias` or `Alias` holds that alias. Properties with
compatible types share one object: the same type, or `Alias` with one of its subtypes. The object
then has the subtype's class. `GetReference` reads the current fill ([quests](quests.md)).

These alias bindings give `None` and a `warn` line:

- the property's type is a derived alias script (the database has no alias script data);
- the property's type is not an alias type;
- the script declares no type for `::<name>_var`;
- the form the value names is not a quest in the world database;
- the alias already has an unrelated class (`ReferenceAlias` and `LocationAlias`). The first
  binding that runs fixes the class. A replaced row does not run.

The class change from `Alias` to a subtype assumes that no alias class sets instance fields. A
converted alias class that sets one gives `None` and an `error` line. A script that freezes a shared
alias object (`table.freeze`) blocks the change in the same way.

A new script object holds the variables of its class and of all parent classes. One without an initial
value starts at 0, false or an empty text by its type, and any other type at `None` (Default Value
Reference, 9273).

**Arrays.** Each Papyrus array is a Luau table with a fixed length in `__papyrus_length`.
Numeric keys hold elements at the Papyrus index plus one. A `None` element leaves a nil slot.
VMAD property seeding sets the length from the decoded element count, including unbound alias slots.
`ArrayCreate` sets the length immediately and initializes each element to its type's default; a
negative or non-integer length logs a script error and returns `None`.

`Length`, `Find`, and `RFind` use the stored length. Assignments and array casts preserve the table
reference. Valid indices run from zero through length minus one, and a `None` array has length
zero. See [Creation Kit Arrays, revision 24878](https://ck.uesp.net/wiki/Special:PermanentLink/24878).
An out-of-range read logs a script error and returns the destination type's default. An
out-of-range write logs a script error and leaves the array unchanged. The Skyrim SE
executable contains an array-index range diagnostic. The read result has not been
verified in a retail runtime probe.

Script ABI 6 routes these opcodes through the runtime. Older scripts still load, but their inline
array operations retain the old behavior. The scripts-only rebuild lane in `--reuse-assets`
regenerates the PEX-derived Luau scripts and the runtime copy (#1107).

**Allowlist.** Four scripts: `defaultDisableSelfOnActivate`, `defaultUnlockOnLoad`,
`dunDeadMensRotatingDoor` and `dunPOIDragonNoteScript`. Every other converted script stays detached
until its natives exist.

**Events.** `OnInit`, `OnCellAttach` and `OnLoad` when the reference spawns, and `OnActivate` when
the player presses E on it. A missing handler is skipped. A reference that spawns again after its
cell reloaded gets `OnCellAttach` and `OnLoad` again and keeps its state.

**Dialogue lines.** When an actor says a line in a [conversation](dialogue.md), the functions of its
script run with the speaker as their argument, whatever the allowlist says. The script object exists
only for that. A command that no native answers logs and gives `None`, and the rest of the function
goes on.

**Time.** `Utility.Wait` and `RegisterForUpdate` run on a scheduler driven by the frame clock. Each
entry into script code is a coroutine, so a wait suspends one script and nothing else.

## 2. Natives

| Class | Function | Behaviour |
| :--- | :--- | :--- |
| Game | `GetPlayer` | the player reference (`0x14`) as an `Actor` |
| Game | `GetForm` | the form with this id in the pack, or `None` |
| Form | `HasKeyword` | the keywords of the record, for a reference also what [conditions](conditions.md) know. An unknown answer is false and is logged once |
| ObjectReference | `GetBaseObject` | the base record of a placed reference |
| ObjectReference | `Disable`, `Enable`, `IsDisabled` | script state, plus an effect the plugin applies |
| ObjectReference | `Lock` | records the lock state; no lock system yet |
| ObjectReference | `GetLinkedRef` | reads `reference_linked_refs` |
| ObjectReference | `AddItem`, `RemoveItem`, `GetItemCount` | what the reference has in a new game ([conditions](conditions.md)), plus what scripts added and removed. An unknown start counts as 0 and is logged once. Form lists are not taken apart |
| ObjectReference | `PlayAnimation` | returns false and logs once: no animation graph yet |
| ObjectReference | `AddToMap` | records the marker; no map yet |
| Actor | `IsInFaction`, `SetFactionRank`, `RemoveFromFaction` | ranks scripts set, then the factions of the actor record. An unknown membership is false. `RemoveFromFaction` does not clear a crime faction |
| Actor | `SetRelationshipRank`, `GetRelationshipRank` | the rank that scripts set for the two references, then the one of their actor records |
| Actor | `GetActorValue`, `GetBaseActorValue`, `SetActorValue`, `ModActorValue`, `ForceActorValue` | what scripts did, on top of the record ([conditions](conditions.md)). `SetActorValue` sets the base, the other two change the permanent modifier. An unknown value stops the calling function. The names are the ones of the AI data, the skills, health, magicka, stamina, `Variable01` to `Variable10` and `WaitingForPlayer`; a change of another one is logged once |
| Actor, ActorBase | `GetLevel`, `IsDead`, `IsUnique` | the records. Nothing kills an actor yet |
| Faction | `SetAlly`, `SetEnemy`, `GetReaction` | what scripts set, then the record. Nobody fights because of it |
| GlobalVariable | `GetValue`, `SetValue` | what scripts set, then the record. The clock gives the time of the game and cannot be set, and a constant global is not refused |
| ReferenceAlias | `ForceRefTo` | the reference fills the alias. Nobody evaluates packages |
| Location | `SetKeywordData`, `GetKeywordData` | the number that a script stored on a keyword, or 0. [Conditions](conditions.md) use it too |
| LocationAlias | `GetLocation`, `ForceLocationTo` | the location in the alias, or `None`, also when the fill is unknown |
| ReferenceAlias, LocationAlias | `Clear` | empties an optional alias. For another one it stops the calling function |
| ReferenceAlias | `GetReference` | the current alias fill, or `None`, also when the fill is unknown. A placed actor is an `Actor` |
| TopicInfo | `GetOwningQuest` | the quest of the topic that the line belongs to |
| Quest | `Start`, `Stop`, `IsRunning`, `IsStageDone`, `GetCurrentStageID`, `SetCurrentStageID`, `CompleteQuest` | in-memory quest state on top of the start of a new game ([quests](quests.md)). `GetCurrentStageID` gives the highest stage that is done. A quest whose start is unknown counts as not running |
| Quest | `SetObjectiveDisplayed`, `SetObjectiveCompleted`, `SetObjectiveFailed`, the questions for them, `CompleteAllObjectives` | the state of each objective, and a notice on the screen ([quests](quests.md)) |
| Form, Alias, ActiveMagicEffect | `RegisterForUpdate`, `RegisterForSingleUpdate`, `UnregisterForUpdate` | the scheduler |
| Utility | `Wait`, `WaitMenuMode` | suspend the calling script |
| Utility | `WaitGameTime` | suspends the calling script for hours of the game. While the time of the game is unknown it logs a fault and does not wait |
| Form, Alias, ActiveMagicEffect | `RegisterForUpdateGameTime`, `RegisterForSingleUpdateGameTime`, `UnregisterForUpdateGameTime` | timers in hours of the game. After a long time comes one update. A quest that stops ends its timers and those of its aliases |
| Utility | `RandomInt`, `RandomFloat`, `GetCurrentGameTime` | random numbers, and the days since the start of the game |
| Debug | `Trace`, `Notification`, `OpenUserLog`, `TraceUser`, `CloseUserLog` | log lines. A user log has no file of its own |

A native nobody bound logs `Class::Function` once, is counted, and returns `None`
(`PapyrusHost::unbound_natives` ranks them). `Disable` hides the reference and turns its colliders
off, on the entity and its descendants. `Enable` does nothing visible for a reference that starts
disabled: the streamer never spawns it.

## 3. Faults and budgets

A script fault (a call on `None`, a missing method or class) logs once per distinct message and
returns `None`; the script carries on. A script error ends only that entry. Nothing a script does
reaches the engine as a panic or a returned error.

Three guards bound the work. They are engineering guards, not retail values, because the retail
registry has no Papyrus rows: 2,000,000 interrupts for one entry, 10,000,000 for all entries in
one frame, and 64 MiB for the VM. An entry that runs out fails and logs; an entry that starts
after the frame total is spent fails the same way.

## 4. Differences from the original game

These points are unverified: the repository holds no captured source that records them.
- Retail runs scripts in short time slices on the game thread. Mudcrab runs each entry to the end
  inside its budget.
- Retail sends `OnLoad` when the reference's 3D is loaded. Mudcrab sends it at spawn, before the
  model loads. The four slice scripts do not depend on the 3D.
- Retail shows an activation prompt only for activatable references. Mudcrab sends `OnActivate` to
  any scripted reference whose model bounds the E ray hits.
- Retail logs a script error and drops the stack. Mudcrab logs and continues with `None` for the
  faults in section 3.
- Not in the slice: trigger volumes, death and combat events, an animation graph, a lock system, a
  map, quest aliases with match conditions or other complex fills, and quest alias scripts.
- When a reference removes a property that its base record sets, Mudcrab keeps the base value. In
  the vanilla pack, 13 of the 18 Removed rows have a base value for the same property.
- The database has no VMAD script status, so a removed script still attaches (#1050).
- Several scripts on one form all attach and run their own events, but a native or another script
  that looks the form up gets only the first script object. Quests are the exception (section 1,
  "Quest scripts").
- One E press goes to the nearest scripted reference the ray hits, and a load door or a carryable
  object can react to the same press. A scripted reference with no model bounds cannot be hit by
  the ray (the door path uses a fallback box; this path fails closed).
- A reference the streamer spawned counts as enabled, so `Disable` works whatever its own header
  flag says (an enable parent may have enabled it). For a reference that is not resident, the host
  reads only its own flag and does not follow enable parents.
- Packs: the host needs the `script_properties` and `script_property_values` tables. A pack made
  by the legacy record reader stores properties as JSON instead, so the host refuses it with a
  message and scripts stay off.

## 5. Checking it

Headless tests (`cargo test -p engine --lib papyrus`) drive each allowlisted script through the host
with a fake world, and press E in a Bevy test app. Setting `MUDCRAB_PAPYRUS_SCRIPTS` to a pack's
`scripts` folder runs the same assertions on the real converted scripts. Setting
`MUDCRAB_PAPYRUS_PACK` to a pack folder reads every script property in its database and checks the
alias and removed-property rules on the records that #1051 and #1052 name. In a live run, look for
`scripts on: attaching ...`, one `attached ... to <form id>` line per scripted reference, and
`script disabled <form id>` after pressing E.
