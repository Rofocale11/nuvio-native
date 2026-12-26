//! Credential-free stream summaries and selection on the in-process Nuvio server.
use super::Client;
use super::client::QueryBuilder;

#[derive(Clone, Default, Debug, PartialEq, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StreamChoice {
    pub index: usize,
    pub label: String,
    /// The stream's file name when the addon or its text supplied one. Shown as the row's title;
    /// `label` is the technical summary used as a fallback when no name is known.
    pub filename: Option<String>,
    pub addon: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub height: Option<u32>,
    pub hdr: String,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub size_bytes: Option<u64>,
    pub bitrate_kbps: Option<u64>,
    /// P2P seeders, read out of the addon's text (`👤 123`, `👤 1.2k`). The shim already sends
    /// it in `/nuvio/streams`; the picker needs it to rank a swarm by whether anybody seeds it.
    pub seeders: Option<u32>,
}

#[derive(Clone, Default, serde::Deserialize)]
pub struct StreamList {
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub streams: Vec<StreamChoice>,
    // a stream-addon fault is not an empty answer. The picker shows a Retry row
    // instead of an empty menu when `failed`, and a partial hint when some addons answered.
    #[serde(default)]
    pub faulted: bool,
    #[serde(default)]
    pub failed: bool,
    #[serde(default, rename = "retryAfterMs")]
    pub retry_after_ms: u32,
    /// The ranked sidecars the shim has so far. The player's background poll appends
    /// the late ones to the playing item; the pickers ignore them.
    #[serde(default)]
    pub subtitles: Vec<StreamSubtitle>,
    #[serde(default, rename = "subtitlesComplete")]
    pub subtitles_complete: bool,
    /// The crowd markers (IntroDB/SkipDB) the shim's caches can already answer, in
    /// PMS shape. The player's poll appends them live; the pickers ignore them.
    #[serde(default)]
    pub markers: Vec<StreamMarker>,
    #[serde(default, rename = "markersComplete")]
    pub markers_complete: bool,
    /// The per-episode cast (series regulars + the episode's guest stars) the shim
    /// resolves in the background once playback starts. Empty while warming or when the
    /// lookup failed (the player keeps the show cast it started with).
    #[serde(default)]
    pub cast: Vec<StreamCast>,
    /// True once the episode-cast leg settled (including a failure, which leaves
    /// `cast` empty so the poll stops and the show cast stands).
    #[serde(default, rename = "castComplete")]
    pub cast_complete: bool,
}

/// One cast entry in a [`StreamList`] answer, in the shim's `Role[]` shape.
#[derive(Clone, Default, Debug, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct StreamCast {
    pub tag: String,
    pub role: String,
    pub thumb: String,
    pub id: i64,
    #[serde(rename = "tagKey")]
    pub tag_key: String,
}

/// One crowd marker in a [`StreamList`] answer, in the shim's PMS shape. Its own
/// cloneable mirror of the models marker (which carries no `Clone`): the player
/// poll converts it at the append site.
#[derive(Clone, Default, Debug, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct StreamMarker {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "startTimeOffset")]
    pub start_time_offset: i64,
    #[serde(rename = "endTimeOffset")]
    pub end_time_offset: i64,
    #[serde(rename = "final")]
    pub is_final: bool,
}

/// One ranked sidecar in a [`StreamList`] answer: the delivery key/codec mirror the
/// Stream row the decision built for it, so a late append is the same row.
#[derive(Clone, Default, Debug, PartialEq, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StreamSubtitle {
    pub id: i64,
    pub lang: String,
    pub title: Option<String>,
    pub selected: bool,
    pub key: Option<String>,
    pub codec: Option<String>,
}

impl Client {
    pub fn is_nuvio(&self) -> bool {
        self.machine_id() == "nuvionative-pmsshim-0001"
            || plx_base::local_server::get().is_some_and(|s| s.origin == self.origin().base())
    }

    /// `retry` asks the shim to drop this item's stream slot and fan out again now,
    /// bypassing the fault backoff. A normal poll leaves the slot alone.
    pub fn nuvio_streams(&self, rk: &str, retry: bool, duration_ms: i64) -> Option<StreamList> {
        if !self.is_nuvio() { return None; }
        let mut q = QueryBuilder::new("/nuvio/streams").str("ratingKey", rk);
        if retry { q = q.int("retry", 1); }
        // The playing file's probed duration, for the poll's marker parse; 0 (unknown)
        // sends nothing and the shim falls back to its row duration.
        q = q.opt_int("durationMs", duration_ms);
        let path = q.build();
        serde_json::from_slice(&self.get_bytes(&path)?).ok()
    }

