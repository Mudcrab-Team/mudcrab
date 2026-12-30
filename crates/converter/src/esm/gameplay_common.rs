//! Shared gameplay projection helpers and normalized condition storage (#599).
//!
//! Projected from the canonical winning records so both the legacy and in-house
//! readers produce identical rows (`docs/specs/converters/db-schema.md`).

use super::{
    projection_omissions::{OmissionCategory, ProjectionOmissions},
    records::RawRecord,
};
use crate::records::deciders::conditions::parameter_kinds;
use rusqlite::{Result, Transaction, params};
use std::{cell::RefCell, collections::HashMap};

/// Record types a `RunOn::Reference` (`run_on == 2`) condition reference may name.
pub(crate) const CONDITION_REFERENCE_TARGETS: &[&[u8; 4]] = &[
    b"PLYR", b"ACHR", b"REFR", b"PGRE", b"PHZD", b"PMIS", b"PARW", b"PBAR", b"PBEA", b"PCON",
    b"PFLA",
];

/// Tables owned by this module. A complete snapshot drops and recreates them.
pub(crate) const GAMEPLAY_COMMON_TABLES: [&str; 1] = ["record_conditions"];

/// DDL for shared condition storage; `create_tables` executes this.
pub(crate) const GAMEPLAY_COMMON_TABLES_SQL: &str = "
CREATE TABLE IF NOT EXISTS record_conditions (
    owner_id INTEGER NOT NULL,
    owner_kind TEXT NOT NULL,
    parent_index INTEGER NOT NULL,
    condition_tab INTEGER,
    position INTEGER NOT NULL,
    operator INTEGER NOT NULL,
    flags INTEGER NOT NULL,
    comparison_value REAL,
    comparison_global_id INTEGER,
    function_index INTEGER NOT NULL,
    param1_raw INTEGER,
    param1_form_id INTEGER,
    param2_raw INTEGER,
    param2_form_id INTEGER,
    run_on INTEGER NOT NULL,
    reference_id INTEGER,
    param3 INTEGER NOT NULL,
    param1_string TEXT,
    param2_string TEXT,
    PRIMARY KEY (owner_id, owner_kind, parent_index, position)
);
CREATE INDEX IF NOT EXISTS idx_record_conditions_owner ON record_conditions(owner_id, owner_kind);
";

/// Target-checked FormID resolver matching the in-house schema's link-retention rules.
pub(crate) struct Links<'a> {
    pub(crate) master: &'a HashMap<u32, RawRecord>,
    /// Database transaction for subset exports (`order.is_none()`), where unchanged targets
    /// live in the `records` table instead of `master`.
    pub(crate) stored: Option<&'a Transaction<'a>>,
    /// Whether a placement in `master` has a usable place. Reading that scans the whole record, and
    /// many conditions can name the same placement.
    available: RefCell<HashMap<u32, bool>>,
}

enum TargetState {
    Live([u8; 4]),
    Deleted,
    Hardcoded,
    Absent,
}

impl<'a> Links<'a> {
    pub(crate) fn new(master: &'a HashMap<u32, RawRecord>) -> Self {
        Self {
            master,
            stored: None,
            available: RefCell::default(),
        }
    }

    pub(crate) fn with_stored(
        master: &'a HashMap<u32, RawRecord>,
        stored: Option<&'a Transaction<'a>>,
    ) -> Self {
        Self {
            master,
            stored,
            available: RefCell::default(),
        }
    }

    fn is_available(&self, id: u32, record: &RawRecord) -> bool {
        *self
            .available
            .borrow_mut()
            .entry(id)
            .or_insert_with(|| super::exporter::is_available(record))
    }

