# Conditions

Issues: Mudcrab-Team/mudcrab#580 and Mudcrab-Team/mudcrab#648.

`crates/condition-rules` evaluates a condition list and holds the rules of the condition functions.
`crates/engine/src/conditions.rs` reads the lists from the pack
([database schema, section 22](../converters/db-schema.md)) and answers the functions from what the
engine knows. Nothing in the game uses the answers yet: this is the port that quests, dialogue and
packages will use.

A list is true, false or unknown. A condition without an answer is never taken as 0. None of the
rules has been compared with the running game.

## What the engine can answer

| Question | Source |
| --- | --- |
| Base record, race, sex, voice type, keywords | Record of the actor, through its templates |
| Cell, worldspace, location and its keywords | The place where the reference was authored |
| Global, form list | Their records; `GameHour` follows the game clock |
| Hour | Game clock |
| Disabled | Script state, then the authored flag |
| Faction rank | Script state, then the record of the actor, through its templates |
| Item count | The inventory of the actor or container, plus what scripts added |
| Perk, spell | Record of the actor, through its templates; for a spell also its race |
| Level, child, essential, ghost | Records of the actor and its race, through its templates |
| Number of dead actors of a record | 0, as long as nothing in the engine kills |
| Relationship and association | `RELA` record of the two actors |
| Linked reference, location reference type | The placed reference (`XLKR`, `XLRT`) |
| Number stored for a keyword of a location | 0, as long as no script can store one |
| Sneaking, combat, sleeping, sitting, riding, flying, casting, talking and similar | "No" for every actor, because nothing in the engine makes one act yet |
| Scene, crime gold | "No" and 0, because the engine plays no scenes and has no crimes yet |
| Distance and height | The authored places, within one interior cell or one worldspace |
| Weather | The weather that the engine draws, without transitions |
| Random number | A generator with a seed from the caller |
| Dead | The flag "starts dead" of the placed actor. The player is alive |
| Quest stage, quest running, quest completed, quest alias | Script state, then the start of a new game ([quests](quests.md)) |
| Script variable of a quest | The property in the record, then the value in the converted script |

These cases have no answer:

- An actor that a leveled list picks, because the engine does not record the choice.
- A keyword that only the race of an actor has. It is open whether it counts.
- The place of the player, and the date.
- A reference with an enable parent, unless a script enabled or disabled it.
- A quest that starts with the game, when it is not certain that all its aliases can be filled.
- An alias with a fill that the engine does not follow, such as match conditions or a story event.
- An item that a leveled list, the outfit or, for a dead actor, the death item can add.
- An item that an actor carries and could wear or hold. It is open whether worn items count.
- A faction, a keyword or an item that an alias of a running quest can give, unless the record of the
  actor has the faction or the keyword already ([quests](quests.md)).
- The level of an actor that follows the level of the player. It is open how the game rounds it.
- The rank of two actors without a relationship.
- The number of dead actors when a corpse of the record is placed. It is open whether it counts.
- Whether the player walks or sprints.
- Everything about equipment, actor values, AI packages and story events.

The answers "nothing goes on" describe this engine and not the original game, where some actors are
busy from the first moment. A system that makes actors act has to give its state to `EngineFacts`.

An empty alias is not the location of a reference that has one, and not the subject itself. It is
open how the game compares it with a reference that has no location either.

The answers about quests describe the start of a new game, until a script changes the quest. The
engine does not run quest scripts by itself. The place of a reference is the authored one, also after
something moved it.

Conditions that ask about an alias or a script variable of "the" quest need to know which quest that
is. The lists do not name it. It is found from the record that holds the list:

| Record | Quest |
| --- | --- |
| `QUST` | The record itself |
| `INFO` | `DIAL/QNAM` of its topic. The topic comes from the table `info_topics` |
| `PACK` | `QNAM` in front of `PKCU`. Later ones are inputs of the package template |
| `SCEN` | The last `PNAM`. Earlier ones are packages of its actions |

Other records have no quest. A pack from an older converter has no `info_topics`, and one from the
legacy reader has it empty: the quest of a dialogue line is unknown then.

## Console commands

`ConditionCoverage` counts the conditions of the pack whose function the evaluator has, and names
the most frequent other functions.

`EvaluateConditions <record id> [subject id] [target id] [quest id]` answers every list of a record
and names each condition without an answer. The ids are hexadecimal, and `-` means none. Without a
subject the player is asked. The quest defaults to the one that the record belongs to. The
conditions of perk effects are not included, because they need the actors of their entry point.

## Measuring a pack

```text
MUDCRAB_CONDITION_PACK=<path of skyrim_world.db> MUDCRAB_CONDITION_SUBJECT=<reference id> \
  cargo test -p engine --lib measure_a_real_pack -- --ignored --nocapture
```

`MUDCRAB_CONDITION_SCRIPTS=<folder of converted scripts>` adds the values that scripts give their
variables.
