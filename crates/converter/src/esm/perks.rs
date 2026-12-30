//! Perk and entry-point projections (`PERK`) into `perks`, `perk_effects`,
//! `perk_entry_points`, and `record_conditions` (#599).
//!
//! Projected from canonical winning records so the legacy and in-house frontends publish
//! identical rows (`docs/specs/converters/db-schema.md`).

use super::{
    extractors::SubrecordView,
    gameplay_common::{
        ClearedConditionSlots, ConditionEntry, Links, condition_link_offsets, condition_link_slots,
        decode_subrecord_text, insert_conditions, sql_index,
    },
    projection_omissions::{OmissionCategory, ProjectionOmissions},
    records::RawRecord,
};
use rusqlite::{OptionalExtension, Result, Transaction, params};
use std::collections::{BTreeMap, BTreeSet};

/// Tables owned by this module. A complete export drops and recreates them.
pub(crate) const PERK_TABLES: [&str; 3] = ["perks", "perk_effects", "perk_entry_points"];

/// DDL for perk tables and lookup indexes; `create_tables` runs this.
pub(crate) const PERK_TABLES_SQL: &str = "
CREATE TABLE IF NOT EXISTS perks (
    id INTEGER PRIMARY KEY,
    editor_id TEXT,
    full_name TEXT,
    description TEXT,
    large_icon TEXT,
    small_icon TEXT,
    is_trait INTEGER,
    level INTEGER,
    rank_count INTEGER,
    playable INTEGER,
    hidden INTEGER,
    next_perk_id INTEGER,
    conditions_complete INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_perks_editor_id ON perks(editor_id);
CREATE TABLE IF NOT EXISTS perk_effects (
    perk_id INTEGER NOT NULL,
    effect_index INTEGER NOT NULL,
    effect_type INTEGER NOT NULL,
    rank INTEGER NOT NULL,
    priority INTEGER NOT NULL,
    quest_id INTEGER,
    quest_stage INTEGER,
    ability_spell_id INTEGER,
    PRIMARY KEY (perk_id, effect_index)
);
CREATE TABLE IF NOT EXISTS perk_entry_points (
    perk_id INTEGER NOT NULL,
    effect_index INTEGER NOT NULL,
    entry_point INTEGER NOT NULL,
    function INTEGER NOT NULL,
    condition_tab_count INTEGER NOT NULL,
    parameter_type INTEGER,
    button_label TEXT,
    script_flags INTEGER,
    fragment_index INTEGER,
    value_float_1 REAL,
    value_float_2 REAL,
    actor_value INTEGER,
    target_form_id INTEGER,
    value_text TEXT,
    PRIMARY KEY (perk_id, effect_index)
);
CREATE INDEX IF NOT EXISTS idx_perk_entry_points_entry_point ON perk_entry_points(entry_point);
";

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        *bytes.get(offset..offset + 4)?.first_chunk::<4>()?,
    ))
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        *bytes.get(offset..offset + 2)?.first_chunk::<2>()?,
    ))
}

fn f32_at(bytes: &[u8], offset: usize) -> Option<f32> {
    let value = f32::from_le_bytes(*bytes.get(offset..offset + 4)?.first_chunk::<4>()?);
    value.is_finite().then_some(value)
}

/// Decode Skyrim's `EPFD[0..4]` actor-value `f32` into its semantic integer actor-value ID
/// (rejecting non-integral values so modded fractional floats are reported as undecodable).
fn actor_value_id_from_f32(value: f32) -> Option<i64> {
    let exact = f64::from(value);
    if !(exact.is_finite() && exact.fract() == 0.0 && exact >= 0.0 && exact <= f64::from(i32::MAX))
    {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "integral finite f32 is already bounds-checked to 0..=i32::MAX"
    )]
    Some(exact as i64)
}

type Subrecord = (Vec<u8>, Vec<u8>);
type PerkSections<'a> = (&'a [Subrecord], Vec<&'a [Subrecord]>);

/// Reader-dropped fields and reader-cleared authored links within a winning `PERK`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PerkRejectedSections {
    /// True if top-level condition fields before the first `PRKE` were rejected.
    pub(crate) top_level: bool,
    /// Tags of lost `QUST` fields that say how the quest starts, or which stage, objective or alias
    /// a field belongs to. Empty text stands for a payload that was cut inside a tag.
    pub(crate) quest_fields: BTreeSet<String>,
    /// Source `effect_index` values whose effect subrecords had a reader-level rejection.
    pub(crate) effect_indices: BTreeSet<usize>,
    /// Source `effect_index` for each surviving canonical `PRKE` block when an earlier invalid
    /// `PRKE` header was omitted by the in-house decoder.
    pub(crate) canonical_effect_indices: Vec<usize>,
    /// True when an authored non-zero `NNAM` (`next_perk_id`) link was cleared to zero by the reader.
    pub(crate) cleared_next_perk: bool,
    /// Source `effect_index` values whose authored non-zero quest/ability `DATA` link was cleared.
    pub(crate) cleared_effect_links: BTreeSet<usize>,
    /// Cleared authored non-zero `CTDA` link slots keyed by `(section, ctda_index)`:
    /// `section = None` for top-level conditions, `Some(effect_index)` for an effect's conditions.
    pub(crate) cleared_condition_links: BTreeMap<(Option<usize>, usize), ClearedConditionSlots>,
}

impl PerkRejectedSections {
    pub(crate) fn is_empty(&self) -> bool {
        !self.top_level
            && self.quest_fields.is_empty()
            && self.effect_indices.is_empty()
            && self.canonical_effect_indices.is_empty()
            && !self.cleared_next_perk
            && self.cleared_effect_links.is_empty()
            && self.cleared_condition_links.is_empty()
    }

    pub(crate) fn effect_index_for_canonical(&self, canonical_index: usize) -> usize {
        self.canonical_effect_indices
            .get(canonical_index)
            .copied()
            .unwrap_or(canonical_index)
    }
}

