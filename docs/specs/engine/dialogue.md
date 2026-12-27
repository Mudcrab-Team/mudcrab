# Dialogue

Issue: Mudcrab-Team/mudcrab#560.

`crates/engine/src/dialogue.rs` finds what an actor can talk about with the player: the topics at the
start of a conversation, the lines that can answer a topic and the topics that follow a line. It asks
the [conditions](conditions.md) with the actor as the subject, the player as the target and the quest
of the topic. `crates/condition-rules/src/dialogue.rs` picks the line from the answers.

`crates/engine/src/conversation.rs` is the conversation in the game. E at an actor in reach starts it:
the words of the actor are at the bottom of the screen and the topics on the right. The arrow keys, W
and S or the mouse mark a topic, E, Enter or a click chooses it, and Tab or Escape leaves. The player
stands still meanwhile, and the time goes on. The example `conversation_menu` shows it without the
world.

The console command `Topics` lists the answers:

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
| After a line its linked topics are the choices. Without a valid one the list comes back | Topic Info, 23817 |
| A line with `Invisible Continue` leads to its linked topic without a choice | Topic Info, 23817 |
| A line with `Goodbye` ends the conversation | Topic Info, 23817 |
| A blocking line without choices leaves its own topic as the only one | Dialogue Branch, 23509 |
| Who leaves from choices with a `Walk Away` topic hears its line | Topic Info, 23817 |
| Who leaves otherwise hears a farewell | Misc Tab, 13180 |
| A `Say Once` line is said once by each actor | Topic Info, 23817 |
| A line with `Hours Until Reset` comes back after these hours. Until then it is as if it did not exist | Topic Info, 23817; Talk:Topic, 24602 |
| After a line of an exclusive branch, the branch blocks until a line of another branch | Dialogue Branch, 23509 |
| An actor without a name cannot be spoken to | Category:Dialogue, 23358 |

The list is sorted by the priority of the topics (Topic/Choice Lists, 16779). The page does not say
which end comes first: the highest first is unverified. The order of equal topics, and the winner of
two blocking topics or greetings of quests with the same priority, are unverified too.

This engine's own choices, all unverified: an actor with nothing to offer says its greeting and the
conversation is over; a dead actor cannot be spoken to; an
actor has talked to the player (`GetTalkedToPC`) from the end of the first conversation in which it
said something; a line of a topic without a branch leaves an exclusive branch as it is; an actor is aimed at through a box of a
person's size; and the last words stay for three seconds and a twentieth of a second per letter,
because nothing speaks them.

## The thread

A menu takes too long for a frame, so a thread of its own works out each step. It gets a copy of what
the answers depend on, `Moment`: the clock, the place of the player, the weather and what scripts
changed. It keeps the pack open and what it read from it. The screen shows dots until the answer is
there, and the answer to a question that is no longer the last one is dropped.

## Unknown answers

A condition without an answer makes a line unknown, and an unknown line before the first passing one
makes the topic unknown: another line could be said instead. Such a topic is listed as "maybe" with
the line and what is missing, and the conversation leaves it out and writes it to the log. A line that certainly fails is skipped whatever is missing around it.

## The scripts of a line

A line can have a function for its begin and one for its end (Creation Kit wiki, Topic Info Fragments,
revision 26063). Most of them set a stage of the quest, which decides what can be said next. So with
[scripts on](papyrus-host.md), the actor says a line, its functions run, and only then the thread works
out the topics or the line that follows.

## Not covered

- Speed. The menu of one actor asks thousands of lines. In a test build and a pack with the official
  add-ons, the first menu with its greeting takes about 1.5 seconds and a later one about 0.35. The
  records and lines that were read stay in memory.
- When an actor says a greeting, the other lines without a question (`Idle`, combat and more), and the
  default text of the topics without one.
- What was said lasts as long as the run, because the engine saves no game yet.
- That the actor turns to the player and stops what it does.
- Voice files and lip movement.
- Without voice, the function for the begin of a line and the one for its end run one after the other,
  when the line appears. The conversation does not wait for a script that waits.