    fn target_state(&self, id: u32) -> TargetState {
        if let Some(record) = self.master.get(&id) {
            // A placement without a usable place gets no row, so a later export finds none either.
            return if record.is_deleted() || !self.is_available(id, record) {
                TargetState::Deleted
            } else {
                TargetState::Live(record.record_type)
            };
        }
        if let Some(tx) = self.stored
            && let Ok((kind, placed, deleted, placement_deleted)) = tx
                .prepare_cached(
                    "SELECT (SELECT record_type FROM records WHERE form_id=?1),
                            EXISTS(SELECT 1 FROM [references] WHERE id=?1),
                            EXISTS(SELECT 1 FROM subset_nonplacement_deletions WHERE form_id=?1),
                            EXISTS(SELECT 1 FROM subset_placement_deletions WHERE form_id=?1)
                            OR (EXISTS(SELECT 1 FROM formid_map WHERE form_id=?1)
                                AND NOT EXISTS(SELECT 1 FROM records WHERE form_id=?1)
                                AND NOT EXISTS(SELECT 1 FROM [references] WHERE id=?1))",
                )
                .and_then(|mut stmt| {
                    stmt.query_row([id], |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, bool>(1)?,
                            row.get::<_, bool>(2)?,
                            row.get::<_, bool>(3)?,
                        ))
                    })
                })
        {
            if deleted || placement_deleted {
                return TargetState::Deleted;
            }
            if let Some(kind) = kind {
                if let Ok(signature) = <[u8; 4]>::try_from(kind.as_bytes()) {
                    if placed || !super::is_placed_record_type(&signature) {
                        return TargetState::Live(signature);
                    }
                    return TargetState::Deleted;
                }
            } else if placed {
                return TargetState::Live(*b"REFR");
            }
        }
        if id < 0x800 {
            TargetState::Hardcoded
        } else {
            TargetState::Absent
        }
    }

    /// Keep a non-zero FormID when it names an existing non-deleted record of an allowed type,
    /// or when it is a hardcoded engine ID (`< 0x800`, e.g. `0x14` for the player) with no
    /// overriding plugin record.
    pub(crate) fn resolve(&self, id: Option<u32>, targets: &[&[u8; 4]]) -> Option<u32> {
        id.filter(|&id| {
            id != 0
                && match self.target_state(id) {
                    TargetState::Live(kind) => {
                        targets.contains(&b"ANY_") || targets.contains(&&kind)
                    }
                    TargetState::Hardcoded => true,
                    TargetState::Deleted | TargetState::Absent => false,
                }
        })
    }
    /// Explain why a non-zero FormID failed `resolve`, for bounded warning diagnostics.
    pub(crate) fn mismatch_reason(&self, id: u32, targets: &[&[u8; 4]]) -> Option<String> {
        if id == 0 || self.resolve(Some(id), targets).is_some() {
            return None;
        }
        Some(match self.target_state(id) {
            TargetState::Deleted => "references a deleted record".to_owned(),
            TargetState::Live(kind) => format!(
                "has wrong record type {} (expected {})",
                String::from_utf8_lossy(&kind),
                targets
                    .iter()
                    .map(|tag| String::from_utf8_lossy(*tag))
                    .collect::<Vec<_>>()
                    .join("|")
            ),
            TargetState::Absent | TargetState::Hardcoded => {
                "references an absent record".to_owned()
            }
        })
    }
}
/// Decode a NUL-terminated subrecord string as UTF-8 with Windows-1252 fallback.
///
/// The in-house frontend stores UTF-8 in `canonical_bytes`, whereas the legacy frontend leaves
/// Windows-1252 bytes in non-localized subrecords (`EDID`, `EPFD` text, `CIS1`, `CIS2`).
pub(crate) fn decode_subrecord_text(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    let slice = &bytes[..end];
    match std::str::from_utf8(slice) {
        Ok(text) => text.to_owned(),
        Err(_) => crate::records::decode_text(slice),
    }
}