    /// the shim answers `/library/metadata/{rk}/allLeaves` with every episode of
    /// a show in one hop, built from the already-cached series meta (`shim_pms.rs`'s `leaves()`).
    /// The detail data layer reads it instead of the serial season → season → episode chain so a
    /// show open costs one round trip rather than three. A real PMS has no such route: return None
    /// there so callers take the ordinary `/children` path unchanged.
    pub fn all_leaves(&self, rk: &str) -> Option<super::MediaContainer> {
        if !self.is_nuvio() { return None; }
        self.get_json(&format!("/library/metadata/{rk}/allLeaves"))
    }

    pub fn nuvio_select(&self, rk: &str, index: usize) -> bool {
        if !self.is_nuvio() { return false; }
        let path = QueryBuilder::new("/nuvio/select").str("ratingKey", rk).int("index", index as i64).build();
        self.get_bytes(&path).and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .is_some_and(|v| v["ok"] == true)
    }
}


#[derive(Clone, Copy, Default, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryState { pub signed_in: bool, pub saved: bool }

impl Client {
    pub fn nuvio_library(&self, rk: &str, saved: Option<bool>) -> Option<LibraryState> {
        if !self.is_nuvio() { return None; }
        let mut path = QueryBuilder::new("/nuvio/library").str("ratingKey", rk);
        let method = if let Some(saved) = saved {
            path = path.int("saved", i64::from(saved));
            crate::http::Method::Post
        } else { crate::http::Method::Get };
        serde_json::from_slice(&self.body_2xx(&path.build(), method, &[])?).ok()
    }
}

// the old fork's addon-enable seam, ported verbatim. The screens layer may not
// name `pmsshim` (it is a lower layer and cannot depend on the app), so Settings asks for the
// installed addon list and flips one through this registered control instead. Registration stays
// at boot in the application; no store record is introduced — the shim's own account prefs and
// `AddonBackend` remain the one durable source.
use std::sync::{Arc, OnceLock};

/// Runtime control over the installed addon set, registered by the app at boot (the screens
/// layer may not name `pmsshim` directly). `installed` returns `(key, display name, enabled)`.
/// One Home catalogue for Settings > Home catalogues: its stable key
/// (`addon-id/type/catalog-id`), the shelf heading Home itself shows, the name of
/// the addon it came from, and whether it stands on Home. The list is every
/// Home-eligible catalogue in effective Home order, hidden ones included in
/// place — the page toggles and reorders what it shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeCatalogRow {
    pub key: String,
    pub title: String,
    pub addon: String,
    pub shown: bool,
}

pub trait AddonControl: Send + Sync {
    fn installed(&self) -> Vec<(String, String, bool)>;
    fn set_enabled(&self, key: String, enabled: bool) -> bool;
    /// Settings ▸ Addons ▸ Sync Addons. Pull the account's addon rows and
    /// reconcile locally; returns whether the work was queued. A pull only — never a cloud push.
    fn sync(&self) -> bool;
    /// Settings > Home catalogues' rows, in effective Home order. The default (no
    /// catalogue control registered) answers none, like every quiet seam above.
    fn home_catalogs(&self) -> Vec<HomeCatalogRow> {
        Vec::new()
    }
    /// Whether a Home catalogue preference is in effect (the page's Reset row is
    /// offered while one is recorded, exactly as Library order's is).
    fn home_catalogs_custom(&self) -> bool {
        false
    }
    /// The rows and the custom flag under ONE lock acquisition: a worker landing
    /// between two separate reads would hand the caller a mismatched pair for one
    /// rebuild. The default composes the two reads above for controls that cache
    /// nothing.
    fn home_catalog_snapshot(&self) -> (Vec<HomeCatalogRow>, bool) {
        (self.home_catalogs(), self.home_catalogs_custom())
    }
    /// Record a Home catalogue write: `order` is the catalogue keys in displayed
    /// order, `hidden` the keys switched off among them. Empty order and empty
    /// hidden is Reset. Returns whether the write was taken (queued optimistically
    /// where the control caches, as `set_enabled` does).
    fn set_home_catalogs(&self, _order: Vec<String>, _hidden: Vec<String>) -> bool {
        false
    }
}

static ADDON_CONTROL: OnceLock<Arc<dyn AddonControl>> = OnceLock::new();

pub fn register_addon_control(ctl: Arc<dyn AddonControl>) {
    let _ = ADDON_CONTROL.set(ctl);
}

pub fn installed_addons() -> Vec<(String, String, bool)> {
    ADDON_CONTROL.get().map(|c| c.installed()).unwrap_or_default()
}

pub fn set_addon_enabled(key: String, enabled: bool) -> bool {
    ADDON_CONTROL.get().map(|c| c.set_enabled(key, enabled)).unwrap_or(false)
}

/// the Settings row's Sync action. No-op (false) before the app registers a
/// control, so unit tests and pre-boot screens never invent account work.
pub fn sync_addons() -> bool {
    ADDON_CONTROL.get().map(|c| c.sync()).unwrap_or(false)
}

