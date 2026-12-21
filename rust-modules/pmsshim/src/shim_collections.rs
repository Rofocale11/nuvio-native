//! Nuvio collections storage: one deflated row per profile slot in the one redb file.
//!
//! The document is user content, not a cache: rows survive budget shedding and are removed when
//! the profile is deleted or local data is erased. A legacy plain-JSON row (from before the
//! deflate envelope) is still readable and is repacked on first read. The HTTP routes, sync
//! workers and source resolvers live beside this module as later slices grow it.

use std::io::{Read, Write};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use plx_nuvio_store::{Store, Table};
use plx_stremio::collections::{self, Collection};

/// Envelope format byte. `0x01` is a zlib-compressed canonical collections JSON document.
/// Anything else is either legacy plain JSON (leading whitespace, `[` or `{`) or unreadable.
pub const FORMAT_DEFLATE: u8 = 1;

/// The row key for one profile slot.
pub fn collections_key(profile: u32) -> String {
    format!("profile:{profile}")
}

fn profile_ok(profile: u32) -> Result<(), String> {
    if profile == 0 {
        return Err("invalid collections profile".into());
    }
    Ok(())
}

/// Wrap canonical JSON in the deflate envelope. Kept public for tests and future storage
/// migrations so the format has exactly one encoder.
pub fn encode_collections(collections: &[Collection]) -> Result<Vec<u8>, String> {
    let plain = collections::canonical_json(collections).map_err(|e| e.to_string())?;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(plain.as_bytes()).map_err(|e| e.to_string())?;
    let compressed = encoder.finish().map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(1 + compressed.len());
    out.push(FORMAT_DEFLATE);
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// One decoded row and whether it was stored in the legacy plain form.
pub struct DecodedCollections {
    pub collections: Vec<Collection>,
    pub legacy_plain: bool,
}

/// Decode a stored row. Unknown format bytes, corrupt compressed data and invalid JSON are errors
/// so a caller never mistakes corruption for an empty collection list.
pub fn decode_collections(bytes: &[u8]) -> Result<DecodedCollections, String> {
    if bytes.is_empty() {
        return Err("empty collections row".into());
    }
    if bytes[0] == FORMAT_DEFLATE {
        let mut decoder = ZlibDecoder::new(&bytes[1..]);
        let mut plain = String::new();
        decoder.read_to_string(&mut plain).map_err(|e| format!("collections inflate failed: {e}"))?;
        let collections = collections::try_parse_json(&plain)
            .map_err(|e| format!("collections JSON is invalid: {e}"))?;
        return Ok(DecodedCollections { collections, legacy_plain: false });
    }
    let first = bytes.iter().copied().find(|b| !b.is_ascii_whitespace());
    if matches!(first, Some(b'[') | Some(b'{')) {
        let plain = std::str::from_utf8(bytes).map_err(|e| format!("collections plain row is not UTF-8: {e}"))?;
        let collections = collections::try_parse_json(plain)
            .map_err(|e| format!("collections JSON is invalid: {e}"))?;
        return Ok(DecodedCollections { collections, legacy_plain: true });
    }
    Err("unknown collections envelope format".into())
}

/// Write one profile's collections and verify the row reads back exactly. A failed write or a
/// failed verification restores the previous row (or removes the new one), so callers never report
/// "saved" for a write that did not land.
pub fn save_collections(store: &Store, profile: u32, collections: &[Collection]) -> Result<(), String> {
    profile_ok(profile)?;
    let key = collections_key(profile);
    let bytes = encode_collections(collections)?;
    let previous = store.get(Table::NuvioCollections, &key);
    store.put(Table::NuvioCollections, &key, &bytes)?;
    if store.get(Table::NuvioCollections, &key).as_deref() != Some(bytes.as_slice()) {
        match previous {
            Some(prev) => {
                let _ = store.put(Table::NuvioCollections, &key, &prev);
            }
            None => {
                let _ = store.remove(Table::NuvioCollections, &key);
            }
        }
        return Err("collections write did not verify".into());
    }
    Ok(())
}

/// Read one profile's collections. Missing is `Ok(None)` — it never inherits another profile's
/// slot. A legacy plain row is repacked after a successful read; if that best-effort migration
/// write fails, the already-read value is still returned.
pub fn load_collections(store: &Store, profile: u32) -> Result<Option<Vec<Collection>>, String> {
    profile_ok(profile)?;
    let key = collections_key(profile);
    let Some(bytes) = store.get(Table::NuvioCollections, &key) else {
        return Ok(None);
    };
    let decoded = decode_collections(&bytes)?;
    if decoded.legacy_plain {
        match encode_collections(&decoded.collections) {
            Ok(packed) => {
                if let Err(error) = store.put(Table::NuvioCollections, &key, &packed) {
                    plx_base::eventlog::log(&format!("nuvio collections: legacy repack failed: {error}"));
                }
            }
            Err(error) => {
                plx_base::eventlog::log(&format!("nuvio collections: legacy repack encode failed: {error}"));
            }
        }
    }
    Ok(Some(decoded.collections))
}

/// Remove one profile's durable collections row. Used when a profile slot is deleted.
pub fn delete_collections(store: &Store, profile: u32) -> Result<(), String> {
    profile_ok(profile)?;
    store.remove(Table::NuvioCollections, &collections_key(profile))
}

#[cfg(test)]
mod tests {
    use super::*;
    use plx_stremio::collections::{Collection, CollectionFolder, CollectionSource, AddonSource, TileShape, ViewMode};
    use serde_json::{json, Map, Value};

    fn scratch(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("shim-collections-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    fn sample() -> Vec<Collection> {
        let mut extra = Map::new();
        extra.insert("futureField".into(), json!({"kept": true}));
        vec![Collection {
            id: "c1".into(),
            title: "Discover".into(),
            backdrop_image_url: Some("https://example.invalid/backdrop.webp".into()),
            pin_to_top: true,
            focus_glow_enabled: true,
            view_mode: ViewMode::FollowLayout,
            show_all_tab: true,
            folders: vec![CollectionFolder {
                id: "f1".into(),
                title: "Recommended".into(),
                cover_image_url: Some("https://example.invalid/cover.webp".into()),
                focus_gif_url: Some("https://example.invalid/focus.gif".into()),
                focus_gif_enabled: true,
                cover_emoji: Some("🎯".into()),
                tile_shape: TileShape::Landscape,
                hide_title: false,
                sources: vec![CollectionSource::Addon(AddonSource {
                    addon_id: "aio-metadata".into(),
                    addon_base_url: None,
                    addon_name: Some("AIOMetadata".into()),
                    type_: "movie".into(),
                    catalog_id: "tmdb.top".into(),
                    catalog_name: Some("Top".into()),
                    title: "Top".into(),
                    genre: None,
                    extra: Map::new(),
                })],
                hero_backdrop_url: None,
                hero_video_url: None,
                title_logo_url: None,
                extra: Map::new(),
            }],
            extra,
        }]
    }

    #[test]
    fn round_trip_is_deflated_and_preserves_unknown_fields() {
        let dir = scratch("round-trip");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        let docs = sample();
        save_collections(&store, 1, &docs).expect("save");
        let row = store.get(Table::NuvioCollections, &collections_key(1)).expect("row");
        assert_eq!(row[0], FORMAT_DEFLATE);
        let plain = collections::canonical_json(&docs).unwrap();
        assert!(row.len() < plain.len(), "the envelope is compressed");
        let loaded = load_collections(&store, 1).unwrap().expect("present");
        assert_eq!(loaded, docs);
        assert_eq!(loaded[0].extra["futureField"], json!({"kept": true}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_profile_is_empty_and_never_inherits_another_slot() {
        let dir = scratch("missing-profile");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        save_collections(&store, 1, &sample()).expect("save profile 1");
        assert_eq!(load_collections(&store, 2).unwrap(), None);
        assert!(load_collections(&store, 1).unwrap().is_some());
        assert!(load_collections(&store, 0).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_cleans_one_profile_row_only() {
        let dir = scratch("delete");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        save_collections(&store, 1, &sample()).expect("save profile 1");
        save_collections(&store, 2, &sample()).expect("save profile 2");
        delete_collections(&store, 1).expect("delete profile 1");
        assert_eq!(load_collections(&store, 1).unwrap(), None);
        assert!(load_collections(&store, 2).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_plain_json_is_read_and_repacked_on_first_read() {
        let dir = scratch("legacy");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        let legacy = Value::Array(vec![json!({
            "id": "c", "title": "Legacy", "viewMode": "ROWS",
            "folders": [{
                "id": "f", "title": "F", "tileShape": "WIDE",
                "catalogSources": [
                    {"addonId": "aio-metadata", "type": "movie", "catalogId": "top", "genre": "None"}
                ]
            }]
        })]);
        let plain = serde_json::to_vec(&legacy).unwrap();
        store.put(Table::NuvioCollections, &collections_key(3), &plain).unwrap();
        let loaded = load_collections(&store, 3).unwrap().expect("legacy present");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "Legacy");
        assert_eq!(loaded[0].view_mode, ViewMode::Rows);
        assert_eq!(loaded[0].folders[0].tile_shape, TileShape::Landscape);
        assert!(matches!(loaded[0].folders[0].sources[0], CollectionSource::Addon(_)));
        let repacked = store.get(Table::NuvioCollections, &collections_key(3)).expect("row");
        assert_eq!(repacked[0], FORMAT_DEFLATE, "the plain row was repacked");
        assert_eq!(load_collections(&store, 3).unwrap().unwrap(), loaded);

        // The wrapped `{ "collections": [...] }` legacy envelope is accepted too.
        let wrapped = br#"{"collections":[{"id":"w","title":"Wrapped","folders":[]}]}"#;
        store.put(Table::NuvioCollections, &collections_key(4), wrapped).unwrap();
        let loaded = load_collections(&store, 4).unwrap().unwrap();
        assert_eq!(loaded[0].id, "w");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_rows_are_errors_not_empty_documents() {
        let dir = scratch("corrupt");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        store.put(Table::NuvioCollections, &collections_key(1), b"[not json").unwrap();
        assert!(load_collections(&store, 1).is_err());
        let mut packed = vec![FORMAT_DEFLATE];
        packed.extend_from_slice(b"not a zlib stream");
        store.put(Table::NuvioCollections, &collections_key(2), &packed).unwrap();
        assert!(load_collections(&store, 2).is_err());
        store.put(Table::NuvioCollections, &collections_key(3), &[0x7f, 1, 2]).unwrap();
        assert!(load_collections(&store, 3).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