/// Allowed target record signatures for every `form_id` condition parameter alternative in
/// `crates/converter/src/records/families/conditions.json`.
pub(crate) fn condition_param_targets(kind: &str) -> Option<&'static [&'static [u8; 4]]> {
    const EQUP: &[&[u8; 4]] = &[b"EQUP"];
    const REFR: &[&[u8; 4]] = &[
        b"PLYR", b"ACHR", b"REFR", b"PGRE", b"PHZD", b"PMIS", b"PARW", b"PBAR", b"PBEA", b"PCON",
        b"PFLA",
    ];
    const INVENTORY: &[&[u8; 4]] = &[
        b"ARMO", b"BOOK", b"MISC", b"WEAP", b"AMMO", b"KEYM", b"ALCH", b"SCRL", b"SLGM", b"INGR",
        b"FLST", b"LIGH", b"LVLI", b"COBJ",
    ];
    const ACTOR: &[&[u8; 4]] = &[b"PLYR", b"ACHR", b"REFR"];
    const VTYP: &[&[u8; 4]] = &[b"VTYP", b"FLST"];
    const IDLE: &[&[u8; 4]] = &[b"IDLE"];
    const FLST: &[&[u8; 4]] = &[b"FLST"];
    const QUST: &[&[u8; 4]] = &[b"QUST"];
    const FACT: &[&[u8; 4]] = &[b"FACT"];
    const CELL: &[&[u8; 4]] = &[b"CELL"];
    const CLAS: &[&[u8; 4]] = &[b"CLAS"];
    const RACE: &[&[u8; 4]] = &[b"RACE"];
    const NPC: &[&[u8; 4]] = &[b"NPC_"];
    const GLOB: &[&[u8; 4]] = &[b"GLOB"];
    const WTHR: &[&[u8; 4]] = &[b"WTHR"];
    const PACK: &[&[u8; 4]] = &[b"PACK"];
    const ECZN: &[&[u8; 4]] = &[b"ECZN"];
    const PERK: &[&[u8; 4]] = &[b"PERK"];
    const OWNER: &[&[u8; 4]] = &[b"FACT", b"NPC_"];
    const FURN: &[&[u8; 4]] = &[b"FURN", b"FLST"];
    const MAGIC_ITEM: &[&[u8; 4]] = &[b"SPEL", b"ENCH", b"ALCH", b"INGR", b"SCRL"];
    const MGEF: &[&[u8; 4]] = &[b"MGEF"];
    const WRLD: &[&[u8; 4]] = &[b"WRLD", b"FLST"];
    const BASE_OBJECT: &[&[u8; 4]] = &[
        b"NPC_", b"PROJ", b"TREE", b"SOUN", b"ACTI", b"DOOR", b"STAT", b"FURN", b"CONT", b"ARMO",
        b"AMMO", b"MISC", b"WEAP", b"BOOK", b"KEYM", b"ALCH", b"LIGH", b"GRAS", b"ASPC", b"IDLM",
        b"ARMA", b"MSTT", b"TACT", b"LVLI", b"LVSP", b"SPEL", b"SCRL", b"SHOU", b"SLGM", b"ENCH",
        b"FLOR", b"HAZD", b"FLST",
    ];
    const REGN: &[&[u8; 4]] = &[b"REGN"];
    const KYWD: &[&[u8; 4]] = &[b"KYWD"];
    const SHOU: &[&[u8; 4]] = &[b"SHOU"];
    const LCTN: &[&[u8; 4]] = &[b"LCTN"];
    const LCRT: &[&[u8; 4]] = &[b"LCRT"];
    const ASTP: &[&[u8; 4]] = &[b"ASTP"];
    const SCEN: &[&[u8; 4]] = &[b"SCEN"];
    const ANY: &[&[u8; 4]] = &[b"ANY_"];
    const KNOWABLE: &[&[u8; 4]] = &[b"MGEF", b"WOOP", b"ENCH"];
    const WEAP: &[&[u8; 4]] = &[b"WEAP"];
    const SPEL: &[&[u8; 4]] = &[b"SPEL"];

    Some(match kind {
        "equip_type" => EQUP,
        "object_reference" => REFR,
        "inventory_object" => INVENTORY,
        "actor" => ACTOR,
        "voice_type" => VTYP,
        "idle" => IDLE,
        "form_list" | "vats_weapon_list" | "vats_target_list" | "vats_critical_effect_list" => FLST,
        "quest" => QUST,
        "faction" | "optional_faction" => FACT,
        "cell" => CELL,
        "class" => CLAS,
        "race" => RACE,
        "actor_base" | "vats_target" => NPC,
        "global" => GLOB,
        "weather" => WTHR,
        "package" => PACK,
        "encounter_zone" => ECZN,
        "perk" => PERK,
        "owner" => OWNER,
        "furniture" => FURN,
        "magic_item" => MAGIC_ITEM,
        "magic_effect" => MGEF,
        "worldspace" => WRLD,
        "base_object" => BASE_OBJECT,
        "region" => REGN,
        "keyword" => KYWD,
        "shout" => SHOU,
        "location" => LCTN,
        "ref_type" => LCRT,
        "association_type" => ASTP,
        "scene" => SCEN,
        "event_data" => ANY,
        "knowable" => KNOWABLE,
        "vats_weapon" => WEAP,
        "vats_critical_effect" => SPEL,
        _ => return None,
    })
}

