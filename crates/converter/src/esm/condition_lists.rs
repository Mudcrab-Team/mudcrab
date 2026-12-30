//! Condition lists of every record type except `PERK`, into `record_conditions` and
//! `condition_lists` (`docs/specs/converters/db-schema.md` section 22). Perks have their own
//! writer, because their conditions belong to numbered effects.
//!
//! A record can hold several lists, for example one per quest stage. This projection does not
//! interpret them: it cuts the record at every run of consecutive `CTDA`, `CIS1` and `CIS2`
//! subrecords and names the subrecord in front of each run.

use super::{
    gameplay_common::{
        ConditionEntry, Links, cleared_link_category, condition_link_slots, condition_param_kinds,
        condition_param_targets, insert_conditions, sql_index,
    },
    perks::{PerkRejectedSections, collect_conditions},
    projection_omissions::{OmissionCategory, ProjectionOmissions},
    records::RawRecord,
};
use crate::records::deciders::conditions::parameter_kinds;
use rusqlite::{Result, Transaction, params};
use std::collections::{HashMap, HashSet};

/// Tables owned by this module. A complete snapshot drops and recreates them.
pub(crate) const CONDITION_LIST_TABLES: [&str; 1] = ["condition_lists"];

/// DDL for the list table; `create_tables` executes this.
pub(crate) const CONDITION_LIST_TABLES_SQL: &str = "
CREATE TABLE IF NOT EXISTS condition_lists (
    owner_id INTEGER NOT NULL,
    owner_kind TEXT NOT NULL,
    parent_index INTEGER NOT NULL,
    after_tag TEXT,
    after_index INTEGER,
    complete INTEGER NOT NULL,
    PRIMARY KEY (owner_id, owner_kind, parent_index)
);
";

type Subrecord = (Vec<u8>, Vec<u8>);

/// One run of consecutive condition subrecords.
struct ConditionRun<'a> {
    /// The run itself. It starts with a `CTDA`.
    subrecords: &'a [Subrecord],
    /// Tag of the subrecord in front of the run, and how many of the same tag come before that
    /// one. `None` when the run starts the record.
    after: Option<(String, usize)>,
    /// Number of `CTDA` subrecords of the record in front of the run.
    first_condition: usize,
}

fn is_condition_tag(tag: &[u8]) -> bool {
    matches!(tag, b"CTDA" | b"CIS1" | b"CIS2")
}

/// Cut the condition runs out of a record in one linear pass.
fn condition_runs(subrecords: &[Subrecord]) -> Vec<ConditionRun<'_>> {
    let mut runs = Vec::new();
    let mut ctda_count = 0usize;
    let mut tag_counts: HashMap<&[u8], usize> = HashMap::new();
    let mut cursor = 0;
    while cursor < subrecords.len() {
        if subrecords[cursor].0.as_slice() != b"CTDA" {
            *tag_counts
                .entry(subrecords[cursor].0.as_slice())
                .or_insert(0) += 1;
            cursor += 1;
            continue;
        }
        let start = cursor;
        let first_condition = ctda_count;
        let after = start.checked_sub(1).map(|prev| {
            let tag = subrecords[prev].0.as_slice();
            // Every subrecord in front of the run was counted.
            let same = tag_counts[tag] - 1;
            (String::from_utf8_lossy(tag).into_owned(), same)
        });
        while cursor < subrecords.len() && is_condition_tag(&subrecords[cursor].0) {
            let tag = subrecords[cursor].0.as_slice();
            if tag == b"CTDA" {
                ctda_count += 1;
            }
            *tag_counts.entry(tag).or_insert(0) += 1;
            cursor += 1;
        }
        runs.push(ConditionRun {
            subrecords: &subrecords[start..cursor],
            after,
            first_condition,
        });
    }
    runs
}

/// Authored condition targets that a subset export could not resolve or had to clear. The stored
/// condition holds NULL then, so this is the only place that still names the target.
const SUBSET_LINKS_SQL: &str = "
CREATE TABLE IF NOT EXISTS condition_subset_links (
    owner_id INTEGER NOT NULL,
    owner_kind TEXT NOT NULL,
    parent_index INTEGER NOT NULL,
    position INTEGER NOT NULL,
    slot TEXT NOT NULL,
    kind TEXT NOT NULL,
    target_id INTEGER NOT NULL,
    PRIMARY KEY (owner_id, owner_kind, parent_index, position, slot)
)";

