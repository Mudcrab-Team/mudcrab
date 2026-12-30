# Quests of a new game

`crates/engine/src/quests.rs` works out from a `QUST` record how its quest starts. The condition
functions ([conditions](conditions.md)) and the script host ([scripts](papyrus-host.md)) both use it.

A quest that no script has changed is as a new game starts it, before any quest script has run. The
engine does not run the scripts of these quests at the start of the game yet. The state is worked out
when something asks for it. The first change by a script copies it, and the scripts own it from then
on.

The rules come from the Creation Kit wiki. The number after a page is its revision. None of them has
been compared with the running game.

## Which quests run

| Quest | State in a new game |
| --- | --- |
| Without the flag "start game enabled" (`DNAM` flag 1), or with an event (`ENAM`) | Not running, stage 0, no stage done, aliases empty |
| With the flag, and every alias that it needs has a known fill | Running, and its start-up stages (`INDX` flag 2) are done |
| With the flag, and the fill of a needed alias is not known | Unknown |

Only the flagged quests start with the game, and only the Story Manager starts a quest with an event
(Quest Data Tab, 14621). A quest does not start when an alias that is not optional stays empty (Quest
Alias Tab, 26283). That is why one alias can make the whole state unknown.

The stage of a quest is the highest one that is done (GetStage, 11519). A done stage with an item
that completes or fails the quest completes it (`QSDT` flags 1 and 2; GetQuestCompleted, 24120). When
the item has conditions, the answer is unknown.

## What fills an alias

The aliases are filled in the order of the record (Quest Alias Tab, 26283).

| Fill | Result |
| --- | --- |
| `ALFR`, a reference | That reference |
| `ALUA`, a unique actor | Its placed reference, when there is exactly one and it is persistent or has a persist location (`XLCN`) (Persistence (Creation Kit), 24039). The record of the player is the player |
| `ALFL`, a location | That location |
| None | Empty |
| `ALFI` of another alias | What that alias got. The last one wins |
| `ALFA` and `ALRT`, a reference type in the location of an earlier alias | The reference that the location lists with this type, when there is exactly one. With several, one of them, and the engine does not know which |
| `ALCO` and `ALCA`, a new object at or in an earlier alias | A created reference, when the earlier alias is filled and no leveled list picks the object. It has no id |
| Every other fill, and every fill with match conditions | Unknown |

A reference fills an alias only when it is certain that it may. These cases are unknown:

- It starts disabled, by its own flag or by its enable parent, and the alias does not have "allow
  disabled". An alias that names the reference itself (`ALFR`) takes it anyway (Bethesda Tutorial Quest
  Loose Ends, 24907).
- It starts dead, and the alias does not have "allow dead".
- Another alias of the quest holds it already, and this one does not have "allow reuse". A unique
  actor does not need that flag.
- One of several references can fill the alias, but not all of them may, or the earlier aliases can
  hold every one of them.
- The quest does not start with the game, and the alias does not have "allow reserved". Another quest
  can have reserved the reference by then.

## What an alias gives

The reference in an alias counts as a member of its factions (`ALFC`), has its keywords (`KWDA`) and
gets its items (`CNTO`) (Quest Alias Tab, 26283). `ALCO` can create an object in the inventory of
another alias. The engine does not add these things. It leaves the answer unknown for the references
that can be in the alias, when the quest starts with the game or a script started it. When the fill
of the alias is unknown, that can be every reference.

## What a script changes

`Start` and `SetCurrentStageID` start a quest that is not running: its known aliases are filled, and
its start-up stages are done and run. Setting a stage starts a quest (Quest Stages Tab, 14654). A
quest that could not fill an alias starts anyway in the script host, and the host does not say so.
`Stop` runs the shut-down stages (`INDX` flag 4) and ends the timers of the quest, also those that the
shut-down stages set. `CompleteQuest` completes a quest without a stage.

`SetCurrentStageID` changes nothing and returns false when the quest does not have the stage
(SetCurrentStageID, 25862). It does the same for a stage that is done already, unless the quest allows
repeated stages (`DNAM` flag 8; Quest Data Tab, 14621). A lower stage than the current one still runs,
but the current stage does not go down.

## The scripts of a stage

A stage has log entries (`QSDT`), and each can have conditions and functions. The functions of every
entry whose conditions pass run, in the order of the entries (Quest Stages Tab, 14654). When the
engine cannot answer the conditions, the functions do not run, and the log says so.

The functions are at the end of the script data (`VMAD`) of the quest, after its scripts: a byte, the
number of functions, and the name of the script that has them. Each function has its stage, two
unknown bytes, the number of its log entry in the stage, an unknown byte, the script name and the
function name. The scripts of the aliases come last. All 1,179 quests with stage functions in the
measured pack read to their exact end this way.

The limits:

- The start-up stages of the quests that start with a new game do not run their functions.
- A quest that stops and starts again keeps its done stages, aliases and variables.
- `SetCurrentStageID` does not wait for a function that waits, for example with `Utility.Wait`. In
  the game it does (SetCurrentStageID, 25862).
- At most 16 stages run inside each other. The log reports the one that is left out.
- There is no journal and no marker for an objective, only the notice below.

## Objectives

A quest has objectives with a number (`QOBJ`) and a text (`NNAM`). Scripts show, complete and fail
them, and the host keeps that. Nothing happens to an objective that the quest does not have
(SetObjectiveDisplayed, 15637). An objective that is shown before is not shown again, unless the
script asks for it (SetObjectiveDisplayed - Quest, 25942).

`crates/engine/src/objectives.rs` shows a notice with the name of the quest and the text when an
objective appears, and when one that is on display is completed or fails. The place, the look and the
six seconds are choices of this engine. At most four notices are on the screen, and the others wait.

A text can have tags (Text Replacement, 24702). `<Alias=Name>` becomes the name of what fills the
alias, or the title of the message that the alias has as a display name (Quest Alias Tab, 26283).
`<Global=Name>` becomes the value of a global in the list of the quest (`QTGL`). It is the value at
that moment, while the game keeps the one of the last `UpdateCurrentInstanceGlobal` (26122). Every
other tag, and a name that is not known, becomes `[...]`.

## Script variables of a quest

`GetVMQuestVariable` reads a variable of a quest script, and `GetVMScriptVariable` one of a script of a
reference. Once these scripts were attached, the answer is what the variable holds now. There is no
answer when no script or more than one has a number there. Before that it holds what it starts with: the value of the property in the record, and without one the value that
the script gives it. A variable without a value starts at 0 or false (Default Value Reference, 9273).
The second kind needs the converted scripts of the pack. The answer is unknown when two scripts of
the quest have a variable with the same name.