/// Settings > Home catalogues' rows. No-op (empty) before the app registers a
/// control, so unit tests and pre-boot screens never invent account work.
pub fn home_catalogs() -> Vec<HomeCatalogRow> {
    ADDON_CONTROL.get().map(|c| c.home_catalogs()).unwrap_or_default()
}

/// Whether a Home catalogue preference is in effect.
pub fn home_catalogs_custom() -> bool {
    ADDON_CONTROL.get().is_some_and(|c| c.home_catalogs_custom())
}

/// Record a Home catalogue write (see [`AddonControl::set_home_catalogs`]).
pub fn set_home_catalogs(order: Vec<String>, hidden: Vec<String>) -> bool {
    ADDON_CONTROL.get().is_some_and(|c| c.set_home_catalogs(order, hidden))
}

/// The rows and custom flag as ONE snapshot (see
/// [`AddonControl::home_catalog_snapshot`]).
pub fn home_catalog_snapshot() -> (Vec<HomeCatalogRow>, bool) {
    ADDON_CONTROL.get().map(|c| c.home_catalog_snapshot()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    /// before the app registers its boot control (the state of every unit-test
    /// process) a screen must see an empty addon list and a refused flip, never a panic. The
    /// once-set seam is deliberately quiet rather than fabricating a backend.
    #[test]
    fn addon_control_is_quiet_until_the_app_registers_it() {
        assert!(super::installed_addons().is_empty());
        assert!(!super::set_addon_enabled("https://addon.example/manifest.json".into(), true));
        assert!(!super::sync_addons());
        assert!(super::home_catalogs().is_empty());
        assert!(!super::home_catalogs_custom());
        assert!(!super::set_home_catalogs(vec!["a".into()], Vec::new()));
    }
}

#[cfg(test)]
mod wire_format_tests {
    use super::*;

    #[test]
    fn stream_list_deserializes_the_shims_wire_fields() {
        let raw = serde_json::json!({
            "ratingKey": 123,
            "complete": true,
            "faulted": true,
            "failed": true,
            "retryAfterMs": 2500,
            "subtitlesComplete": true,
            "subtitlesFaulted": false,
            "markersComplete": true,
            "markers": [
                {"type": "intro", "startTimeOffset": 1000, "endTimeOffset": 2000, "final": true}
            ],
            "streams": [{
                "index": 3,
                "label": "1080p",
                "filename": "Movie.1080p.mkv",
                "addon": "Torrentio",
                "name": "Torrentio\n1080p",
                "description": "Movie.1080p.mkv",
                "height": 1080,
                "hdr": "Sdr",
                "videoCodec": "h264",
                "audioCodec": "aac",
                "sizeBytes": 123456,
                "bitrateKbps": 4500,
                "seeders": 42
            }],
            "subtitles": [{
                "id": 7,
                "lang": "en",
                "title": "English",
                "selected": true,
                "key": "/library/streams/7.srt",
                "codec": "srt"
            }]
        });
        let list: StreamList = serde_json::from_value(raw).expect("wire JSON parses");
        assert!(list.complete);
        assert!(list.faulted);
        assert!(list.failed);
        assert_eq!(list.retry_after_ms, 2500);
        assert!(list.subtitles_complete);
        assert!(list.markers_complete);
        assert_eq!(list.markers.len(), 1);
        assert_eq!(list.markers[0].kind, "intro");
        assert_eq!((list.markers[0].start_time_offset, list.markers[0].end_time_offset), (1000, 2000));
        assert!(list.markers[0].is_final);
        let stream = &list.streams[0];
        assert_eq!(stream.index, 3);
        assert_eq!(stream.label, "1080p");
        assert_eq!(stream.filename.as_deref(), Some("Movie.1080p.mkv"));
        assert_eq!(stream.addon.as_deref(), Some("Torrentio"));
        assert_eq!(stream.height, Some(1080));
        assert_eq!(stream.video_codec.as_deref(), Some("h264"));
        assert_eq!(stream.audio_codec.as_deref(), Some("aac"));
        assert_eq!(stream.size_bytes, Some(123456));
        assert_eq!(stream.bitrate_kbps, Some(4500));
        assert_eq!(stream.seeders, Some(42));
        let sub = &list.subtitles[0];
        assert_eq!(sub.id, 7);
        assert_eq!(sub.lang, "en");
        assert_eq!(sub.title.as_deref(), Some("English"));
        assert!(sub.selected);
        assert_eq!(sub.key.as_deref(), Some("/library/streams/7.srt"));
        assert_eq!(sub.codec.as_deref(), Some("srt"));
    }

    #[test]
    fn absent_optional_fields_keep_their_defaults() {
        let list: StreamList = serde_json::from_value(serde_json::json!({"complete": false})).unwrap();
        assert!(!list.complete);
        assert!(list.streams.is_empty());
        assert!(!list.faulted);
        assert!(!list.failed);
        assert_eq!(list.retry_after_ms, 0);
        assert!(!list.subtitles_complete);
        assert!(!list.markers_complete);
    }
}