/// Partition `items` into top-level entries (before the first `PRKE`) and one slice per
/// `PRKE`..`PRKF` effect block.
fn split_sections<T>(items: &[T], tag_of: impl Fn(&T) -> &[u8]) -> (&[T], Vec<&[T]>) {
    let first_prke = items.iter().position(|item| tag_of(item) == b"PRKE");
    let Some(start) = first_prke else {
        return (items, Vec::new());
    };
    let top = &items[..start];
    let mut effects = Vec::new();
    let mut cursor = start;
    while cursor < items.len() {
        if tag_of(&items[cursor]) != b"PRKE" {
            cursor += 1;
            continue;
        }
        let mut end = cursor + 1;
        while end < items.len() {
            let tag = tag_of(&items[end]);
            if tag == b"PRKF" {
                end += 1;
                break;
            }
            if tag == b"PRKE" {
                break;
            }
            end += 1;
        }
        effects.push(&items[cursor..end]);
        cursor = end;
    }
    (top, effects)
}

fn split_perk_sections(subrecords: &[Subrecord]) -> PerkSections<'_> {
    split_sections(subrecords, |(tag, _)| tag.as_slice())
}

type RawSubrecord<'a> = ([u8; 4], &'a [u8]);

/// Frame uncompressed `raw_payload` subrecord `(tag, bytes)` slices (`XXXX`-aware) plus any
/// truncated trailing tag whose declared payload ran past `payload.len()`.
pub(crate) fn extract_raw_subrecords(
    payload: &[u8],
) -> (Vec<RawSubrecord<'_>>, Option<[u8; 4]>, bool) {
    let mut pos = 0;
    let mut subrecords = Vec::new();
    let mut extended: Option<usize> = None;
    let mut truncated_tag: Option<[u8; 4]> = None;
    let mut complete = true;
    while pos < payload.len() {
        if payload.len() - pos < 6 {
            if payload.len() - pos >= 4 {
                truncated_tag = Some([
                    payload[pos],
                    payload[pos + 1],
                    payload[pos + 2],
                    payload[pos + 3],
                ]);
            }
            complete = false;
            break;
        }
        let tag = [
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ];
        let short = usize::from(u16::from_le_bytes([payload[pos + 4], payload[pos + 5]]));
        pos += 6;
        if tag == *b"XXXX" {
            if short != 4 || payload.len() - pos < 4 || extended.is_some() {
                complete = false;
                break;
            }
            let Ok(size) = usize::try_from(u32::from_le_bytes([
                payload[pos],
                payload[pos + 1],
                payload[pos + 2],
                payload[pos + 3],
            ])) else {
                complete = false;
                break;
            };
            extended = Some(size);
            pos += 4;
            continue;
        }
        let size = extended.take().unwrap_or(short);
        if payload.len() - pos < size {
            truncated_tag = Some(tag);
            complete = false;
            break;
        }
        subrecords.push((tag, &payload[pos..pos + size]));
        pos += size;
    }
    if extended.is_some() {
        complete = false;
    }
    (subrecords, truncated_tag, complete)
}

