# Fork architecture

Build on [Mudcrab's engine layout](../specs/engine/architecture.md), [world data contract](../specs/converters/esm-to-sqlite.md) and [planned layer boundaries](../../tools/architecture_manifest/README.md).

| Boundary | Ownership |
| --- | --- |
| Import | The converter decodes formats and canonicalises source records, preserving origin and override precedence. Original fixtures use the same importer. |
| Identity | A portable key names the defining package and local record. Packed `FormKey` values belong to their table. Bethesda's numeric IDs cross a legacy adapter. |
| Runtime | Bevy owns loaded entities, rendering and simulation. Typed world events feed gameplay and supported script adapters. |
| Rules | `quests-rules` owns pure graph and checkpoint validation. The proposed `quests` runtime is the intended writer of live quest state. |
| Persistence | A save records a schema, dependency lock, profile and portable references. The current quest checkpoint stores quest identity, definition revision and stage. Save I/O, rewards, timers and effect deduplication belong in later runtime contributors. |
| Streaming | Retain existing SQLite indexing, rkyv caches, async cell work and load/eviction policies. Saveable gameplay state survives cell retirement. |

Profiles select data and capabilities over a shared runtime. Legacy data is a local interoperability input. Original gameplay packages supply modern combat, progression, UI and simulation. Store feature choices with the dependency lock and gate changes on save compatibility.

Native package admission and legacy load order need distinct policies. New systems use source-owned identities. The legacy resolver can still report when a form cannot be represented in a Skyrim slot or exposed through a legacy API.

A later Bevy resource should translate typed interaction events into the quest machine and send checkpoints to the save coordinator. Luau bindings should call the same event port.
