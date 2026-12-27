# Conditions

Issues: Mudcrab-Team/mudcrab#580 and Mudcrab-Team/mudcrab#648.

`crates/condition-rules` evaluates a condition list and holds the rules of 42 condition functions.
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
| Quest stage, quest running, quest alias, faction rank | Script state only |

These cases have no answer:

- An actor that a leveled list picks, because the engine does not record the choice.
- A keyword that only the race of an actor has. It is open whether it counts.
- The place of the player, and the date.
- A reference with an enable parent, unless a script enabled or disabled it.
- A quest that no script has touched. The engine does not start the quests of a new game.
- Everything about inventories, equipment, actor values, spells, perks, relationships, dialogue,
  scenes, story events, death and distances.

The place of a reference is the authored one, also after something moved it. Conditions that ask
about an alias or a script variable of "the" quest need to know which quest that is. The lists do not
name it, so for dialogue, packages and scenes the caller must pass it.

## Console commands

`ConditionCoverage` counts the conditions of the pack whose function the evaluator has, and names
the most frequent other functions.

`EvaluateConditions <record id> [subject id] [target id] [quest id]` answers every list of a record
and names each condition without an answer. The ids are hexadecimal, and `-` means none. Without a
subject the player is asked. For a quest, the quest defaults to the record itself. The conditions of
perk effects are not included, because they need the actors of their entry point.

## Measuring a pack

```text
MUDCRAB_CONDITION_PACK=<path of skyrim_world.db> MUDCRAB_CONDITION_SUBJECT=<reference id> \
  cargo test -p engine --lib measure_a_real_pack -- --ignored --nocapture
```
