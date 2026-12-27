//! Condition lists of every record type except `PERK`, into `record_conditions` and
//! `condition_lists` (`docs/specs/converters/db-schema.md` section 22). Perks have their own
//! writer, because their conditions belong to numbered effects.
//!
//! A record can hold several lists, for example one per quest stage. This projection does not
//! interpret them: it cuts the record at every run of consecutive `CTDA`, `CIS1` and `CIS2`
//! subrecords and names the subrecord in front of each run.

use super::{
    gameplay_common::{
        CONDITION_REFERENCE_TARGETS, Links, condition_param_targets, insert_conditions, sql_index,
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
            *tag_counts.entry(subrecords[cursor].0.as_slice()).or_insert(0) += 1;
            cursor += 1;
            continue;
        }
        let start = cursor;
        let first_condition = ctda_count;
        let after = start.checked_sub(1).map(|prev| {
            let tag = subrecords[prev].0.as_slice();
            let same = tag_counts.get(tag).copied().unwrap_or(1) - 1;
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

/// Revalidate stored non-`PERK` condition links whose targets were deleted or changed record type
/// during a subset export.
pub(crate) fn refresh_incoming(
    tx: &Transaction<'_>,
    links: &Links<'_>,
    changed_targets: &[u32],
) -> Result<()> {
    if changed_targets.is_empty() {
        return Ok(());
    }
    let changed_set: HashSet<u32> = changed_targets.iter().copied().collect();
    let targets_json = serde_json::json!(changed_targets).to_string();
    let rows: Vec<(
        u32,
        String,
        i64,
        i64,
        u8,
        u16,
        Option<u32>,
        Option<u32>,
        Option<u32>,
        Option<u32>,
        Option<u32>,
    )> = {
        let mut stmt = tx.prepare_cached(
            "SELECT owner_id, owner_kind, parent_index, position, flags, function_index,
                    comparison_global_id, param1_raw, param1_form_id, param2_form_id, reference_id
             FROM record_conditions
             WHERE owner_kind NOT IN ('PERK', 'PERK_EFFECT')
               AND (comparison_global_id IN (SELECT value FROM json_each(?1))
                 OR param1_form_id IN (SELECT value FROM json_each(?1))
                 OR param2_form_id IN (SELECT value FROM json_each(?1))
                 OR reference_id IN (SELECT value FROM json_each(?1)))",
        )?;
        let mapped = stmt.query_map([&targets_json], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get::<_, u8>(4)?,
                row.get::<_, u16>(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
            ))
        })?;
        mapped.collect::<Result<Vec<_>>>()?
    };
    let mut clear_global = tx.prepare_cached(
        "UPDATE record_conditions SET comparison_global_id=NULL
         WHERE owner_id=?1 AND owner_kind=?2 AND parent_index=?3 AND position=?4",
    )?;
    let mut clear_param1 = tx.prepare_cached(
        "UPDATE record_conditions SET param1_raw=NULL, param1_form_id=NULL
         WHERE owner_id=?1 AND owner_kind=?2 AND parent_index=?3 AND position=?4",
    )?;
    let mut clear_param2 = tx.prepare_cached(
        "UPDATE record_conditions SET param2_raw=NULL, param2_form_id=NULL
         WHERE owner_id=?1 AND owner_kind=?2 AND parent_index=?3 AND position=?4",
    )?;
    let mut clear_ref = tx.prepare_cached(
        "UPDATE record_conditions SET reference_id=NULL
         WHERE owner_id=?1 AND owner_kind=?2 AND parent_index=?3 AND position=?4",
    )?;
    for (
        owner_id,
        owner_kind,
        parent_index,
        position,
        flags,
        function_index,
        comparison_global_id,
        param1_raw,
        param1_form_id,
        param2_form_id,
        reference_id,
    ) in rows
    {
        let mut ctda = [0u8; 16];
        ctda[0] = flags;
        ctda[8..10].copy_from_slice(&function_index.to_le_bytes());
        ctda[12..16].copy_from_slice(&param1_raw.unwrap_or(0).to_le_bytes());
        let (first_kind, second_kind) = parameter_kinds(&ctda);
        if let Some(id) = comparison_global_id
            && changed_set.contains(&id)
            && links.resolve(Some(id), &[b"GLOB"]).is_none()
        {
            clear_global.execute(params![owner_id, &owner_kind, parent_index, position])?;
        }
        if let Some(id) = param1_form_id
            && changed_set.contains(&id)
            && condition_param_targets(first_kind)
                .is_some_and(|targets| links.resolve(Some(id), targets).is_none())
        {
            clear_param1.execute(params![owner_id, &owner_kind, parent_index, position])?;
        }
        if let Some(id) = param2_form_id
            && changed_set.contains(&id)
            && condition_param_targets(second_kind)
                .is_some_and(|targets| links.resolve(Some(id), targets).is_none())
        {
            clear_param2.execute(params![owner_id, &owner_kind, parent_index, position])?;
        }
        if let Some(id) = reference_id
            && changed_set.contains(&id)
            && links.resolve(Some(id), CONDITION_REFERENCE_TARGETS).is_none()
        {
            clear_ref.execute(params![owner_id, &owner_kind, parent_index, position])?;
        }
    }
    Ok(())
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
        if runs.is_empty() {
            return insert_list(tx, owner_id, &owner_kind, 0, None, false);
        }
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
        insert_list(tx, owner_id, &owner_kind, parent_index, after, true)?;
    }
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
        // Twice, as a repeated subset export does: the second run replaces the first.
        for _ in 0..2 {
            omissions = ProjectionOmissions::default();
            delete_record(&tx, quest.form_id).unwrap();
            insert_record(
                &tx,
                &Links::new(&master),
                quest,
                rejected,
                &mut omissions,
            )
            .unwrap();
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
        assert_eq!(
            lists.iter().map(|list| list.3).collect::<Vec<_>>(),
            [false, false]
        );
        assert!(conditions.is_empty());
        // No condition is left, but the record had one.
        let empty = record(QUEST, *b"QUST", Vec::new());
        let (lists, _, _) = export(&empty, Some(&rejected));
        assert_eq!(lists, [(0, None, None, false)]);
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
    fn a_deleted_record_has_no_lists() {
        let mut quest = two_stage_quest();
        quest.flags = 0x20;
        let (lists, conditions, omissions) = export(&quest, None);
        assert!(lists.is_empty() && conditions.is_empty() && omissions.is_empty());
    }
}
