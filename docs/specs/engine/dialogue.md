# Dialogue

Issue: Mudcrab-Team/mudcrab#560.

`crates/engine/src/dialogue.rs` finds what an actor can talk about with the player: the topics at the
start of a conversation, the lines that can answer a topic and the topics that follow a line. It asks
the [conditions](conditions.md) with the actor as the subject, the player as the target and the quest
of the topic. `crates/condition-rules/src/dialogue.rs` picks the line from the answers.

Nothing in the game shows a dialogue yet. The console command `Topics` shows the answers:

- `Topics <actor>` lists the greeting, the topics that the actor offers and the farewell.
- `Topics <actor> <topic>` shows the line that answers the topic and the topics that follow.

Both take identifiers in hexadecimal; the actor is a placed reference.

## Rules

The numbers are revisions of pages of the Creation Kit wiki. None of the rules has been compared with
the running game.

| Rule | Source |
| --- | --- |
| Only the dialogue of running quests is used | Category:Dialogue, 23358 |
| The dialogue conditions of a quest apply to all of its lines | Quest Data Tab, 14621 |
| The starting topics of top-level branches form the list | Dialogue Branch, 23509 |
| A blocking branch replaces the list. The highest quest priority wins | Dialogue Branch, 23509 |
| A topic is offered when one of its lines passes. The first line that passes is said | Topic, 26287 |
| Random lines that pass are collected until `Random End` or a passing line that is not random | Topic Info, 23817 |
| A greeting (`Hello`) or farewell (`Goodbye`) comes from the lines of all topics of that kind in running quests, the highest quest priority first | Bethesda Tutorial Advanced Dialogue, 7078 |
| The line of a valid blocking branch is the greeting | Dialogue Branch, 23509 |
| The prompt of a line replaces the text of its topic | Topic Info, 23817 |
| A line that shares a response has the text of that line | SharedInfo, 15832 |

The list is sorted by the priority of the topics (Topic/Choice Lists, 16779). The page does not say
which end comes first: the highest first is unverified. The order of equal topics, and the winner of
two blocking topics or greetings of quests with the same priority, are unverified too.

## Unknown answers

A condition without an answer makes a line unknown, and an unknown line before the first passing one
makes the topic unknown: another line could be said instead. Such a topic is listed as "maybe" with
the line and what is missing. A line that certainly fails is skipped whatever is missing around it.

## Not covered

- Speed. The menu of one actor asks thousands of lines. In a test build and a pack with the official
  add-ons, the first menu with its greeting takes about 1.5 seconds and a later one about 0.35. The
  records and lines that were read stay in memory.
- When an actor says a greeting, the other lines without a question (`Idle`, combat and more), and the
  default text of the topics without one.
- What was said before: `Say Once`, the reset time and the walk-away state.
- That an exclusive branch keeps the conversation, and that an actor without a name cannot be spoken
  to.
- The menu, voice files, lip movement, and the scripts of a line.