fn count_raw_tag(subs: &[RawSubrecord<'_>], needle: &[u8; 4]) -> usize {
    subs.iter().filter(|(tag, _)| tag == needle).count()
}

fn count_subrecord_tag(subs: &[Subrecord], needle: &[u8; 4]) -> usize {
    subs.iter()
        .filter(|(tag, _)| tag.as_slice() == needle)
        .count()
}

fn block_epft_epfd<'a, T>(
    block: &'a [T],
    tag_of: impl Fn(&T) -> &[u8],
    data_of: impl Fn(&'a T) -> &'a [u8],
) -> (Option<&'a [u8]>, Option<&'a [u8]>) {
    let mut epft = None;
    let mut epfd = None;
    for item in block.get(1..).unwrap_or(&[]) {
        let tag = tag_of(item);
        if tag == b"EPFT" && epfd.is_none() {
            epft = Some(data_of(item));
        } else if tag == b"EPFD" && epfd.is_none() {
            epfd = Some(data_of(item));
        }
    }
    (epft, epfd)
}

fn has_zero_ctda_link(ctda: &[u8]) -> bool {
    ctda.len() == 32
        && condition_link_offsets(ctda)
            .into_iter()
            .any(|offset| u32_at(ctda, offset) == Some(0))
}

/// Returns true if any link-valued slot in `canonical` holds a four-byte zero word and therefore
/// may have been cleared from a non-zero authored FormID by the in-house link pass.
pub(crate) fn has_zero_link_slot(canonical: &RawRecord) -> bool {
    let (top, blocks) = split_perk_sections(&canonical.subrecords);
    if top.iter().any(|(tag, data)| {
        (tag.as_slice() == b"NNAM" && data.as_slice() == [0, 0, 0, 0])
            || (tag.as_slice() == b"CTDA" && has_zero_ctda_link(data))
    }) {
        return true;
    }
    blocks.into_iter().any(|block| {
        let effect_type = block
            .first()
            .filter(|(tag, bytes)| tag.as_slice() == b"PRKE" && bytes.len() == 3)
            .map(|(_, bytes)| bytes[0]);
        let has_zero_data_link = matches!(effect_type, Some(0 | 1))
            && first_block_subrecord(block, b"DATA").is_some_and(|bytes| {
                ((effect_type == Some(0) && bytes.len() == 8)
                    || (effect_type == Some(1) && bytes.len() == 4))
                    && u32_at(bytes, 0) == Some(0)
            });
        let (epft, epfd) = block_epft_epfd(block, |(tag, _)| tag.as_slice(), |(_, b)| b.as_slice());
        let has_zero_epfd = matches!(epft, Some([3..=5])) && epfd == Some([0, 0, 0, 0].as_slice());
        let has_zero_ctda = block
            .iter()
            .any(|(tag, data)| tag.as_slice() == b"CTDA" && has_zero_ctda_link(data));
        has_zero_data_link || has_zero_epfd || has_zero_ctda
    })
}

fn collect_cleared_ctda_links(
    raw_subs: &[RawSubrecord<'_>],
    canon_subs: &[Subrecord],
    section: Option<usize>,
    cleared: &mut BTreeMap<(Option<usize>, usize), ClearedConditionSlots>,
) {
    let raw_ctdas = raw_subs
        .iter()
        .filter(|(tag, data)| tag == b"CTDA" && data.len() == 32)
        .map(|(_, data)| *data);
    let canon_ctdas = canon_subs
        .iter()
        .filter(|(tag, data)| tag.as_slice() == b"CTDA" && data.len() == 32)
        .map(|(_, data)| data.as_slice());
    for (ctda_index, (raw_ctda, canon_ctda)) in raw_ctdas.zip(canon_ctdas).enumerate() {
        let mut slots = ClearedConditionSlots::default();
        let mut any = false;
        for desc in condition_link_slots(raw_ctda) {
            if u32_at(raw_ctda, desc.offset).is_some_and(|id| id != 0)
                && u32_at(canon_ctda, desc.offset) == Some(0)
            {
                slots.mark_slot(desc.slot);
                any = true;
            }
        }
        if any {
            cleared.insert((section, ctda_index), slots);
        }
    }
}

/// The `QUST` fields that say how a quest starts, or that later fields are counted from. Without one
/// of them the rest of the record tells something that the author did not write.
const QUEST_FIELDS: [&[u8; 4]; 28] = [
    b"DNAM", b"ENAM", b"INDX", b"QSDT", b"QOBJ", b"ALST", b"ALLS", b"ALED", b"FNAM", b"ALFI",
    b"ALFL", b"ALFR", b"ALUA", b"ALFA", b"KNAM", b"ALRT", b"ALEQ", b"ALEA", b"ALCO", b"ALCA",
    b"ALNA", b"ALNT", b"ALFE", b"ALFD", b"ALSP", b"ALFC", b"KWDA", b"CNTO",
];

/// The tags of the [`QUEST_FIELDS`] that a quest lost. A cut payload can have lost any field after
/// the cut, so its last tag always counts.
fn lost_quest_fields(
    raw_payload: &[u8],
    canonical: &RawRecord,
    rejected_fields: &[[u8; 4]],
    payload_complete: bool,
    omitted: Option<&BTreeSet<usize>>,
) -> BTreeSet<String> {
    let opaque = omitted
        .into_iter()
        .flatten()
        .filter_map(|&index| canonical.subrecords.get(index))
        .map(|(tag, _)| tag.as_slice());
    let mut lost: BTreeSet<String> = rejected_fields
        .iter()
        .map(<[u8; 4]>::as_slice)
        .chain(opaque)
        .filter(|tag| QUEST_FIELDS.iter().any(|field| field.as_slice() == *tag))
        .map(|tag| String::from_utf8_lossy(tag).into_owned())
        .collect();
    if !payload_complete {
        let (_, truncated_tag, _) = extract_raw_subrecords(raw_payload);
        lost.insert(match truncated_tag {
            Some(tag) => String::from_utf8_lossy(&tag).into_owned(),
            None => String::new(),
        });
    }
    lost
}

/// What the in-house reader dropped or cleared in the conditions of a record that is not a
/// `PERK`. All conditions of the record count as one section, `None`, with `top_level` set when one
/// was dropped, when another dropped field held the lists apart or told their places, or when a
/// damaged end is too short to tell which field it was.
pub(crate) fn inhouse_rejected_conditions(
    raw_payload: &[u8],
    canonical: &RawRecord,
    rejected_fields: &[[u8; 4]],
    payload_complete: bool,
    omitted: Option<&BTreeSet<usize>>,
) -> PerkRejectedSections {
    let is_condition = |tag: &[u8]| matches!(tag, b"CTDA" | b"CIS1" | b"CIS2");
    let mut sections = PerkRejectedSections::default();
    if canonical.record_type == *b"QUST" {
        sections.quest_fields = lost_quest_fields(
            raw_payload,
            canonical,
            rejected_fields,
            payload_complete,
            omitted,
        );
    }
    let has_zero_link = canonical
        .subrecords
        .iter()
        .any(|(tag, data)| tag.as_slice() == b"CTDA" && has_zero_ctda_link(data));
    let has_rejected_condition = rejected_fields.iter().any(|tag| is_condition(tag));
    // Opaque fields stay out of the runtime projection, so one between two lists would join them, and
    // one in front of a list would leave the list with another place.
    if omitted.is_some_and(|omitted| {
        super::condition_lists::removal_moves_lists(&canonical.subrecords, |index| {
            omitted.contains(&index)
        })
    }) {
        sections.top_level = true;
        return sections;
    }
    if rejected_fields.is_empty() && payload_complete && !has_zero_link {
        return sections;
    }
    let (raw, truncated_tag, _) = extract_raw_subrecords(raw_payload);
    // Only the tags of the dropped fields are known, so all fields with such a tag count.
    let authored: Vec<Subrecord> = raw
        .iter()
        .map(|(tag, data)| (tag.to_vec(), data.to_vec()))
        .collect();
    sections.top_level = has_rejected_condition
        || super::condition_lists::removal_moves_lists(&authored, |index| {
            rejected_fields.iter().any(|tag| *tag == *authored[index].0)
        })
        || (!payload_complete
            && (raw.iter().any(|(tag, _)| tag == b"CTDA")
                || truncated_tag.is_none_or(|tag| is_condition(&tag))));
    if has_zero_link && !sections.top_level {
        collect_cleared_ctda_links(
            &raw,
            &canonical.subrecords,
            None,
            &mut sections.cleared_condition_links,
        );
    }
    sections
}

/// Map in-house `rejected_fields` (already stripped from `DecodedRecord::fields`), truncated
/// payloads, and link-cleared references back to `PERK` sections.
pub(crate) fn inhouse_rejected_sections(
    raw_payload: &[u8],
    canonical: &RawRecord,
    rejected_fields: &[[u8; 4]],
    payload_complete: bool,
) -> PerkRejectedSections {
    let mut sections = PerkRejectedSections::default();
    let has_zero_link = has_zero_link_slot(canonical);
    if rejected_fields.is_empty() && payload_complete && !has_zero_link {
        return sections;
    }
    let (raw_subs, truncated_tag, raw_complete) = extract_raw_subrecords(raw_payload);
    let (raw_top, raw_blocks) = split_sections(&raw_subs, |(tag, _)| tag.as_slice());
    let (canon_top, canon_blocks) = split_perk_sections(&canonical.subrecords);

    sections.top_level = rejected_fields.iter().any(|tag| {
        matches!(tag, b"CTDA" | b"CIS1" | b"CIS2")
            && count_raw_tag(raw_top, tag) > count_subrecord_tag(canon_top, tag)
    }) || (raw_blocks.is_empty()
        && matches!(truncated_tag, Some(tag) if matches!(&tag, b"CTDA" | b"CIS1" | b"CIS2")));
    if has_zero_link {
        let raw_nnam = raw_top
            .iter()
            .find(|(tag, _)| tag == b"NNAM")
            .and_then(|(_, b)| (b.len() == 4).then(|| u32_at(b, 0)).flatten());
        let canon_nnam = canon_top
            .iter()
            .find(|(tag, _)| tag.as_slice() == b"NNAM")
            .and_then(|(_, b)| (b.len() == 4).then(|| u32_at(b, 0)).flatten());
        if raw_nnam.is_some_and(|id| id != 0) && canon_nnam == Some(0) {
            sections.cleared_next_perk = true;
        }
        if !sections.top_level {
            collect_cleared_ctda_links(
                raw_top,
                canon_top,
                None,
                &mut sections.cleared_condition_links,
            );
        }
    }
    let mut canon_cursor = 0usize;
    let mut aligned_indices = Vec::with_capacity(canon_blocks.len());
    for (effect_index, raw_block) in raw_blocks.iter().enumerate() {
        // The in-house decoder accepts any 3-byte `PRKE` (enum values decode as `u8`), so
        // canonical blocks stay aligned 1-to-1 with every 3-byte source `PRKE`, including
        // unknown effect types (> 2) that `insert_record` reports as `perk_effect_undecoded`.
        let valid_prke = raw_block
            .first()
            .is_some_and(|(tag, bytes)| tag == b"PRKE" && bytes.len() == 3);
        let Some(&canon_block) = valid_prke.then(|| canon_blocks.get(canon_cursor)).flatten()
        else {
            sections.effect_indices.insert(effect_index);
            continue;
        };
        aligned_indices.push(effect_index);
        canon_cursor += 1;
        if rejected_fields
            .iter()
            .any(|tag| count_raw_tag(raw_block, tag) > count_subrecord_tag(canon_block, tag))
        {
            sections.effect_indices.insert(effect_index);
            continue;
        }
        if has_zero_link {
            let (raw_epft, raw_epfd) =
                block_epft_epfd(raw_block, |(tag, _)| tag.as_slice(), |(_, b)| *b);
            let (canon_epft, canon_epfd) = block_epft_epfd(
                canon_block,
                |(tag, _)| tag.as_slice(),
                |(_, b)| b.as_slice(),
            );
            if matches!(raw_epft, Some([3..=5]))
                && matches!(canon_epft, Some([3..=5]))
                && let (Some(raw_b), Some(canon_b)) = (raw_epfd, canon_epfd)
                && raw_b.len() == 4
                && u32_at(raw_b, 0).is_some_and(|id| id != 0)
                && canon_b == [0, 0, 0, 0]
            {
                sections.effect_indices.insert(effect_index);
                continue;
            }
            let effect_type = raw_block.first().map(|(_, b)| b[0]);
            if matches!(effect_type, Some(0 | 1)) {
                let expected_len = if effect_type == Some(0) { 8 } else { 4 };
                let raw_data = raw_block
                    .get(1..)
                    .and_then(|rest| rest.iter().find(|(tag, _)| tag == b"DATA"))
                    .map(|(_, b)| *b);
                let canon_data = first_block_subrecord(canon_block, b"DATA");
                if let (Some(raw_b), Some(canon_b)) = (raw_data, canon_data)
                    && raw_b.len() == expected_len
                    && canon_b.len() == expected_len
                    && u32_at(raw_b, 0).is_some_and(|id| id != 0)
                    && u32_at(canon_b, 0) == Some(0)
                {
                    sections.cleared_effect_links.insert(effect_index);
                }
            }
            collect_cleared_ctda_links(
                raw_block,
                canon_block,
                Some(effect_index),
                &mut sections.cleared_condition_links,
            );
        }
    }
    for extra in canon_cursor..canon_blocks.len() {
        let index = raw_blocks.len() + (extra - canon_cursor);
        aligned_indices.push(index);
        sections.effect_indices.insert(index);
    }
    if aligned_indices
        .iter()
        .enumerate()
        .any(|(canon_idx, &source_idx)| canon_idx != source_idx)
    {
        sections.canonical_effect_indices = aligned_indices;
    }
    if !payload_complete || !raw_complete || truncated_tag.is_some() {
        if truncated_tag == Some(*b"PRKE") {
            sections.effect_indices.insert(raw_blocks.len());
        } else if let Some(last_block) = raw_blocks.last()
            && last_block.last().map(|(tag, _)| tag) != Some(b"PRKF")
        {
            sections.effect_indices.insert(raw_blocks.len() - 1);
        }
    }
    sections
}

/// Map remapper `malformed_subrecords` indices and link-rejected effects to `PERK` sections.
pub(crate) fn remap_rejected_sections(
    subrecords: &[Subrecord],
    malformed_indices: &[usize],
    rejected_link_effects: &std::collections::BTreeSet<usize>,
) -> PerkRejectedSections {
    let mut sections = PerkRejectedSections::default();
    sections
        .effect_indices
        .extend(rejected_link_effects.iter().copied());
    if malformed_indices.is_empty() {
        return sections;
    }
    let mut current_effect: Option<usize> = None;
    let mut next_effect = 0usize;
    for (index, (tag, _)) in subrecords.iter().enumerate() {
        match tag.as_slice() {
            b"PRKE" => {
                current_effect = Some(next_effect);
                next_effect += 1;
            }
            b"PRKF" => {
                if let Some(effect_index) = current_effect.take()
                    && malformed_indices.binary_search(&index).is_ok()
                {
                    sections.effect_indices.insert(effect_index);
                }
                continue;
            }
            _ => {}
        }
        if malformed_indices.binary_search(&index).is_ok() {
            match current_effect {
                Some(effect_index) => {
                    sections.effect_indices.insert(effect_index);
                }
                None if matches!(tag.as_slice(), b"CTDA" | b"CIS1" | b"CIS2") => {
                    sections.top_level = true;
                }
                None => {}
            }
        }
    }
    sections
}

fn function_allows_parameter_type(function: u8, parameter_type: Option<u8>) -> bool {
    match function {
        0 | 6 | 7 => matches!(parameter_type, None | Some(0)),
        1..=3 => parameter_type == Some(1),
        4 | 5 | 12..=14 => parameter_type == Some(2),
        8 => parameter_type == Some(3),
        9 => parameter_type == Some(4),
        10 => parameter_type == Some(5),
        11 => parameter_type == Some(6),
        15 => parameter_type == Some(7),
        // retail-enum: #599 unknown entry-point function IDs are rejected as perk_effect_undecoded
        _ => false,
    }
}

/// Collect `CTDA` (+ `CIS1`/`CIS2`, and optional `PRKC` tab) entries from a subrecord slice.
/// Returns `Err(reason)` if any `CTDA` is not 32 bytes.
pub(crate) fn collect_conditions<'a>(
    subs: &'a [(Vec<u8>, Vec<u8>)],
    section: Option<usize>,
    rejected: Option<&PerkRejectedSections>,
) -> std::result::Result<Vec<ConditionEntry<'a>>, String> {
    let mut entries: Vec<ConditionEntry<'a>> = Vec::new();
    let mut current_tab: Option<i8> = None;
    let mut active_condition = false;
    for (tag, data) in subs {
        match tag.as_slice() {
            b"PRKC" => {
                if data.len() != 1 {
                    return Err(format!("PRKC has {} bytes, expected 1", data.len()));
                }
                current_tab = Some(i8::from_le_bytes([data[0]]));
                active_condition = false;
            }
            b"CTDA" => {
                if data.len() != 32 {
                    return Err(format!("CTDA has {} bytes, expected 32", data.len()));
                }
                if data[0] & 0x04 == 0
                    && !f32::from_bits(u32::from_le_bytes([data[4], data[5], data[6], data[7]]))
                        .is_finite()
                {
                    return Err("CTDA has non-finite literal comparison".into());
                }
                let ctda_index = entries.len();
                let cleared = match rejected
                    .and_then(|r| r.cleared_condition_links.get(&(section, ctda_index)))
                {
                    Some(&slots) => slots,
                    None => ClearedConditionSlots::default(),
                };
                entries.push(ConditionEntry {
                    condition_tab: current_tab,
                    ctda: data.as_slice(),
                    param1_string: None,
                    param2_string: None,
                    cleared,
                });
                active_condition = true;
            }
            b"CIS1" if active_condition => {
                if let Some(last) = entries.last_mut() {
                    last.param1_string = Some(decode_subrecord_text(data));
                }
            }
            b"CIS2" if active_condition => {
                if let Some(last) = entries.last_mut() {
                    last.param2_string = Some(decode_subrecord_text(data));
                }
            }
            _ => {
                active_condition = false;
            }
        }
    }
    Ok(entries)
}