/// Create the table for authored targets. Only a subset export needs it.
pub(crate) fn ensure_subset_links(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SUBSET_LINKS_SQL)
}

/// Place of one stored condition.
struct ConditionKey<'a> {
    owner_id: u32,
    owner_kind: &'a str,
    parent_index: i64,
    position: i64,
}

/// Write the target of one link slot; `None` clears it.
fn set_link(
    tx: &Transaction<'_>,
    key: &ConditionKey<'_>,
    slot: &str,
    target: Option<u32>,
) -> Result<()> {
    let columns = match slot {
        "comparison_global" => "comparison_global_id=?5",
        "param1" => "param1_raw=?5, param1_form_id=?5",
        "param2" => "param2_raw=?5, param2_form_id=?5",
        "reference" => "reference_id=?5",
        other => {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "condition link slot {other}"
            )));
        }
    };
    tx.prepare_cached(&format!(
        "UPDATE record_conditions SET {columns}
         WHERE owner_id=?1 AND owner_kind=?2 AND parent_index=?3 AND position=?4"
    ))?
    .execute(params![
        key.owner_id,
        key.owner_kind,
        key.parent_index,
        key.position,
        target
    ])?;
    Ok(())
}

/// Keep the authored target of a link that is NULL now.
fn remember_link(
    tx: &Transaction<'_>,
    key: &ConditionKey<'_>,
    slot: &str,
    kind: &str,
    target: u32,
) -> Result<()> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO condition_subset_links(
            owner_id, owner_kind, parent_index, position, slot, kind, target_id
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        key.owner_id,
        key.owner_kind,
        key.parent_index,
        key.position,
        slot,
        kind,
        target
    ])?;
    Ok(())
}

/// Revalidate stored non-`PERK` condition links after a subset export: clear those whose target was
/// deleted or changed to a wrong record type, and restore those whose target is available again.
pub(crate) fn refresh_incoming(
    tx: &Transaction<'_>,
    links: &Links<'_>,
    changed_targets: &[u32],
    omissions: &mut ProjectionOmissions,
) -> Result<()> {
    if changed_targets.is_empty() {
        return Ok(());
    }
    let changed_set: HashSet<u32> = changed_targets.iter().copied().collect();
    let targets_json = serde_json::json!(changed_targets).to_string();
    clear_incoming(tx, links, &changed_set, &targets_json, omissions)?;
    restore_incoming(tx, links, &targets_json)
}

