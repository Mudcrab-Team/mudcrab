//! The topic of every dialogue line and its place there, into `info_topics`
//! (`docs/specs/converters/db-schema.md` section 22). A line (`INFO`) does not name its topic: the
//! plugin stores it in the group of the `DIAL` record, and the record archive does not keep groups.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{Result, Transaction};

use crate::records::ReadResult;

/// Tables owned by this module. A complete snapshot drops and recreates them.
pub(crate) const INFO_TOPIC_TABLES: [&str; 1] = ["info_topics"];

/// DDL for the topic table; `create_tables` executes this.
pub(crate) const INFO_TOPIC_TABLES_SQL: &str = "
CREATE TABLE IF NOT EXISTS info_topics (
    info_id INTEGER PRIMARY KEY,
    topic_id INTEGER NOT NULL,
    position INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_info_topics_topic ON info_topics(topic_id, position);
";

/// The topic of each line, and the position of the line in it.
pub(crate) fn places(decoded: &ReadResult) -> HashMap<u32, (u32, usize)> {
    // A plugin that changes a line does not move it, so the first version gives the place.
    let mut first = HashMap::new();
    for entry in &decoded.history {
        if let Some(line) = entry.form_id
            && entry.accepted
            && entry.record_type == *b"INFO"
        {
            let place = (entry.plugin_index, entry.source_record_offset);
            let known = first.entry(line).or_insert(place);
            *known = place.min(*known);
        }
    }
    let mut topics = BTreeMap::<u32, Vec<_>>::new();
    for (line, record) in &decoded.records {
        let Some(topic) = record.topic_form_id else {
            continue;
        };
        let own = (record.load_order, record.source_record_offset);
        // silent-ok: a line without a history has only this version.
        let place = first.get(line).copied().unwrap_or(own);
        let previous = record
            .fields
            .iter()
            .find(|field| field.signature == *b"PNAM")
            // silent-ok: a link of another size names no line.
            .and_then(|field| field.canonical_bytes.as_slice().try_into().ok())
            .map(u32::from_le_bytes);
        topics
            .entry(topic)
            .or_default()
            .push((place, *line, previous));
    }
    let mut places = HashMap::new();
    for (topic, mut lines) in topics {
        lines.sort_unstable();
        let lines = lines
            .into_iter()
            .map(|(_, line, previous)| (line, previous));
        let ordered = in_order(lines.collect()).into_iter().enumerate();
        places.extend(ordered.map(|(position, line)| (line, (topic, position))));
    }
    places
}

/// Order the lines of a topic in linear time. They come in the order of the plugins with the line
/// that each one says it follows: `None` when it does not say, 0 for the first line of the topic.
fn in_order(lines: Vec<(u32, Option<u32>)>) -> Vec<u32> {
    let n = lines.len();
    let mut next: Vec<Option<usize>> = vec![None; n];
    let mut head: Option<usize> = None;
    let mut tail: Option<usize> = None;
    let mut placed_idx: HashMap<u32, usize> = HashMap::with_capacity(n);
    let mut is_placed = vec![false; n];
    let mut waiting_on: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();

    let place_at_tail = |node: usize,
                         head: &mut Option<usize>,
                         tail: &mut Option<usize>,
                         next: &mut [Option<usize>]| {
        if let Some(t) = *tail {
            next[t] = Some(node);
        } else {
            *head = Some(node);
        }
        *tail = Some(node);
    };
    let place_at_head = |node: usize,
                         head: &mut Option<usize>,
                         tail: &mut Option<usize>,
                         next: &mut [Option<usize>]| {
        next[node] = *head;
        *head = Some(node);
        if tail.is_none() {
            *tail = Some(node);
        }
    };
    let splice_after = |prev: usize,
                        node: usize,
                        tail: &mut Option<usize>,
                        next: &mut [Option<usize>]| {
        next[node] = next[prev];
        next[prev] = Some(node);
        if *tail == Some(prev) {
            *tail = Some(node);
        }
    };

    for (i, &(line, previous)) in lines.iter().enumerate() {
        match previous {
            None => {
                place_at_tail(i, &mut head, &mut tail, &mut next);
                placed_idx.insert(line, i);
                is_placed[i] = true;
                queue.push_back(i);
            }
            Some(0) => {
                place_at_head(i, &mut head, &mut tail, &mut next);
                placed_idx.insert(line, i);
                is_placed[i] = true;
                queue.push_back(i);
            }
            Some(prev_id) => {
                if let Some(&prev_node) = placed_idx.get(&prev_id) {
                    splice_after(prev_node, i, &mut tail, &mut next);
                    placed_idx.insert(line, i);
                    is_placed[i] = true;
                    queue.push_back(i);
                } else {
                    waiting_on.entry(prev_id).or_default().push(i);
                }
            }
        }
        while let Some(ready) = queue.pop_front() {
            let ready_line = lines[ready].0;
            if let Some(children) = waiting_on.remove(&ready_line) {
                for child in children {
                    if !is_placed[child] {
                        splice_after(ready, child, &mut tail, &mut next);
                        placed_idx.insert(lines[child].0, child);
                        is_placed[child] = true;
                        queue.push_back(child);
                    }
                }
            }
        }
    }

    // Any remaining lines name a line not in this topic, or form a cycle.
    for i in 0..n {
        if is_placed[i] {
            continue;
        }
        place_at_tail(i, &mut head, &mut tail, &mut next);
        placed_idx.insert(lines[i].0, i);
        is_placed[i] = true;
        queue.push_back(i);
        while let Some(ready) = queue.pop_front() {
            let ready_line = lines[ready].0;
            if let Some(children) = waiting_on.remove(&ready_line) {
                for child in children {
                    if !is_placed[child] {
                        splice_after(ready, child, &mut tail, &mut next);
                        placed_idx.insert(lines[child].0, child);
                        is_placed[child] = true;
                        queue.push_back(child);
                    }
                }
            }
        }
    }

    let mut ordered = Vec::with_capacity(n);
    let mut cursor = head;
    while let Some(node) = cursor {
        ordered.push(lines[node].0);
        cursor = next[node];
    }
    ordered
}

pub(crate) fn insert(
    tx: &Transaction<'_>,
    line: u32,
    (topic, position): (u32, usize),
) -> Result<()> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO info_topics(info_id, topic_id, position) VALUES (?1, ?2, ?3)",
    )?
    .execute(rusqlite::params![line, topic, position])?;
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

#[cfg(test)]
mod tests {
    use super::in_order;

    #[test]
    fn lines_without_a_previous_line_keep_the_order_of_the_plugins() {
        assert_eq!(in_order(vec![(3, None), (1, None), (2, None)]), [3, 1, 2]);
    }

    #[test]
    fn a_line_goes_right_after_the_one_it_names() {
        // A later plugin puts 9 between 1 and 2, and 8 in front of everything.
        let lines = vec![(1, None), (2, None), (9, Some(1)), (8, Some(0))];
        assert_eq!(in_order(lines), [8, 1, 9, 2]);
        // The named line can come later in the file.
        let chain = vec![(1, Some(0)), (4, Some(3)), (3, Some(2)), (2, Some(1))];
        assert_eq!(in_order(chain), [1, 2, 3, 4]);
    }

    #[test]
    fn a_line_after_an_unknown_one_goes_to_the_end() {
        let lines = vec![(1, Some(77)), (2, None), (3, Some(1))];
        assert_eq!(in_order(lines), [2, 1, 3]);
        assert_eq!(in_order(vec![(1, Some(2)), (2, Some(1))]), [1, 2]);
    }
}