/// Returns the first subrecord matching `tag` inside one `PRKE..PRKF` effect block.
fn first_block_subrecord<'a>(block: &'a [Subrecord], tag: &[u8; 4]) -> Option<&'a [u8]> {
    block
        .get(1..)?
        .iter()
        .find(|(sub_tag, _)| sub_tag.as_slice() == tag)
        .map(|(_, payload)| payload.as_slice())
}

/// Remove the rows of a record that is no longer a `PERK`.
pub(crate) fn delete_record(tx: &Transaction<'_>, perk_id: u32) -> Result<()> {
    delete_parts(tx, perk_id)?;
    tx.prepare_cached("DELETE FROM perks WHERE id=?1")?
        .execute([perk_id])?;
    Ok(())
}

/// Remove the effects and conditions of a perk.
fn delete_parts(tx: &Transaction<'_>, perk_id: u32) -> Result<()> {
    tx.prepare_cached("DELETE FROM perk_effects WHERE perk_id=?1")?
        .execute([perk_id])?;
    tx.prepare_cached("DELETE FROM perk_entry_points WHERE perk_id=?1")?
        .execute([perk_id])?;
    tx.prepare_cached(
        "DELETE FROM record_conditions WHERE owner_id=?1 AND owner_kind IN ('PERK', 'PERK_EFFECT')",
    )?
    .execute([perk_id])?;
    Ok(())
}