/// Resolve the effective parameter kinds for a 32-byte `CTDA`, delegating to
/// `crates/converter/src/records/deciders/conditions.rs`.
pub(crate) fn condition_param_kinds(ctda: &[u8]) -> (&'static str, &'static str) {
    parameter_kinds(ctda)
}

/// Link slots inside a 32-byte `CTDA` subrecord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConditionLinkSlot {
    ComparisonGlobal,
    Param1,
    Param2,
    Reference,
}

pub(crate) struct ConditionLinkDescriptor {
    pub(crate) offset: usize,
    pub(crate) slot: ConditionLinkSlot,
    pub(crate) label: &'static str,
    pub(crate) targets: &'static [&'static [u8; 4]],
}

/// Byte offsets, slots, labels, and allowed target record types for FormID fields inside a 32-byte `CTDA`.
pub(crate) fn condition_link_slots(ctda: &[u8]) -> Vec<ConditionLinkDescriptor> {
    const GLOB: &[&[u8; 4]] = &[b"GLOB"];
    const REFR: &[&[u8; 4]] = &[
        b"PLYR", b"ACHR", b"REFR", b"PGRE", b"PHZD", b"PMIS", b"PARW", b"PBAR", b"PBEA", b"PCON",
        b"PFLA",
    ];
    if ctda.len() != 32 {
        return Vec::new();
    }
    let mut slots = Vec::new();
    if ctda[0] & 0x04 != 0 {
        slots.push(ConditionLinkDescriptor {
            offset: 4,
            slot: ConditionLinkSlot::ComparisonGlobal,
            label: "comparison_global",
            targets: GLOB,
        });
    }
    let (first, second) = condition_param_kinds(ctda);
    if let Some(targets) = condition_param_targets(first) {
        slots.push(ConditionLinkDescriptor {
            offset: 12,
            slot: ConditionLinkSlot::Param1,
            label: "param1",
            targets,
        });
    }
    if let Some(targets) = condition_param_targets(second) {
        slots.push(ConditionLinkDescriptor {
            offset: 16,
            slot: ConditionLinkSlot::Param2,
            label: "param2",
            targets,
        });
    }
    if u32::from_le_bytes([ctda[20], ctda[21], ctda[22], ctda[23]]) == 2 {
        slots.push(ConditionLinkDescriptor {
            offset: 24,
            slot: ConditionLinkSlot::Reference,
            label: "reference",
            targets: REFR,
        });
    }
    slots
}

/// Byte offsets of FormID fields inside a 32-byte `CTDA` subrecord, for legacy remapping parity.
pub(crate) fn condition_link_offsets(ctda: &[u8]) -> Vec<usize> {
    condition_link_slots(ctda)
        .into_iter()
        .map(|entry| entry.offset)
        .collect()
}

/// Link slots inside one 32-byte `CTDA` whose authored non-zero FormID was cleared to zero
/// by a reader pass before projection.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClearedConditionSlots {
    pub(crate) comparison_global: bool,
    pub(crate) param1: bool,
    pub(crate) param2: bool,
    pub(crate) reference: bool,
}

