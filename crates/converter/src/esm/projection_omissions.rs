//! Records the plugin rows and fields that runtime projections leave out (#297).
//!
//! Runtime projections omit unusable rows or fields without inventing authored values.
//! Each omission is counted here under a stable category, with a bounded sample of FormIDs, and
//! stored in the optional tables of `docs/specs/converters/db-schema.md` §19. The stored counts
//! reach `integration-report.json` and the conversion's warnings or notices, including when a
//! metadata rebuild or a cached database republishes the snapshot.

use rusqlite::{Connection, OptionalExtension, Result, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Tables created by `create_tables` so an older reused database gains them.
pub const PROJECTION_OMISSION_TABLES_SQL: &str = r#"
         CREATE TABLE IF NOT EXISTS projection_omission_stats (
             category TEXT PRIMARY KEY, severity TEXT NOT NULL, count INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS projection_omission_samples (
             category TEXT NOT NULL, form_id INTEGER NOT NULL, reason TEXT NOT NULL,
             PRIMARY KEY (category, form_id)
         ) WITHOUT ROWID;
"#;

/// FormIDs kept per category; the count stays exact.
pub const SAMPLE_LIMIT: usize = 8;

/// Why a runtime projection omitted a record or one of its fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmissionCategory {
    /// A `LIGH` without `DATA` gets no `lights` row.
    LightMissingData,
    /// A `LIGH` whose `DATA` is too short for the row's required fields gets no `lights` row.
    LightShortData,
    /// A `LIGH` whose `DATA` falloff is NaN or infinite gets no `lights` row.
    LightNonFiniteFalloff,
    /// A GRAS with missing or short DATA keeps its readable scalars and identity/model.
    GrassUnusableData,
    /// A placed record without a readable DATA transform keeps only its canonical row.
    ReferenceUnusableData,
    /// A placed record without a four-byte `NAME` (base form) gets no placement row.
    ReferenceMissingBase,
    /// A placed record whose `XSCL` is present but shorter than four bytes gets no placement row.
    ReferenceShortScale,
    /// A placed record with no parent cell gets no placement row.
    ReferenceMissingCell,
    /// A `WRLD` without an `EDID` gets no worldspace row.
    WorldspaceMissingEditorId,
    /// An `ARMA` without a readable `RNAM` gets a NULL armature race in its part rows.
    ArmatureMissingRace,
    /// A room marker whose `XRMR` header is present but unreadable gets no `room_bounds` row.
    RoomMarkerUnreadableFlags,
    /// A LAND without a `VHGT` height field gets no `land` row.
    LandMissingHeights,
    /// A LAND whose `VHGT` is present but empty gets no `land` row. The field is authored and
    /// unusable, so this is data loss, not an intended omission.
    LandUnusableHeights,
    /// A PlaneMarker with unusable geometry gets no occluder row.
    OccluderUnusableGeometry,
    /// A PlaneMarker has malformed XORD or an unresolved target in an authored slot.
    OccluderUnusableLinks,
    /// An LGTM with missing or unsupported DATA keeps its other fields but no DATA lighting.
    LightingTemplateUnusableData,
    /// A RACE whose animation authoring cannot be read has no animation source rows.
    RaceUnreadableAuthoring,
    /// An `XEMI` target that is not in the load order, or is deleted.
    EmittanceTargetAbsent,
    /// An `XEMI` target `LIGH` without a `DATA` long enough to hold its colour.
    EmittanceLightUnusableData,
    /// An `XEMI` target `REGN` whose `RDWT` names no weather.
    EmittanceRegionNoWeather,
    /// An `XEMI` target `REGN` whose weather has no Effect Lighting colours.
    EmittanceWeatherNoLighting,
    /// A `CELL`'s `XCLW` held an unset or non-finite marker (non-finite or `>= +2^31`, such as `FLT_MAX`), so `water_height` was omitted as `NULL`.
    CellWaterHeightMarker,
    /// An `XEMI` target that is neither a `LIGH` nor a `REGN`.
    EmittanceTargetWrongType,
    /// A `PERK` whose top-level `DATA` is present with a length other than 5 bytes gets no perk row.
    PerkUnusableData,
    /// A `PERK` effect (`PRKE`..`PRKF`) whose payload or entry-point parameters could not be decoded.
    PerkEffectUndecoded,
    /// An authored non-zero FormID link in a `PERK` (`NNAM`, quest/ability `DATA`, or `CTDA`)
    /// cleared to `NULL` because its target was absent, deleted, or had the wrong record type.
    PerkClearedLink,
    /// An authored non-zero FormID link in a condition of any other record, cleared to `NULL` for
    /// the same reasons. The condition stays in its list and reads as unknown.
    ConditionClearedLink,
    /// A condition list of a record other than `PERK` with a condition that could not be decoded.
    /// The list is marked incomplete and none of its conditions are published.
    ConditionListUndecoded,
}

impl OmissionCategory {
    /// Stable report category name.
    pub fn name(self) -> &'static str {
        match self {
            Self::LightMissingData => "light_missing_data",
            Self::LightShortData => "light_short_data",
            Self::LightNonFiniteFalloff => "light_non_finite_falloff",
            Self::GrassUnusableData => "grass_unusable_data",
            Self::ReferenceUnusableData => "reference_unusable_data",
            Self::ReferenceMissingBase => "reference_missing_base",
            Self::ReferenceShortScale => "reference_short_scale",
            Self::ReferenceMissingCell => "reference_missing_cell",
            Self::WorldspaceMissingEditorId => "worldspace_missing_editor_id",
            Self::ArmatureMissingRace => "armature_missing_race",
            Self::RoomMarkerUnreadableFlags => "room_marker_unreadable_flags",
            Self::LandMissingHeights => "land_missing_heights",
            Self::LandUnusableHeights => "land_unusable_heights",
            Self::OccluderUnusableGeometry => "occluder_unusable_geometry",
            Self::OccluderUnusableLinks => "occluder_unusable_links",
            Self::LightingTemplateUnusableData => "lighting_template_unusable_data",
            Self::RaceUnreadableAuthoring => "race_unreadable_authoring",
            Self::CellWaterHeightMarker => "cell_water_height_marker",
            Self::EmittanceTargetAbsent => "emittance_target_absent",
            Self::EmittanceLightUnusableData => "emittance_light_unusable_data",
            Self::EmittanceRegionNoWeather => "emittance_region_no_weather",
            Self::EmittanceWeatherNoLighting => "emittance_weather_no_lighting",
            Self::EmittanceTargetWrongType => "emittance_target_wrong_type",
            Self::PerkUnusableData => "perk_unusable_data",
            Self::PerkEffectUndecoded => "perk_effect_undecoded",
            Self::PerkClearedLink => "perk_cleared_link",
            Self::ConditionClearedLink => "condition_cleared_link",
            Self::ConditionListUndecoded => "condition_list_undecoded",
        }
    }

    /// Lost supported rows or fields warn and mark the conversion incomplete. An unresolved
    /// emittance target keeps the model's own emission, the documented fallback. A record whose
    /// source has no value to publish is an intended omission (#811): listed, never a failure.
    ///
    /// Only an absent field of a record whose other data is sound is intended. A field that is
    /// present but short or unreadable, a missing placement base or cell, and a missing armature
    /// race stay data loss until retail evidence shows they are authored absences (unverified).
    pub fn severity(self) -> Severity {
        match self {
            Self::LandMissingHeights
            | Self::WorldspaceMissingEditorId
            | Self::CellWaterHeightMarker => Severity::Omitted,
            Self::LightMissingData
            | Self::LightShortData
            | Self::LightNonFiniteFalloff
            | Self::GrassUnusableData
            | Self::ReferenceUnusableData
            | Self::ReferenceMissingBase
            | Self::ReferenceShortScale
            | Self::ReferenceMissingCell
            | Self::ArmatureMissingRace
            | Self::RoomMarkerUnreadableFlags
            | Self::LandUnusableHeights
            | Self::OccluderUnusableGeometry
            | Self::OccluderUnusableLinks
            | Self::LightingTemplateUnusableData
            | Self::RaceUnreadableAuthoring
            | Self::PerkUnusableData
            | Self::PerkEffectUndecoded
            | Self::PerkClearedLink
            | Self::ConditionClearedLink
            | Self::ConditionListUndecoded => Severity::DataLoss,
            Self::EmittanceTargetAbsent
            | Self::EmittanceLightUnusableData
            | Self::EmittanceRegionNoWeather
            | Self::EmittanceWeatherNoLighting
            | Self::EmittanceTargetWrongType => Severity::Fallback,
        }
    }
}