/// Writes the `perks`, `perk_effects`, `perk_entry_points`, and `record_conditions` rows for
/// one winning `PERK` record (projected with unresolved localized text cleared, alongside its
/// `canonical` winning record), recording undecodable effects in `omissions`.
pub(crate) fn insert_record(
    tx: &Transaction<'_>,
    links: &Links<'_>,
    record: &RawRecord,
    canonical: &RawRecord,
    rejected: Option<&PerkRejectedSections>,
    subset_export: bool,
    omissions: &mut ProjectionOmissions,
) -> Result<()> {
    let perk_id = record.form_id;
    delete_parts(tx, perk_id)?;
    if record.is_deleted() {
        return delete_record(tx, perk_id);
    }

    let (top_subs, effect_blocks) = split_perk_sections(&record.subrecords);
    let (_, canonical_blocks) = split_perk_sections(&canonical.subrecords);
    let top_view = SubrecordView::new(top_subs);
    let data = match top_view.find(b"DATA") {
        None => None,
        Some(bytes) if bytes.len() == 5 => Some(bytes),
        Some(other) => {
            tx.prepare_cached("DELETE FROM perks WHERE id=?1")?
                .execute([perk_id])?;
            omissions.record(
                OmissionCategory::PerkUnusableData,
                perk_id,
                format!(
                    "PERK {perk_id:08X}: DATA is {} bytes, expected 5",
                    other.len()
                ),
            );
            return Ok(());
        }
    };
    let is_trait = data.map(|bytes| i64::from(bytes[0]));
    let level = data.map(|bytes| i64::from(bytes[1]));
    let rank_count = data.map(|bytes| i64::from(bytes[2]));
    let playable = data.map(|bytes| i64::from(bytes[3]));
    let hidden = data.map(|bytes| i64::from(bytes[4]));
    let raw_next_perk = top_view.get_form_id(b"NNAM");
    let next_perk_id = match links.resolve(raw_next_perk, &[b"PERK"]) {
        Some(id) => Some(id),
        None if subset_export => match raw_next_perk {
            Some(id) if id != 0 && !links.master.contains_key(&id) => tx
                .prepare_cached("SELECT 1 FROM perks WHERE id=?1")?
                .query_row([id], |_| Ok(id))
                .optional()?,
            _ => None,
        },
        None => None,
    };
    if next_perk_id.is_none() {
        if raw_next_perk == Some(0) && rejected.is_some_and(|r| r.cleared_next_perk) {
            omissions.record(
                OmissionCategory::PerkClearedLink,
                perk_id,
                format!("PERK {perk_id:08X} NNAM next_perk target cleared by reader"),
            );
        } else if let Some(raw_id) = raw_next_perk.filter(|&id| id != 0) {
            let reason = links
                .mismatch_reason(raw_id, &[b"PERK"])
                .unwrap_or_else(|| "could not be resolved".to_owned());
            omissions.record(
                OmissionCategory::PerkClearedLink,
                perk_id,
                format!("PERK {perk_id:08X} NNAM next_perk target {raw_id:08X} {reason}"),
            );
        }
    }

    let (top_conditions, conditions_complete) = if rejected.is_some_and(|r| r.top_level) {
        omissions.record(
            OmissionCategory::PerkEffectUndecoded,
            perk_id,
            format!("PERK {perk_id:08X} top-level conditions: reader rejected subrecord"),
        );
        (None, 0i64)
    } else {
        match collect_conditions(top_subs, None, rejected) {
            Ok(top_conditions) => (Some(top_conditions), 1i64),
            Err(reason) => {
                omissions.record(
                    OmissionCategory::PerkEffectUndecoded,
                    perk_id,
                    format!("PERK {perk_id:08X} top-level conditions: {reason}"),
                );
                (None, 0i64)
            }
        }
    };

    tx.prepare_cached(
        "INSERT OR REPLACE INTO perks(
            id, editor_id, full_name, description, large_icon, small_icon,
            is_trait, level, rank_count, playable, hidden, next_perk_id, conditions_complete
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
    )?
    .execute(params![
        perk_id,
        top_view.get_string(b"EDID"),
        top_view.get_string(b"FULL"),
        top_view.get_string(b"DESC"),
        top_view.get_string(b"ICON"),
        top_view.get_string(b"MICO"),
        is_trait,
        level,
        rank_count,
        playable,
        hidden,
        next_perk_id,
        conditions_complete,
    ])?;

    if let Some(top_conditions) = top_conditions {
        insert_conditions(tx, links, perk_id, "PERK", 0, &top_conditions, omissions)?;
    }

    let mut seen_effect_indices = std::collections::BTreeSet::new();
    for (canon_index, block) in effect_blocks.iter().enumerate() {
        let Some((_, prke)) = block.first().filter(|(tag, _)| tag.as_slice() == b"PRKE") else {
            continue;
        };
        let effect_index =
            rejected.map_or(canon_index, |r| r.effect_index_for_canonical(canon_index));
        seen_effect_indices.insert(effect_index);
        if rejected.is_some_and(|r| r.effect_indices.contains(&effect_index)) {
            omissions.record(
                OmissionCategory::PerkEffectUndecoded,
                perk_id,
                format!("PERK {perk_id:08X} effect {effect_index}: reader rejected subrecord"),
            );
            continue;
        }
        if prke.len() != 3 {
            omissions.record(
                OmissionCategory::PerkEffectUndecoded,
                perk_id,
                format!(
                    "PERK {perk_id:08X} effect {effect_index}: PRKE is {} bytes, expected 3",
                    prke.len()
                ),
            );
            continue;
        }
        let effect_type = prke[0];
        let rank = prke[1];
        let priority = prke[2];

        let mut effect_data: Option<&[u8]> = None;
        let mut epft: Option<&[u8]> = None;
        let mut epf2: Option<&[u8]> = None;
        let mut epf3: Option<&[u8]> = None;
        let mut epfd: Option<&[u8]> = None;
        let mut saw_prkf = false;
        let mut bad_prkf: Option<usize> = None;
        for (tag, payload) in &block[1..] {
            match tag.as_slice() {
                b"DATA" if effect_data.is_none() => effect_data = Some(payload.as_slice()),
                b"EPFT" if epft.is_none() => epft = Some(payload.as_slice()),
                b"EPF2" if epf2.is_none() => epf2 = Some(payload.as_slice()),
                b"EPF3" if epf3.is_none() => epf3 = Some(payload.as_slice()),
                b"EPFD" if epfd.is_none() => epfd = Some(payload.as_slice()),
                b"PRKF" => {
                    saw_prkf = true;
                    if !payload.is_empty() && bad_prkf.is_none() {
                        bad_prkf = Some(payload.len());
                    }
                }
                _ => {}
            }
        }
        if !saw_prkf {
            omissions.record(
                OmissionCategory::PerkEffectUndecoded,
                perk_id,
                format!("PERK {perk_id:08X} effect {effect_index}: missing PRKF terminator"),
            );
            continue;
        }
        if let Some(len) = bad_prkf {
            omissions.record(
                OmissionCategory::PerkEffectUndecoded,
                perk_id,
                format!(
                    "PERK {perk_id:08X} effect {effect_index}: PRKF is {len} bytes, expected 0"
                ),
            );
            continue;
        }

        match effect_type {
            0 | 1 => {
                let (raw_link, link_slot, link_targets, quest_id, quest_stage, ability_spell_id) =
                    if effect_type == 0 {
                        let Some(bytes) = effect_data.filter(|b| b.len() == 8) else {
                            omissions.record(
                                OmissionCategory::PerkEffectUndecoded,
                                perk_id,
                                format!(
                                    "PERK {perk_id:08X} effect {effect_index}: quest_stage missing 8-byte DATA"
                                ),
                            );
                            continue;
                        };
                        let raw_quest = u32_at(bytes, 0);
                        (
                            raw_quest,
                            "quest_id",
                            &[b"QUST"][..],
                            links.resolve(raw_quest, &[b"QUST"]),
                            Some(i64::from(bytes[4])),
                            None,
                        )
                    } else {
                        let Some(bytes) = effect_data.filter(|b| b.len() == 4) else {
                            omissions.record(
                                OmissionCategory::PerkEffectUndecoded,
                                perk_id,
                                format!(
                                    "PERK {perk_id:08X} effect {effect_index}: ability missing 4-byte DATA"
                                ),
                            );
                            continue;
                        };
                        let raw_spell = u32_at(bytes, 0);
                        (
                            raw_spell,
                            "ability_spell_id",
                            &[b"SPEL"][..],
                            None,
                            None,
                            links.resolve(raw_spell, &[b"SPEL"]),
                        )
                    };
                let conditions = match collect_conditions(block, Some(effect_index), rejected) {
                    Ok(conditions) => conditions,
                    Err(reason) => {
                        omissions.record(
                            OmissionCategory::PerkEffectUndecoded,
                            perk_id,
                            format!(
                                "PERK {perk_id:08X} effect {effect_index} conditions: {reason}"
                            ),
                        );
                        continue;
                    }
                };
                if quest_id.is_none() && ability_spell_id.is_none() {
                    if raw_link == Some(0)
                        && rejected.is_some_and(|r| r.cleared_effect_links.contains(&effect_index))
                    {
                        omissions.record(
                            OmissionCategory::PerkClearedLink,
                            perk_id,
                            format!(
                                "PERK {perk_id:08X} effect {effect_index} {link_slot} target cleared by reader"
                            ),
                        );
                    } else if let Some(raw_id) = raw_link.filter(|&id| id != 0) {
                        let reason = links
                            .mismatch_reason(raw_id, link_targets)
                            .unwrap_or_else(|| "could not be resolved".to_owned());
                        omissions.record(
                            OmissionCategory::PerkClearedLink,
                            perk_id,
                            format!(
                                "PERK {perk_id:08X} effect {effect_index} {link_slot} target {raw_id:08X} {reason}"
                            ),
                        );
                    }
                }
                tx.prepare_cached(
                    "INSERT INTO perk_effects(
                        perk_id, effect_index, effect_type, rank, priority,
                        quest_id, quest_stage, ability_spell_id
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?
                .execute(params![
                    perk_id,
                    sql_index(effect_index)?,
                    i64::from(effect_type),
                    i64::from(rank),
                    i64::from(priority),
                    quest_id,
                    quest_stage,
                    ability_spell_id,
                ])?;
                insert_conditions(
                    tx,
                    links,
                    perk_id,
                    "PERK_EFFECT",
                    sql_index(effect_index)?,
                    &conditions,
                    omissions,
                )?;
            }
            2 => {
                let Some(bytes) = effect_data.filter(|b| b.len() == 3) else {
                    omissions.record(
                        OmissionCategory::PerkEffectUndecoded,
                        perk_id,
                        format!("PERK {perk_id:08X} effect {effect_index}: entry_point missing 3-byte DATA"),
                    );
                    continue;
                };
                let entry_point = bytes[0];
                let function = bytes[1];
                let condition_tab_count = bytes[2];

                let parameter_type = match epft {
                    None => None,
                    Some([kind]) if *kind <= 7 => Some(*kind),
                    Some(other) => {
                        omissions.record(
                            OmissionCategory::PerkEffectUndecoded,
                            perk_id,
                            format!(
                                "PERK {perk_id:08X} effect {effect_index}: invalid EPFT {other:?}"
                            ),
                        );
                        continue;
                    }
                };

                let (script_flags, fragment_index) = match epf3 {
                    None => (None, None),
                    Some(bytes) if bytes.len() == 4 => (
                        u16_at(bytes, 0).map(i64::from),
                        u16_at(bytes, 2).map(i64::from),
                    ),
                    Some(other) => {
                        omissions.record(
                            OmissionCategory::PerkEffectUndecoded,
                            perk_id,
                            format!(
                                "PERK {perk_id:08X} effect {effect_index}: EPF3 is {} bytes, expected 4",
                                other.len()
                            ),
                        );
                        continue;
                    }
                };

                let mut value_float_1: Option<f64> = None;
                let mut value_float_2: Option<f64> = None;
                let mut actor_value: Option<i64> = None;
                let mut target_form_id: Option<u32> = None;
                let mut value_text: Option<String> = None;

                let canonical_block = canonical_blocks.get(canon_index).copied();
                let canonical_epf2 =
                    canonical_block.and_then(|block| first_block_subrecord(block, b"EPF2"));
                let canonical_epfd =
                    canonical_block.and_then(|block| first_block_subrecord(block, b"EPFD"));
                let activate_choice_spell_optional = parameter_type == Some(4)
                    && function == 9
                    && (epf2.is_some() || canonical_epf2.is_some() || epf3.is_some());
                let decoded_ok = function_allows_parameter_type(function, parameter_type)
                    && match (parameter_type, epfd) {
                        (None, None) | (Some(0), _) => true,
                        // `add_activate_choice` (fn=9, EPFT=4) can provide button label/flags with
                        // no spell (`None` or null FormID `0`; see
                        // https://github.com/TES5Edit/TES5Edit/blob/dev-4.1.5/Core/wbDefinitionsTES5.pas).
                        (Some(4), None) => activate_choice_spell_optional,
                        // `select_spell` (EPFT=5) can legitimately omit `EPFD` in official plugins
                        // (e.g. Gray Cowl `PERK` `0x810` effect 0). Reader-rejected `EPFD` payloads
                        // are caught earlier via `PerkRejectedSections`.
                        (Some(5), None) => true,
                        // Intentionally unresolved EPFT=7 localized text is stripped by runtime_projection
                        // while remaining non-empty on the canonical winning record.
                        (Some(7), None) => canonical_epfd.is_some_and(|b| !b.is_empty()),
                        (None, Some(_)) | (Some(1..=6), None) => false,
                        (Some(1), Some(b)) => {
                            if let Some(v) = (b.len() == 4).then(|| f32_at(b, 0)).flatten() {
                                value_float_1 = Some(f64::from(v));
                                true
                            } else {
                                false
                            }
                        }
                        (Some(2), Some(b)) if b.len() == 8 => {
                            if matches!(function, 5 | 12 | 13 | 14) {
                                if let (Some(av_float), Some(mult)) = (f32_at(b, 0), f32_at(b, 4))
                                    && let Some(av) = actor_value_id_from_f32(av_float)
                                {
                                    actor_value = Some(av);
                                    value_float_1 = Some(f64::from(mult));
                                    true
                                } else {
                                    false
                                }
                            } else if let (Some(first), Some(second)) = (f32_at(b, 0), f32_at(b, 4))
                            {
                                value_float_1 = Some(f64::from(first));
                                value_float_2 = Some(f64::from(second));
                                true
                            } else {
                                false
                            }
                        }
                        (Some(2), Some(_)) => false,
                        (Some(tag @ 3..=5), Some(b)) => {
                            let expected: &[&[u8; 4]] =
                                if tag == 3 { &[b"LVLI"] } else { &[b"SPEL"] };
                            match (b.len() == 4).then(|| u32_at(b, 0)).flatten() {
                                Some(0) => activate_choice_spell_optional,
                                Some(id) => {
                                    target_form_id = links.resolve(Some(id), expected);
                                    target_form_id.is_some()
                                }
                                None => false,
                            }
                        }
                        (Some(6), Some(b)) => {
                            value_text = Some(decode_subrecord_text(b));
                            true
                        }
                        (Some(7), Some(b)) if !b.is_empty() => {
                            value_text = Some(decode_subrecord_text(b));
                            true
                        }
                        (Some(_), _) => false,
                    };

                if !decoded_ok {
                    omissions.record(
                        OmissionCategory::PerkEffectUndecoded,
                        perk_id,
                        format!(
                            "PERK {perk_id:08X} effect {effect_index}: EPFT={parameter_type:?} cannot decode EPFD"
                        ),
                    );
                    continue;
                }

                let conditions = match collect_conditions(block, Some(effect_index), rejected) {
                    Ok(conditions) => conditions,
                    Err(reason) => {
                        omissions.record(
                            OmissionCategory::PerkEffectUndecoded,
                            perk_id,
                            format!(
                                "PERK {perk_id:08X} effect {effect_index} conditions: {reason}"
                            ),
                        );
                        continue;
                    }
                };

                tx.prepare_cached(
                    "INSERT INTO perk_effects(
                        perk_id, effect_index, effect_type, rank, priority,
                        quest_id, quest_stage, ability_spell_id
                    ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, NULL)",
                )?
                .execute(params![
                    perk_id,
                    sql_index(effect_index)?,
                    i64::from(effect_type),
                    i64::from(rank),
                    i64::from(priority),
                ])?;

                let button_label = epf2.map(decode_subrecord_text);
                tx.prepare_cached(
                    "INSERT INTO perk_entry_points(
                        perk_id, effect_index, entry_point, function, condition_tab_count,
                        parameter_type, button_label, script_flags, fragment_index,
                        value_float_1, value_float_2, actor_value, target_form_id, value_text
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                )?
                .execute(params![
                    perk_id,
                    sql_index(effect_index)?,
                    i64::from(entry_point),
                    i64::from(function),
                    i64::from(condition_tab_count),
                    parameter_type.map(i64::from),
                    button_label.as_deref(),
                    script_flags,
                    fragment_index,
                    value_float_1,
                    value_float_2,
                    actor_value,
                    target_form_id,
                    value_text.as_deref(),
                ])?;

                insert_conditions(
                    tx,
                    links,
                    perk_id,
                    "PERK_EFFECT",
                    sql_index(effect_index)?,
                    &conditions,
                    omissions,
                )?;
            }
            // retail-enum: #599 unknown PRKE effect_type (> 2) is rejected as perk_effect_undecoded
            other => {
                omissions.record(
                    OmissionCategory::PerkEffectUndecoded,
                    perk_id,
                    format!(
                        "PERK {perk_id:08X} effect {effect_index}: unknown PRKE effect_type {other}"
                    ),
                );
            }
        }
    }
    if let Some(rejected) = rejected {
        for &effect_index in rejected
            .effect_indices
            .iter()
            .filter(|index| !seen_effect_indices.contains(index))
        {
            omissions.record(
                OmissionCategory::PerkEffectUndecoded,
                perk_id,
                format!("PERK {perk_id:08X} effect {effect_index}: reader rejected subrecord"),
            );
        }
    }
    Ok(())
}