fn clear_incoming(
    tx: &Transaction<'_>,
    links: &Links<'_>,
    changed: &HashSet<u32>,
    targets_json: &str,
    omissions: &mut ProjectionOmissions,
) -> Result<()> {
    struct Row {
        owner_id: u32,
        owner_kind: String,
        parent_index: i64,
        position: i64,
        flags: u8,
        function_index: u16,
        param1_raw: Option<u32>,
        targets: [Option<u32>; 4],
    }
    let rows: Vec<Row> = {
        // The kind of the second parameter can depend on the first one, also after that was cleared.
        let mut stmt = tx.prepare_cached(
            "SELECT owner_id, owner_kind, parent_index, position, flags, function_index,
                    coalesce(param1_raw, (
                        SELECT target_id FROM condition_subset_links l
                        WHERE l.owner_id=c.owner_id AND l.owner_kind=c.owner_kind
                          AND l.parent_index=c.parent_index AND l.position=c.position
                          AND l.slot='param1')),
                    comparison_global_id, param1_form_id, param2_form_id, reference_id
             FROM record_conditions c
             WHERE owner_kind NOT IN ('PERK', 'PERK_EFFECT')
               AND (comparison_global_id IN (SELECT value FROM json_each(?1))
                 OR param1_form_id IN (SELECT value FROM json_each(?1))
                 OR param2_form_id IN (SELECT value FROM json_each(?1))
                 OR reference_id IN (SELECT value FROM json_each(?1)))",
        )?;
        let mapped = stmt.query_map([targets_json], |row| {
            Ok(Row {
                owner_id: row.get(0)?,
                owner_kind: row.get(1)?,
                parent_index: row.get(2)?,
                position: row.get(3)?,
                flags: row.get(4)?,
                function_index: row.get(5)?,
                param1_raw: row.get(6)?,
                targets: [row.get(7)?, row.get(8)?, row.get(9)?, row.get(10)?],
            })
        })?;
        mapped.collect::<Result<_>>()?
    };
    for row in rows {
        let mut ctda = [0u8; 16];
        ctda[0] = row.flags;
        ctda[8..10].copy_from_slice(&row.function_index.to_le_bytes());
        if let Some(raw) = row.param1_raw {
            ctda[12..16].copy_from_slice(&raw.to_le_bytes());
        }
        let (first_kind, second_kind) = parameter_kinds(&ctda);
        let key = ConditionKey {
            owner_id: row.owner_id,
            owner_kind: &row.owner_kind,
            parent_index: row.parent_index,
            position: row.position,
        };
        for ((slot, kind), target) in link_slots(first_kind, second_kind)
            .into_iter()
            .zip(row.targets)
        {
            if let Some(id) = target
                && changed.contains(&id)
                && let Some(allowed) = condition_param_targets(kind)
                && links.resolve(Some(id), allowed).is_none()
            {
                remember_link(tx, &key, slot, kind, id)?;
                set_link(tx, &key, slot, None)?;
                // silent-ok: only the text of the entry; the entry itself is always recorded.
                let reason = links.mismatch_reason(id, allowed).unwrap_or_default();
                omissions.record(
                    cleared_link_category(&row.owner_kind),
                    row.owner_id,
                    format!(
                        "{} {:08X} CTDA[{}] {slot} target {id:08X} {reason}",
                        row.owner_kind, row.owner_id, row.position
                    ),
                );
            }
        }
    }
    Ok(())
}

/// Every link slot of a condition with the parameter kind that lists its allowed record types.
fn link_slots<'a>(first_kind: &'a str, second_kind: &'a str) -> [(&'static str, &'a str); 4] {
    [
        ("comparison_global", "global"),
        ("param1", first_kind),
        ("param2", second_kind),
        ("reference", "object_reference"),
    ]
}

fn restore_incoming(tx: &Transaction<'_>, links: &Links<'_>, targets_json: &str) -> Result<()> {
    type Row = (u32, String, i64, i64, String, String, u32);
    let rows: Vec<Row> = tx
        .prepare_cached(
            "SELECT owner_id, owner_kind, parent_index, position, slot, kind, target_id
             FROM condition_subset_links
             WHERE target_id IN (SELECT value FROM json_each(?1))",
        )?
        .query_map([targets_json], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })?
        .collect::<Result<_>>()?;
    for (owner_id, owner_kind, parent_index, position, slot, kind, target) in rows {
        if condition_param_targets(&kind)
            .and_then(|allowed| links.resolve(Some(target), allowed))
            .is_none()
        {
            continue;
        }
        let key = ConditionKey {
            owner_id,
            owner_kind: &owner_kind,
            parent_index,
            position,
        };
        set_link(tx, &key, &slot, Some(target))?;
        tx.prepare_cached(
            "DELETE FROM condition_subset_links
             WHERE owner_id=?1 AND owner_kind=?2 AND parent_index=?3 AND position=?4 AND slot=?5",
        )?
        .execute(params![owner_id, owner_kind, parent_index, position, slot])?;
    }
    Ok(())
}

