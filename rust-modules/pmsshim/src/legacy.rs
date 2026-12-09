//! One-time migration readers for the pre-redb on-disk formats.
//!
//! Everything the old fork persisted as loose files lives here and nowhere else, so the day
//! these readers become deletable is a single-file deletion. Each reader is a pure
//! file-to-rows parse: precedence, write-back and merging stay with the callers in
//! `shim_store`/`shim_account`, exactly as before the move.
//!
//! Sources and precedence (unchanged):
//! - `keys.tsv` — read only when the redb Keys table holds neither layout.
//! - `watch.json` — read only when the stored profile has no watch row.
//! - `meta-cache.jsonl` / `enrich-cache.jsonl` — read only when the redb cache table is empty.
//! - `nuvio-session.json` — read only when no redb session document exists.
//!
//! Removal gate: drop the JSONL file readers once a stable release has shipped whose redb
//! cache tables are non-empty for every install that ever wrote them (a reader whose source
//! table is populated can never fire again). Drop `keys.tsv`/`watch.json`/`nuvio-session.json`
//! on the same evidence. The redb-side legacy rows are NOT covered by that gate and stay in
//! `shim_store`: the whole-table `ids` row migrates inside the Keys constructor's single
//! transaction (dropping it without a ratingKey-stability argument would re-key every
//! persisted title), and pre-envelope raw cache rows are the forward decode path
//! (`decode_cached`), not a file reader.

use std::path::Path;

/// `keys.tsv` lines, verbatim (the caller decodes and re-keys them).
pub(crate) fn keys_tsv(dir: Option<&Path>) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(dir?.join("keys.tsv")).ok()?;
    Some(text.lines().map(str::to_string).collect())
}

/// `watch.json` bytes, verbatim (the caller parses and writes the row forward).
pub(crate) fn watch_json_bytes(dir: Option<&Path>) -> Option<Vec<u8>> {
    std::fs::read(dir?.join("watch.json")).ok()
}

/// `meta-cache.jsonl` rows plus the count of lines that failed to parse.
pub(crate) fn meta_jsonl(dir: Option<&Path>) -> (Vec<crate::shim_store::MetaRow>, usize) {
    let mut rows = Vec::new();
    let mut skipped = 0;
    if let Ok(text) = std::fs::read_to_string(dir.map(|d| d.join("meta-cache.jsonl")).unwrap_or_default()) {
        // `read_to_string` on an empty path errors, matching the old `if let Some(dir)` guard:
        // no dir, no file, no rows.
        for line in text.lines() {
            match serde_json::from_str::<crate::shim_store::MetaRow>(line) {
                Ok(row) => rows.push(row),
                Err(_) => skipped += 1,
            }
        }
    }
    (rows, skipped)
}

/// `enrich-cache.jsonl` rows (unparseable lines are dropped silently, as before).
pub(crate) fn enrich_jsonl(dir: Option<&Path>) -> Vec<crate::shim_store::EnrichRow> {
    let mut rows = Vec::new();
    if let Ok(text) = std::fs::read_to_string(dir.map(|d| d.join("enrich-cache.jsonl")).unwrap_or_default()) {
        for line in text.lines() {
            if let Ok(row) = serde_json::from_str::<crate::shim_store::EnrichRow>(line) {
                rows.push(row);
            }
        }
    }
    rows
}

/// `nuvio-session.json` parsed as a JSON value, verbatim.
pub(crate) fn session_json(path: &Path) -> Option<serde_json::Value> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}