impl ClearedConditionSlots {
    pub(crate) fn mark_slot(&mut self, slot: ConditionLinkSlot) {
        match slot {
            ConditionLinkSlot::ComparisonGlobal => self.comparison_global = true,
            ConditionLinkSlot::Param1 => self.param1 = true,
            ConditionLinkSlot::Param2 => self.param2 = true,
            ConditionLinkSlot::Reference => self.reference = true,
        }
    }
}

/// A decoded condition paired with its optional `PRKC` tab and `CIS1`/`CIS2` strings.
pub(crate) struct ConditionEntry<'a> {
    pub(crate) condition_tab: Option<i8>,
    pub(crate) ctda: &'a [u8],
    pub(crate) param1_string: Option<String>,
    pub(crate) param2_string: Option<String>,
    pub(crate) cleared: ClearedConditionSlots,
}

struct ConditionParam<'a> {
    owner_kind: &'a str,
    owner_id: u32,
    position: usize,
    slot: &'a str,
    raw: u32,
    kind: &'a str,
    reader_cleared: bool,
}

/// Perk links keep their own category, because other perk fields count there too.
pub(super) fn cleared_link_category(owner_kind: &str) -> OmissionCategory {
    match owner_kind {
        "PERK" | "PERK_EFFECT" => OmissionCategory::PerkClearedLink,
        _ => OmissionCategory::ConditionClearedLink,
    }
}

fn resolve_condition_param(
    links: &Links<'_>,
    param: ConditionParam<'_>,
    omissions: &mut ProjectionOmissions,
) -> (Option<u32>, Option<u32>) {
    match condition_param_targets(param.kind) {
        Some(targets) => {
            if param.reader_cleared && param.raw == 0 {
                omissions.record(
                    cleared_link_category(param.owner_kind),
                    param.owner_id,
                    format!(
                        "{} {:08X} CTDA[{}] {} target cleared by reader",
                        param.owner_kind, param.owner_id, param.position, param.slot
                    ),
                );
                return (None, None);
            }
            if param.raw == 0 {
                return (Some(0), None);
            }
            match links.resolve(Some(param.raw), targets) {
                Some(id) => (Some(id), Some(id)),
                None => {
                    let reason = links
                        .mismatch_reason(param.raw, targets)
                        .unwrap_or_else(|| "could not be resolved".to_owned());
                    omissions.record(
                        cleared_link_category(param.owner_kind),
                        param.owner_id,
                        format!(
                            "{} {:08X} CTDA[{}] {} target {:08X} {reason}",
                            param.owner_kind, param.owner_id, param.position, param.slot, param.raw
                        ),
                    );
                    (None, None)
                }
            }
        }
        None => (Some(param.raw), None),
    }
}

/// Convert a `usize` ordinal into a SQLite `INTEGER` without lossy wrapping.
pub(crate) fn sql_index(index: usize) -> Result<i64> {
    i64::try_from(index).map_err(|_| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
            "index exceeds SQLite INTEGER range",
        )))
    })
}