/// Remember every authored target of these conditions that does not resolve.
fn remember_unresolved(
    tx: &Transaction<'_>,
    links: &Links<'_>,
    owner_id: u32,
    owner_kind: &str,
    parent_index: i64,
    entries: &[ConditionEntry<'_>],
) -> Result<()> {
    for (position, entry) in entries.iter().enumerate() {
        let key = ConditionKey {
            owner_id,
            owner_kind,
            parent_index,
            position: sql_index(position)?,
        };
        let (first_kind, second_kind) = condition_param_kinds(entry.ctda);
        let kinds = link_slots(first_kind, second_kind);
        for link in condition_link_slots(entry.ctda) {
            let mut word = [0; 4];
            word.copy_from_slice(&entry.ctda[link.offset..link.offset + 4]);
            let target = u32::from_le_bytes(word);
            if target != 0
                && links.resolve(Some(target), link.targets).is_none()
                && let Some((slot, kind)) = kinds.iter().find(|(slot, _)| *slot == link.label)
            {
                remember_link(tx, &key, slot, kind, target)?;
            }
        }
    }
    Ok(())
}

/// Whether leaving out the subrecords that `removed` names joins what follows them to the condition
/// list in front, so that two lists, or a list and a stray text, would look like one list.
fn removal_joins_lists(subrecords: &[Subrecord], removed: impl Fn(usize) -> bool) -> bool {
    let mut after_condition = false;
    let mut gap = false;
    for (index, (tag, _)) in subrecords.iter().enumerate() {
        if removed(index) {
            gap |= !is_condition_tag(tag);
            continue;
        }
        let condition = is_condition_tag(tag);
        if gap && after_condition && condition {
            return true;
        }
        after_condition = condition;
        gap = false;
    }
    false
}

/// Whether leaving out the subrecords that `removed` names changes where a condition list starts: it
/// joins two lists, or takes away the subrecord that names the place of a list.
pub(crate) fn removal_moves_lists(
    subrecords: &[Subrecord],
    removed: impl Fn(usize) -> bool,
) -> bool {
    let loses_place = subrecords.windows(2).enumerate().any(|(index, pair)| {
        let [(before, _), (tag, _)] = pair else {
            return false;
        };
        is_condition_tag(tag) && !is_condition_tag(before) && removed(index) && !removed(index + 1)
    });
    loses_place || removal_joins_lists(subrecords, removed)
}

/// Remove the stored lists of a record. `PERK` rows belong to the perk writer and stay.
pub(crate) fn delete_record(tx: &Transaction<'_>, owner_id: u32) -> Result<()> {
    tx.prepare_cached(
        "DELETE FROM record_conditions
         WHERE owner_id=?1 AND owner_kind NOT IN ('PERK', 'PERK_EFFECT')",
    )?
    .execute([owner_id])?;
    tx.prepare_cached("DELETE FROM condition_lists WHERE owner_id=?1")?
        .execute([owner_id])?;
    tx.prepare_cached("DELETE FROM condition_subset_links WHERE owner_id=?1")?
        .execute([owner_id])?;
    Ok(())
}

/// Write the condition lists of one winning record that is not a `PERK`.
///
/// `rejected` holds what the reader dropped or cleared, with every condition of the record counted
/// as one section. A list with a dropped or unreadable condition gets no conditions and
/// `complete = 0`: a shortened list would answer something the author did not write.
pub(crate) fn insert_record(
    tx: &Transaction<'_>,
    links: &Links<'_>,
    record: &RawRecord,
    rejected: Option<&PerkRejectedSections>,
    omissions: &mut ProjectionOmissions,
) -> Result<()> {
    if record.is_deleted() {
        return Ok(());
    }
    let owner_id = record.form_id;
    let owner_kind = String::from_utf8_lossy(&record.record_type);
    let reader_dropped = rejected.is_some_and(|sections| sections.top_level);
    let runs = condition_runs(&record.subrecords);
    if reader_dropped {
        omissions.record(
            OmissionCategory::ConditionListUndecoded,
            owner_id,
            format!("{owner_kind} {owner_id:08X}: the reader dropped a condition field"),
        );
        // A lost list left no place behind. Without this row, what it belonged to would look as if
        // it never had conditions.
        let place = sql_index(runs.len())?;
        insert_list(tx, owner_id, &owner_kind, place, None, false)?;
    }
    let quest_fields = rejected.map(|sections| &sections.quest_fields);
    if let Some(fields) = quest_fields.filter(|fields| !reader_dropped && !fields.is_empty()) {
        omissions.record(
            OmissionCategory::ConditionListUndecoded,
            owner_id,
            format!("{owner_kind} {owner_id:08X}: the reader dropped the quest fields {fields:?}"),
        );
    }
    for (index, tag) in quest_fields.into_iter().flatten().enumerate() {
        let place = sql_index(runs.len() + 1 + index)?;
        insert_lost_field(tx, owner_id, &owner_kind, place, tag)?;
    }
    for (index, run) in runs.iter().enumerate() {
        let parent_index = sql_index(index)?;
        let after = run.after.as_ref();
        if reader_dropped {
            insert_list(tx, owner_id, &owner_kind, parent_index, after, false)?;
            continue;
        }
        let mut entries = match collect_conditions(run.subrecords, None, None) {
            Ok(entries) => entries,
            Err(reason) => {
                omissions.record(
                    OmissionCategory::ConditionListUndecoded,
                    owner_id,
                    format!("{owner_kind} {owner_id:08X} condition list {index}: {reason}"),
                );
                insert_list(tx, owner_id, &owner_kind, parent_index, after, false)?;
                continue;
            }
        };
        if let Some(sections) = rejected {
            for (position, entry) in entries.iter_mut().enumerate() {
                let key = (None, run.first_condition + position);
                if let Some(&cleared) = sections.cleared_condition_links.get(&key) {
                    entry.cleared = cleared;
                }
            }
        }
        insert_conditions(
            tx,
            links,
            owner_id,
            &owner_kind,
            parent_index,
            &entries,
            omissions,
        )?;
        if links.stored.is_some() {
            remember_unresolved(tx, links, owner_id, &owner_kind, parent_index, &entries)?;
        }
        insert_list(tx, owner_id, &owner_kind, parent_index, after, true)?;
    }
    Ok(())
}

/// A row for a lost field that the rest of the record depends on: its tag without a number.
fn insert_lost_field(
    tx: &Transaction<'_>,
    owner_id: u32,
    owner_kind: &str,
    parent_index: i64,
    tag: &str,
) -> Result<()> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO condition_lists(
            owner_id, owner_kind, parent_index, after_tag, after_index, complete
        ) VALUES (?1, ?2, ?3, ?4, NULL, 0)",
    )?
    .execute(params![owner_id, owner_kind, parent_index, tag])?;
    Ok(())
}

