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

pub(crate) fn delete_info(tx: &Transaction<'_>, info_id: u32) -> Result<()> {
    tx.prepare_cached("DELETE FROM info_topics WHERE info_id=?1")?
        .execute([info_id])?;
    Ok(())
}

pub(crate) fn delete_topic(tx: &Transaction<'_>, topic_id: u32) -> Result<()> {
    tx.prepare_cached("DELETE FROM info_topics WHERE topic_id=?1")?
        .execute([topic_id])?;
    Ok(())
}
