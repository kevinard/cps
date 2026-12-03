use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use super::{Entry, Manifest, RECORDS};
use crate::model::digest;

/// Merge an account database changed on both sides, if its records allow it.
///
/// Returns the merged contents, and whether the running file's metadata
/// replaces the trial's because only the running system changed it.
pub(super) fn merge_record_file(
    path: &str,
    base: &Manifest,
    ours: &Manifest,
    theirs: &Manifest,
) -> Result<Option<(Vec<u8>, bool)>> {
    if !RECORDS.contains(&path) {
        return Ok(None);
    }
    let (Some(o), Some(t)) = (ours.entries.get(path), theirs.entries.get(path)) else {
        return Ok(None);
    };
    let (Some(o_meta), Some(t_meta)) = (o.metadata(), t.metadata()) else {
        return Ok(None);
    };
    // Only the contents merge. Metadata changed on both sides is a conflict.
    let b_meta = base.entries.get(path).and_then(Entry::metadata);
    if o_meta != t_meta && b_meta != Some(o_meta) && b_meta != Some(t_meta) {
        return Ok(None);
    }
    let running_metadata = o_meta != t_meta && b_meta == Some(t_meta);
    // A database that existed at the base but did not parse merges nothing.
    let empty = BTreeMap::new();
    let base_records = match base.record_digests.get(path) {
        Some(digests) => digests,
        None if base.entries.contains_key(path) => return Ok(None),
        None => &empty,
    };
    let (Some(ours_text), Some(theirs_text)) = (ours.record(path)?, theirs.record(path)?) else {
        return Ok(None);
    };
    let Some(merged) = merge_records(base_records, &ours_text, &theirs_text) else {
        return Ok(None);
    };
    // Accounts that each side added on its own can take the same free ID.
    if matches!(path, "etc/passwd" | "etc/group") && !unique_ids(&merged) {
        return Ok(None);
    }
    Ok(Some((merged, running_metadata)))
}

/// Whether no two records share the numeric ID in their third field.
pub(super) fn unique_ids(text: &[u8]) -> bool {
    let mut ids = BTreeSet::new();
    text.split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .all(|line| {
            line.split(|byte| *byte == b':')
                .nth(2)
                .is_some_and(|id| ids.insert(id))
        })
}

type Records<'a> = Vec<(&'a [u8], &'a [u8])>;

fn parse_records(text: &[u8]) -> Option<Records<'_>> {
    let mut records = Vec::new();
    let mut keys = BTreeSet::new();
    let body = text.strip_suffix(b"\n").unwrap_or(text);
    if body.is_empty() {
        return Some(records);
    }
    for line in body.split(|byte| *byte == b'\n') {
        let key = line.split(|byte| *byte == b':').next()?;
        if key.is_empty() || key.len() == line.len() || !keys.insert(key) {
            return None;
        }
        records.push((key, line));
    }
    Some(records)
}

/// Merge colon-separated account records keyed by their first field.
///
/// Each record takes the side that changed it. The trial's order is kept and
/// records only the running system added are appended in their order. A
/// record changed differently on both sides, a duplicate key or a line
/// without a key makes the whole file a conflict.
/// The digest of each record of an account database, by name, or `None`
/// when the database does not parse as records.
pub(super) fn record_digests(text: &[u8]) -> Option<BTreeMap<String, String>> {
    Some(
        parse_records(text)?
            .into_iter()
            .map(|(key, line)| (String::from_utf8_lossy(key).into_owned(), digest(line)))
            .collect(),
    )
}

/// Merge account databases record by record. `base` holds the digest of
/// each record at the merge base.
pub(super) fn merge_records(
    base: &BTreeMap<String, String>,
    ours: &[u8],
    theirs: &[u8],
) -> Option<Vec<u8>> {
    let base_of = |key: &[u8]| base.get(&*String::from_utf8_lossy(key));
    let unchanged = |line: Option<&&[u8]>, base: Option<&String>| match (line, base) {
        (None, None) => true,
        (Some(line), Some(base)) => digest(line) == *base,
        _ => false,
    };
    let ours_records = parse_records(ours)?;
    let ours: BTreeMap<_, _> = ours_records.iter().copied().collect();
    let theirs_records = parse_records(theirs)?;
    let theirs_keys: BTreeSet<_> = theirs_records.iter().map(|(key, _)| *key).collect();
    let mut lines = Vec::new();
    for (key, line) in &theirs_records {
        let (b, o) = (base_of(key), ours.get(key));
        if unchanged(o, b) || o == Some(line) {
            lines.push(*line);
        } else if unchanged(Some(line), b) {
            lines.extend(o);
        } else {
            return None;
        }
    }
    for (key, line) in &ours_records {
        if theirs_keys.contains(key) {
            continue;
        }
        match base_of(key) {
            // The trial removed a record that the running system kept as it was.
            Some(b) if digest(line) == *b => {}
            Some(_) => return None,
            None => lines.push(*line),
        }
    }
    let mut merged = lines.join(&b'\n');
    if !merged.is_empty() {
        merged.push(b'\n');
    }
    Some(merged)
}