fn insert_list(
    tx: &Transaction<'_>,
    owner_id: u32,
    owner_kind: &str,
    parent_index: i64,
    after: Option<&(String, usize)>,
    complete: bool,
) -> Result<()> {
    let after_index = after.map(|(_, index)| sql_index(*index)).transpose()?;
    tx.prepare_cached(
        "INSERT OR REPLACE INTO condition_lists(
            owner_id, owner_kind, parent_index, after_tag, after_index, complete
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        owner_id,
        owner_kind,
        parent_index,
        after.map(|(tag, _)| tag.as_str()),
        after_index,
        complete,
    ])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::gameplay_common::{ClearedConditionSlots, GAMEPLAY_COMMON_TABLES_SQL};
    use super::*;
    use rusqlite::Connection;
    use std::collections::HashMap;

    const QUEST: u32 = 0x0001_0000;
    const FACTION: u32 = 0x0002_0000;

    /// A condition with a faction parameter (`GetInFaction`, 71).
    fn in_faction(faction: u32) -> Subrecord {
        let mut ctda = vec![0; 32];
        ctda[4..8].copy_from_slice(&1.0_f32.to_le_bytes());
        ctda[8..10].copy_from_slice(&71_u16.to_le_bytes());
        ctda[12..16].copy_from_slice(&faction.to_le_bytes());
        (b"CTDA".to_vec(), ctda)
    }

    fn field(tag: &[u8; 4], data: &[u8]) -> Subrecord {
        (tag.to_vec(), data.to_vec())
    }

    fn record(form_id: u32, record_type: [u8; 4], subrecords: Vec<Subrecord>) -> RawRecord {
        RawRecord {
            form_id,
            record_type,
            flags: 0,
            subrecords,
            cell_form_id: None,
            worldspace_form_id: None,
            load_order: 0,
        }
    }

    type ListRow = (i64, Option<String>, Option<i64>, bool);
    type ConditionRow = (i64, i64, Option<i64>, Option<i64>, Option<String>);

    fn export(
        quest: &RawRecord,
        rejected: Option<&PerkRejectedSections>,
    ) -> (Vec<ListRow>, Vec<ConditionRow>, ProjectionOmissions) {
        let master = HashMap::from([(FACTION, record(FACTION, *b"FACT", Vec::new()))]);
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(GAMEPLAY_COMMON_TABLES_SQL).unwrap();
        conn.execute_batch(CONDITION_LIST_TABLES_SQL).unwrap();
        let mut omissions = ProjectionOmissions::default();
        let tx = conn.transaction().unwrap();
        ensure_subset_links(&tx).unwrap();
        // Twice, as a repeated subset export does: the second run replaces the first.
        for _ in 0..2 {
            omissions = ProjectionOmissions::default();
            delete_record(&tx, quest.form_id).unwrap();
            insert_record(&tx, &Links::new(&master), quest, rejected, &mut omissions).unwrap();
        }
        tx.commit().unwrap();
        let lists = conn
            .prepare("SELECT parent_index, after_tag, after_index, complete FROM condition_lists ORDER BY 1")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .unwrap()
            .collect::<Result<_>>()
            .unwrap();
        let conditions = conn
            .prepare("SELECT parent_index, position, param1_raw, param1_form_id, param2_string FROM record_conditions WHERE owner_kind='QUST' ORDER BY 1, 2")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
            })
            .unwrap()
            .collect::<Result<_>>()
            .unwrap();
        (lists, conditions, omissions)
    }

    fn two_stage_quest() -> RawRecord {
        record(
            QUEST,
            *b"QUST",
            vec![
                field(b"DNAM", &[0; 12]),
                in_faction(FACTION),
                in_faction(FACTION),
                field(b"CIS2", b"::Ready_var\0"),
                field(b"NEXT", &[]),
                field(b"QSDT", &[0]),
                field(b"QSDT", &[0]),
                in_faction(FACTION),
            ],
        )
    }

    #[test]
    fn every_run_becomes_a_list_that_names_the_subrecord_in_front() {
        let (lists, conditions, omissions) = export(&two_stage_quest(), None);
        assert_eq!(
            lists,
            [
                (0, Some("DNAM".to_owned()), Some(0), true),
                (1, Some("QSDT".to_owned()), Some(1), true),
            ]
        );
        let faction = Some(i64::from(FACTION));
        assert_eq!(
            conditions,
            [
                (0, 0, faction, faction, None),
                (0, 1, faction, faction, Some("::Ready_var".to_owned())),
                (1, 0, faction, faction, None),
            ]
        );
        assert!(omissions.is_empty());
    }

    #[test]
    fn an_unreadable_condition_empties_only_its_own_list() {
        let mut quest = two_stage_quest();
        quest.subrecords[2].1.truncate(28);
        let (lists, conditions, omissions) = export(&quest, None);
        assert_eq!(
            lists.iter().map(|list| list.3).collect::<Vec<_>>(),
            [false, true]
        );
        assert_eq!(conditions.iter().map(|row| row.0).collect::<Vec<_>>(), [1]);
        assert_eq!(omissions.categories["condition_list_undecoded"].count, 1);
    }

    #[test]
    fn a_field_that_the_reader_dropped_marks_every_list() {
        let rejected = PerkRejectedSections {
            top_level: true,
            ..PerkRejectedSections::default()
        };
        let (lists, conditions, _) = export(&two_stage_quest(), Some(&rejected));
        // The last one stands for a list that was lost with its place.
        assert_eq!(
            lists,
            [
                (0, Some("DNAM".to_owned()), Some(0), false),
                (1, Some("QSDT".to_owned()), Some(1), false),
                (2, None, None, false),
            ]
        );
        assert!(conditions.is_empty());
        // No condition is left, but the record had one.
        let empty = record(QUEST, *b"QUST", Vec::new());
        let (lists, _, _) = export(&empty, Some(&rejected));
        assert_eq!(lists, [(0, None, None, false)]);
        // A lost field that the stages are counted from gives its tag, without a number. The
        // conditions themselves stay known.
        let rejected = PerkRejectedSections {
            quest_fields: ["INDX".to_owned()].into(),
            ..PerkRejectedSections::default()
        };
        let (lists, conditions, _) = export(&two_stage_quest(), Some(&rejected));
        assert_eq!(
            lists.iter().map(|list| list.3).collect::<Vec<_>>(),
            [true, true, false]
        );
        assert_eq!(lists[2], (3, Some("INDX".to_owned()), None, false));
        assert!(!conditions.is_empty());
    }

    #[test]
    fn a_link_without_a_target_is_missing_and_not_zero() {
        let mut quest = two_stage_quest();
        // The first one names an absent record; the reader cleared the last one.
        quest.subrecords[1] = in_faction(0x0003_0000);
        quest.subrecords[7] = in_faction(0);
        let slots = ClearedConditionSlots {
            param1: true,
            ..ClearedConditionSlots::default()
        };
        let rejected = PerkRejectedSections {
            cleared_condition_links: std::collections::BTreeMap::from([((None, 2), slots)]),
            ..PerkRejectedSections::default()
        };
        let (lists, conditions, omissions) = export(&quest, Some(&rejected));
        assert!(lists.iter().all(|list| list.3));
        assert_eq!(
            conditions.iter().map(|row| row.2).collect::<Vec<_>>(),
            [None, Some(i64::from(FACTION)), None]
        );
        assert_eq!(omissions.categories["condition_cleared_link"].count, 2);
    }

    #[test]
    fn a_removed_field_joins_only_the_lists_on_both_sides_of_it() {
        let condition = || in_faction(FACTION);
        let gap = || field(b"ZZZZ", &[]);
        for (subrecords, removed, joined) in [
            (vec![condition(), gap(), condition()], 1, true),
            (vec![gap(), condition(), condition()], 0, false),
            (
                vec![condition(), gap(), field(b"QSDT", &[0]), condition()],
                1,
                false,
            ),
            (
                vec![condition(), field(b"CIS1", b"a\0"), condition()],
                1,
                false,
            ),
            // A text between the removed field and the next condition does not keep them apart.
            (
                vec![condition(), gap(), field(b"CIS1", b"a\0"), condition()],
                1,
                true,
            ),
            (
                vec![condition(), gap(), field(b"CIS2", b"a\0"), condition()],
                1,
                true,
            ),
            (
                vec![condition(), gap(), field(b"DNAM", &[0]), condition()],
                1,
                false,
            ),
        ] {
            assert_eq!(
                removal_joins_lists(&subrecords, |index| index == removed),
                joined
            );
        }
    }

    #[test]
    fn a_removed_field_moves_only_the_lists_next_to_it() {
        let quest = two_stage_quest();
        let moves = |subrecords: &[Subrecord], tag: &[u8]| {
            removal_moves_lists(subrecords, |index| subrecords[index].0 == tag)
        };
        // `QSDT` is in front of the second list. `NEXT` is alone between other fields.
        assert!(moves(&quest.subrecords, b"QSDT"));
        assert!(!moves(&quest.subrecords, b"NEXT"));
        assert!(!moves(&quest.subrecords, b"NAM0"));
        let between = [
            in_faction(FACTION),
            field(b"NEXT", &[]),
            in_faction(FACTION),
        ];
        assert!(moves(&between, b"NEXT"));
        // Without the field in front, the list would seem to follow the one before that.
        let unknown = [
            field(b"DNAM", &[]),
            field(b"ZZZZ", &[]),
            in_faction(FACTION),
        ];
        assert!(moves(&unknown, b"ZZZZ"));
        assert!(!moves(&unknown, b"DNAM"));
    }

    #[test]
    fn a_deleted_record_has_no_lists() {
        let mut quest = two_stage_quest();
        quest.flags = 0x20;
        let (lists, conditions, omissions) = export(&quest, None);
        assert!(lists.is_empty() && conditions.is_empty() && omissions.is_empty());
    }
}