/// How an omission counts toward a complete conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// A supported projection lost a row or field: the conversion warns and is incomplete.
    DataLoss,
    /// The runtime falls back to authored behaviour: the conversion notes it and stays complete.
    Fallback,
    /// The source has no usable value, so the record is omitted and none is invented (#811).
    /// The conversion notes it and stays complete; the manifest lists it.
    Omitted,
}

impl Severity {
    fn name(self) -> &'static str {
        match self {
            Self::DataLoss => "data_loss",
            Self::Fallback => "fallback",
            Self::Omitted => "omitted",
        }
    }

    /// A severity this build does not know is treated as data loss, so it cannot pass silently.
    fn parse(name: &str) -> Self {
        match name {
            "fallback" => Self::Fallback,
            "omitted" => Self::Omitted,
            _ => Self::DataLoss,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmissionSample {
    pub form_id: u32,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryOmissions {
    pub severity: Severity,
    pub count: u64,
    /// The lowest FormIDs of the category, at most [`SAMPLE_LIMIT`], in ascending order.
    pub samples: Vec<OmissionSample>,
}

/// Omissions of the last full export, keyed by category name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectionOmissions {
    pub categories: BTreeMap<String, CategoryOmissions>,
}

impl ProjectionOmissions {
    pub fn record(&mut self, category: OmissionCategory, form_id: u32, reason: impl Into<String>) {
        let entry = self
            .categories
            .entry(category.name().to_owned())
            .or_insert_with(|| CategoryOmissions {
                severity: category.severity(),
                count: 0,
                samples: Vec::new(),
            });
        entry.count += 1;
        // Keep the lowest FormIDs whatever order the records arrive in.
        let at = entry
            .samples
            .partition_point(|sample| sample.form_id < form_id);
        if entry
            .samples
            .get(at)
            .is_some_and(|sample| sample.form_id == form_id)
        {
            return;
        }
        if at < SAMPLE_LIMIT {
            entry.samples.insert(
                at,
                OmissionSample {
                    form_id,
                    reason: reason.into(),
                },
            );
            entry.samples.truncate(SAMPLE_LIMIT);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.categories.is_empty()
    }

    /// Replaces the stored omissions with these.
    pub fn write(&self, conn: &Connection) -> Result<()> {
        clear(conn)?;
        for (category, omissions) in &self.categories {
            conn.execute(
                "INSERT INTO projection_omission_stats(category, severity, count) VALUES (?1, ?2, ?3)",
                params![category, omissions.severity.name(), omissions.count as i64],
            )?;
            for sample in &omissions.samples {
                conn.execute(
                    "INSERT INTO projection_omission_samples(category, form_id, reason) VALUES (?1, ?2, ?3)",
                    params![category, sample.form_id, sample.reason],
                )?;
            }
        }
        Ok(())
    }

    /// Reads the omissions of the last full export; empty when the tables are absent.
    pub fn read(conn: &Connection) -> Result<Self> {
        let present: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='projection_omission_stats'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let mut omissions = Self::default();
        if present.is_none() {
            return Ok(omissions);
        }
        let mut statement =
            conn.prepare("SELECT category, severity, count FROM projection_omission_stats")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? as u64,
            ))
        })?;
        for row in rows {
            let (category, severity, count) = row?;
            omissions.categories.insert(
                category,
                CategoryOmissions {
                    severity: Severity::parse(&severity),
                    count,
                    samples: Vec::new(),
                },
            );
        }
        let mut statement = conn.prepare(
            "SELECT category, form_id, reason FROM projection_omission_samples ORDER BY category, form_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
        })?;
        for row in rows {
            let (category, form_id, reason) = row?;
            if let Some(entry) = omissions.categories.get_mut(&category) {
                entry.samples.push(OmissionSample { form_id, reason });
            }
        }
        Ok(omissions)
    }

    /// One terminal line per category, for a run without a report reader.
    pub fn print_summary(&self) {
        for (category, omissions) in &self.categories {
            eprintln!("warning: {}", summary_line(category, omissions));
        }
    }
}