/// Write a slice of decoded conditions into `record_conditions`.
pub(crate) fn insert_conditions(
    tx: &Transaction<'_>,
    links: &Links<'_>,
    owner_id: u32,
    owner_kind: &str,
    parent_index: i64,
    entries: &[ConditionEntry<'_>],
    omissions: &mut ProjectionOmissions,
) -> Result<()> {
    tx.prepare_cached(
        "DELETE FROM record_conditions WHERE owner_id=?1 AND owner_kind=?2 AND parent_index=?3",
    )?
    .execute(params![owner_id, owner_kind, parent_index])?;
    if entries.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO record_conditions(
            owner_id, owner_kind, parent_index, condition_tab, position,
            operator, flags, comparison_value, comparison_global_id,
            function_index, param1_raw, param1_form_id, param2_raw, param2_form_id,
            run_on, reference_id, param3, param1_string, param2_string
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
    )?;
    for (position, entry) in entries.iter().enumerate() {
        let ctda = entry.ctda;
        debug_assert_eq!(ctda.len(), 32);
        let raw_flags = ctda[0];
        let operator = (raw_flags >> 5) & 0x07;
        let flags = raw_flags & 0x1F;
        let comparison_word = u32::from_le_bytes([ctda[4], ctda[5], ctda[6], ctda[7]]);
        let (comparison_value, comparison_global_id) = if flags & 0x04 != 0 {
            let resolved = if entry.cleared.comparison_global && comparison_word == 0 {
                omissions.record(
                    cleared_link_category(owner_kind),
                    owner_id,
                    format!(
                        "{owner_kind} {owner_id:08X} CTDA[{position}] comparison_global target cleared by reader"
                    ),
                );
                None
            } else {
                let resolved = links.resolve(Some(comparison_word), &[b"GLOB"]);
                if resolved.is_none()
                    && let Some(reason) = links.mismatch_reason(comparison_word, &[b"GLOB"])
                {
                    omissions.record(
                        cleared_link_category(owner_kind),
                        owner_id,
                        format!(
                            "{owner_kind} {owner_id:08X} CTDA[{position}] comparison_global target {comparison_word:08X} {reason}"
                        ),
                    );
                }
                resolved
            };
            (None, resolved)
        } else {
            let value = f32::from_bits(comparison_word);
            (value.is_finite().then_some(f64::from(value)), None)
        };
        let function_index = u16::from_le_bytes([ctda[8], ctda[9]]);
        let (first_kind, second_kind) = condition_param_kinds(ctda);
        let (param1_raw, param1_form_id) = resolve_condition_param(
            links,
            ConditionParam {
                owner_kind,
                owner_id,
                position,
                slot: "param1",
                raw: u32::from_le_bytes([ctda[12], ctda[13], ctda[14], ctda[15]]),
                kind: first_kind,
                reader_cleared: entry.cleared.param1,
            },
            omissions,
        );
        let (param2_raw, param2_form_id) = resolve_condition_param(
            links,
            ConditionParam {
                owner_kind,
                owner_id,
                position,
                slot: "param2",
                raw: u32::from_le_bytes([ctda[16], ctda[17], ctda[18], ctda[19]]),
                kind: second_kind,
                reader_cleared: entry.cleared.param2,
            },
            omissions,
        );
        let run_on = u32::from_le_bytes([ctda[20], ctda[21], ctda[22], ctda[23]]);
        let reference_raw = u32::from_le_bytes([ctda[24], ctda[25], ctda[26], ctda[27]]);
        let reference_id = if run_on == 2 {
            if entry.cleared.reference && reference_raw == 0 {
                omissions.record(
                    cleared_link_category(owner_kind),
                    owner_id,
                    format!(
                        "{owner_kind} {owner_id:08X} CTDA[{position}] reference target cleared by reader"
                    ),
                );
                None
            } else {
                const REFR_TARGETS: &[&[u8; 4]] = CONDITION_REFERENCE_TARGETS;
                let resolved = links.resolve(Some(reference_raw), REFR_TARGETS);
                if resolved.is_none()
                    && let Some(reason) = links.mismatch_reason(reference_raw, REFR_TARGETS)
                {
                    omissions.record(
                        cleared_link_category(owner_kind),
                        owner_id,
                        format!(
                            "{owner_kind} {owner_id:08X} CTDA[{position}] reference target {reference_raw:08X} {reason}"
                        ),
                    );
                }
                resolved
            }
        } else {
            None
        };
        let param3 = i32::from_le_bytes([ctda[28], ctda[29], ctda[30], ctda[31]]);
        stmt.execute(params![
            owner_id,
            owner_kind,
            parent_index,
            entry.condition_tab.map(i64::from),
            sql_index(position)?,
            i64::from(operator),
            i64::from(flags),
            comparison_value,
            comparison_global_id,
            i64::from(function_index),
            param1_raw.map(i64::from),
            param1_form_id,
            param2_raw.map(i64::from),
            param2_form_id,
            i64::from(run_on),
            reference_id,
            i64::from(param3),
            entry.param1_string.as_deref(),
            entry.param2_string.as_deref(),
        ])?;
    }
    Ok(())
}
