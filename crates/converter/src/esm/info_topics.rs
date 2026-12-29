//! The topic of every dialogue line, into `info_topics` (`docs/specs/converters/db-schema.md`
//! section 22). A line (`INFO`) does not name its topic: the plugin stores it in the group of the
//! `DIAL` record, and the record archive does not keep groups.

use rusqlite::{Result, Transaction};

/// Tables owned by this module. A complete snapshot drops and recreates them.
pub(crate) const INFO_TOPIC_TABLES: [&str; 1] = ["info_topics"];

/// DDL for the topic table; `create_tables` executes this.
pub(crate) const INFO_TOPIC_TABLES_SQL: &str = "
CREATE TABLE IF NOT EXISTS info_topics (
    info_id INTEGER PRIMARY KEY,
    topic_id INTEGER NOT NULL
);
";

pub(crate) fn insert(tx: &Transaction<'_>, info_id: u32, topic_id: u32) -> Result<()> {
    tx.prepare_cached("INSERT OR REPLACE INTO info_topics(info_id, topic_id) VALUES (?1, ?2)")?
        .execute([info_id, topic_id])?;
    Ok(())
}

/// Create the table that keeps the mappings a subset export takes out of `info_topics`. Only a full
/// export knows the group of a line, so a mapping that was dropped could not come back.
pub(crate) fn ensure_withdrawn(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS info_topics_withdrawn AS SELECT * FROM info_topics WHERE 0",
    )
}

/// Match the mappings of these records with their current state after a subset export: take out
/// those whose line or topic is deleted or has another type, and put back those where both exist.
pub(crate) fn refresh(tx: &Transaction<'_>, changed: &[u32]) -> Result<()> {
    if changed.is_empty() {
        return Ok(());
    }
    let ids = serde_json::json!(changed).to_string();
    let named = "(m.info_id IN (SELECT value FROM json_each(?1))
                  OR m.topic_id IN (SELECT value FROM json_each(?1)))";
    let live = |column: &str, kind: &str| {
        format!(
            "(EXISTS(SELECT 1 FROM records WHERE form_id=m.{column} AND record_type='{kind}')
              AND NOT EXISTS(
                  SELECT 1 FROM subset_nonplacement_deletions WHERE form_id=m.{column}))"
        )
    };
    let usable = format!(
        "({} AND {})",
        live("info_id", "INFO"),
        live("topic_id", "DIAL")
    );
    for sql in [
        format!(
            "INSERT INTO info_topics_withdrawn SELECT * FROM info_topics m
             WHERE {named} AND NOT {usable}"
        ),
        format!("DELETE FROM info_topics AS m WHERE {named} AND NOT {usable}"),
        format!(
            "INSERT OR IGNORE INTO info_topics SELECT * FROM info_topics_withdrawn m
             WHERE {named} AND {usable}"
        ),
        format!("DELETE FROM info_topics_withdrawn AS m WHERE {named} AND {usable}"),
    ] {
        tx.prepare_cached(&sql)?.execute([&ids])?;
    }
    Ok(())
}
