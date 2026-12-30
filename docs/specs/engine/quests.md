# Quests of a new game

`crates/engine/src/quests.rs` works out from a `QUST` record how its quest starts. The condition
functions ([conditions](conditions.md)) and the script host ([scripts](papyrus-host.md)) both use it.

A quest that no script has changed is as a new game starts it, before any quest script has run. The
engine does not run quest scripts by itself yet, so nothing moves a quest on. The state is worked out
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

`Start` and `SetCurrentStageID` start a quest that is not running: its start-up stages are done, and
its known aliases are filled. Setting a stage starts a quest (Quest Stages Tab, 14654). A quest that
could not fill an alias starts anyway in the script host, and the host does not say so.
`CompleteQuest` completes a quest without a stage.

No stage fragment runs, no quest stops, and no objective is tracked.

## Script variables of a quest

`GetVMQuestVariable` reads a variable of a quest script, and `GetVMScriptVariable` one of a script of a
reference. There is no answer once these scripts were attached, because they can have changed the
variable. Before that it holds what it starts with: the value of the property in the record, and without one the value that
the script gives it. A variable without a value starts at 0 or false (Default Value Reference, 9273).
The second kind needs the converted scripts of the pack. The answer is unknown when two scripts of
the quest have a variable with the same name.