/// `"light_short_data: 3 records (data_loss), e.g. LIGH 00000801: DATA is 12 bytes, ..."`.
pub fn summary_line(category: &str, omissions: &CategoryOmissions) -> String {
    let mut line = format!(
        "{category}: {} record{} ({})",
        omissions.count,
        if omissions.count == 1 { "" } else { "s" },
        omissions.severity.name()
    );
    if let Some(sample) = omissions.samples.first() {
        line.push_str(&format!(", e.g. {:08X}: {}", sample.form_id, sample.reason));
    }
    line
}

/// Deletes every stored omission. Called at the start of a full export.
pub fn clear(conn: &Connection) -> Result<()> {
    for table in ["projection_omission_stats", "projection_omission_samples"] {
        conn.execute(&format!("DELETE FROM {table}"), [])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_an_exact_count_and_the_lowest_form_ids() {
        let mut omissions = ProjectionOmissions::default();
        let total = SAMPLE_LIMIT as u32 + 3;
        for form_id in (0..total).rev() {
            omissions.record(OmissionCategory::LightShortData, 0x100 + form_id, "short");
        }
        let entry = &omissions.categories["light_short_data"];
        assert_eq!(entry.count, u64::from(total));
        assert_eq!(entry.severity, Severity::DataLoss);
        let ids: Vec<u32> = entry.samples.iter().map(|sample| sample.form_id).collect();
        assert_eq!(
            ids,
            (0x100..0x100 + SAMPLE_LIMIT as u32).collect::<Vec<_>>()
        );
    }

    #[test]
    fn round_trips_through_the_tables_and_reads_empty_without_them() {
        let conn = Connection::open_in_memory().unwrap();
        assert!(ProjectionOmissions::read(&conn).unwrap().is_empty());
        conn.execute_batch(PROJECTION_OMISSION_TABLES_SQL).unwrap();
        let mut omissions = ProjectionOmissions::default();
        omissions.record(OmissionCategory::LightMissingData, 0x900, "no DATA");
        omissions.record(
            OmissionCategory::EmittanceTargetWrongType,
            0x901,
            "is a STAT",
        );
        omissions.write(&conn).unwrap();
        assert_eq!(ProjectionOmissions::read(&conn).unwrap(), omissions);
        ProjectionOmissions::default().write(&conn).unwrap();
        assert!(ProjectionOmissions::read(&conn).unwrap().is_empty());
    }

    #[test]
    fn an_unknown_stored_severity_reads_as_data_loss() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(PROJECTION_OMISSION_TABLES_SQL).unwrap();
        conn.execute(
            "INSERT INTO projection_omission_stats VALUES ('future_category', 'advisory', 2)",
            [],
        )
        .unwrap();
        let read = ProjectionOmissions::read(&conn).unwrap();
        assert_eq!(
            read.categories["future_category"].severity,
            Severity::DataLoss
        );
    }
}
