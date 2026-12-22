//! Nuvio collections: the shared schema, lenient normalisation and the stable JSON projections
//! used by the account sync RPCs and the durable store.
//!
//! A collection is a user-ordered list of folders; a folder is a list of sources (addon
//! catalogues, TMDB rails or public Trakt lists). The wire shape and defaults follow the official
//! Nuvio clients: NuvioTVSmart's `collectionsStore.js` first, NuvioTV's `CollectionsDataStore.kt`
//! second. [`normalize_collection`] keeps every field this fork does not know yet in `extra`, so a
//! read → edit → write round trip never drops a newer client's data.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::addons_tmdb::{
    tmdb_image_base, TmdbCollection, TmdbCombinedCredits, TmdbCredit, TmdbDiscoverResponse,
    TmdbListDetails, TmdbListItem, TmdbMovie,
};
use crate::model::MetaPreview;
use crate::trakt::{first_trakt_image, TraktImages, TraktListItem, TraktMedia};

/// A collection's folder page layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewMode {
    #[default]
    TabbedGrid,
    Rows,
    FollowLayout,
}

impl ViewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TabbedGrid => "TABBED_GRID",
            Self::Rows => "ROWS",
            Self::FollowLayout => "FOLLOW_LAYOUT",
        }
    }

    pub fn from_wire(value: Option<&Value>) -> Self {
        match string_or_empty(value).to_ascii_uppercase().as_str() {
            "ROWS" => Self::Rows,
            "FOLLOW_LAYOUT" => Self::FollowLayout,
            _ => Self::TabbedGrid,
        }
    }
}

/// A folder card's tile geometry. `WIDE` is the legacy spelling of `LANDSCAPE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TileShape {
    #[default]
    Square,
    Poster,
    Landscape,
}

impl TileShape {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Square => "SQUARE",
            Self::Poster => "POSTER",
            Self::Landscape => "LANDSCAPE",
        }
    }

    pub fn from_wire(value: Option<&Value>) -> Self {
        match string_or_empty(value).to_ascii_uppercase().as_str() {
            "LANDSCAPE" | "WIDE" => Self::Landscape,
            "POSTER" => Self::Poster,
            _ => Self::Square,
        }
    }
}

/// The media kind a TMDB or Trakt source asks for. The stored JSON uses Nuvio's uppercase
/// `MOVIE` / `TV` spelling; provider requests translate it to `movie` / `tv`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MediaType {
    #[default]
    Movie,
    Tv,
}

impl MediaType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "MOVIE",
            Self::Tv => "TV",
        }
    }

    pub fn api_name(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
        }
    }

    pub fn from_wire(value: Option<&Value>, default: Self) -> Self {
        let raw = string_or_empty(value).to_ascii_uppercase();
        if raw.is_empty() {
            return default;
        }
        if raw == "TV" || raw == "SHOW" || raw == "SERIES" {
            Self::Tv
        } else {
            Self::Movie
        }
    }

    pub fn from_api_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "movie" => Some(Self::Movie),
            "tv" | "show" | "series" => Some(Self::Tv),
            _ => None,
        }
    }
}

/// The seven TMDB source kinds the official clients support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TmdbSourceType {
    List,
    Collection,
    Company,
    Network,
    Discover,
    Person,
    Director,
}

impl TmdbSourceType {
    pub const ALL: [Self; 7] = [
        Self::List,
        Self::Collection,
        Self::Company,
        Self::Network,
        Self::Discover,
        Self::Person,
        Self::Director,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::List => "LIST",
            Self::Collection => "COLLECTION",
            Self::Company => "COMPANY",
            Self::Network => "NETWORK",
            Self::Discover => "DISCOVER",
            Self::Person => "PERSON",
            Self::Director => "DIRECTOR",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str().eq_ignore_ascii_case(value.trim()))
    }

    /// The default title official clients show for a source with no title.
    pub fn default_title(self) -> &'static str {
        match self {
            Self::List => "List",
            Self::Collection => "Collection",
            Self::Company => "Company",
            Self::Network => "Network",
            Self::Discover => "Discover",
            Self::Person => "Person",
            Self::Director => "Director",
        }
    }

    pub fn uses_original_sort(self) -> bool {
        matches!(self, Self::List | Self::Collection)
    }
}

/// The 18 nullable TMDB discover filters. `None` means "not sent"; numeric zero is a real value
/// and stays `Some(0)`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TmdbFilters {
    pub with_genres: Option<String>,
    pub without_genres: Option<String>,
    pub release_date_gte: Option<String>,
    pub release_date_lte: Option<String>,
    pub vote_average_gte: Option<f64>,
    pub vote_average_lte: Option<f64>,
    pub vote_count_gte: Option<i64>,
    pub with_original_language: Option<String>,
    pub with_origin_country: Option<String>,
    pub with_keywords: Option<String>,
    pub without_keywords: Option<String>,
    pub with_companies: Option<String>,
    pub without_companies: Option<String>,
    pub with_networks: Option<String>,
    pub year: Option<i64>,
    pub watch_region: Option<String>,
    pub with_watch_providers: Option<String>,
    pub without_watch_providers: Option<String>,
    /// Unknown filter keys preserved for a future client.
    pub extra: Map<String, Value>,
}

impl TmdbFilters {
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("withGenres".into(), json!(self.with_genres));
        out.insert("withoutGenres".into(), json!(self.without_genres));
        out.insert("releaseDateGte".into(), json!(self.release_date_gte));
        out.insert("releaseDateLte".into(), json!(self.release_date_lte));
        out.insert("voteAverageGte".into(), json!(self.vote_average_gte));
        out.insert("voteAverageLte".into(), json!(self.vote_average_lte));
        out.insert("voteCountGte".into(), json!(self.vote_count_gte));
        out.insert("withOriginalLanguage".into(), json!(self.with_original_language));
        out.insert("withOriginCountry".into(), json!(self.with_origin_country));
        out.insert("withKeywords".into(), json!(self.with_keywords));
        out.insert("withoutKeywords".into(), json!(self.without_keywords));
        out.insert("withCompanies".into(), json!(self.with_companies));
        out.insert("withoutCompanies".into(), json!(self.without_companies));
        out.insert("withNetworks".into(), json!(self.with_networks));
        out.insert("year".into(), json!(self.year));
        out.insert("watchRegion".into(), json!(self.watch_region));
        out.insert("withWatchProviders".into(), json!(self.with_watch_providers));
        out.insert("withoutWatchProviders".into(), json!(self.without_watch_providers));
        insert_extras(&mut out, &self.extra, TMDB_FILTER_KEYS);
        Value::Object(out)
    }
}

/// An addon catalogue source. `title` is the label the tab uses; the legacy `catalogSources`
/// projection carries it alongside `catalogName`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AddonSource {
    pub addon_id: String,
    pub addon_base_url: Option<String>,
    pub addon_name: Option<String>,
    pub type_: String,
    pub catalog_id: String,
    pub catalog_name: Option<String>,
    pub title: String,
    pub genre: Option<String>,
    pub extra: Map<String, Value>,
}

impl AddonSource {
    fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("provider".into(), json!("addon"));
        out.insert("addonId".into(), json!(self.addon_id));
        out.insert("addonBaseUrl".into(), json!(self.addon_base_url));
        out.insert("addonName".into(), json!(self.addon_name));
        out.insert("type".into(), json!(self.type_));
        out.insert("catalogId".into(), json!(self.catalog_id));
        out.insert("catalogName".into(), json!(self.catalog_name));
        out.insert("title".into(), json!(self.title));
        out.insert("genre".into(), json!(self.genre));
        insert_extras(&mut out, &self.extra, ADDON_SOURCE_KEYS);
        Value::Object(out)
    }
}

/// A TMDB source row.
#[derive(Clone, Debug, PartialEq)]
pub struct TmdbSource {
    pub source_type: TmdbSourceType,
    pub title: String,
    pub tmdb_id: Option<i64>,
    pub media_type: MediaType,
    pub sort_by: String,
    pub filters: TmdbFilters,
    pub extra: Map<String, Value>,
}

impl TmdbSource {
    fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("provider".into(), json!("tmdb"));
        out.insert("tmdbSourceType".into(), json!(self.source_type.as_str()));
        out.insert("title".into(), json!(self.title));
        out.insert("tmdbId".into(), json!(self.tmdb_id));
        out.insert("mediaType".into(), json!(self.media_type.as_str()));
        out.insert("sortBy".into(), json!(self.sort_by));
        out.insert("filters".into(), self.filters.to_value());
        insert_extras(&mut out, &self.extra, TMDB_SOURCE_KEYS);
        Value::Object(out)
    }
}

/// A public Trakt list source.
#[derive(Clone, Debug, PartialEq)]
pub struct TraktSource {
    pub title: String,
    pub trakt_list_id: i64,
    pub media_type: MediaType,
    pub sort_by: String,
    pub sort_how: String,
    pub extra: Map<String, Value>,
}

impl TraktSource {
    fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("provider".into(), json!("trakt"));
        out.insert("title".into(), json!(self.title));
        out.insert("traktListId".into(), json!(self.trakt_list_id));
        out.insert("mediaType".into(), json!(self.media_type.as_str()));
        out.insert("sortBy".into(), json!(self.sort_by));
        out.insert("sortHow".into(), json!(self.sort_how));
        insert_extras(&mut out, &self.extra, TRAKT_SOURCE_KEYS);
        Value::Object(out)
    }
}

impl TraktSource {
    pub const SORTS: [&'static str; 8] =
        ["rank", "added", "title", "released", "runtime", "popularity", "percentage", "votes"];

    pub fn normalize_sort(value: &str) -> String {
        let raw = value.trim().to_ascii_lowercase();
        Self::SORTS.into_iter().find(|s| *s == raw).unwrap_or("rank").to_string()
    }

    pub fn normalize_sort_how(value: &str) -> String {
        match value.trim().to_ascii_lowercase().as_str() {
            "desc" => "desc".to_string(),
            _ => "asc".to_string(),
        }
    }
}

/// One source in a folder, typed by provider.
#[derive(Clone, Debug, PartialEq)]
pub enum CollectionSource {
    Addon(AddonSource),
    Tmdb(TmdbSource),
    Trakt(TraktSource),
}

impl CollectionSource {
    pub fn provider(&self) -> &'static str {
        match self {
            Self::Addon(_) => "addon",
            Self::Tmdb(_) => "tmdb",
            Self::Trakt(_) => "trakt",
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Addon(source) => &source.title,
            Self::Tmdb(source) => &source.title,
            Self::Trakt(source) => &source.title,
        }
    }

    pub fn is_addon(&self) -> bool {
        matches!(self, Self::Addon(_))
    }

    /// The identity the official editor uses to avoid adding the same source twice.
    pub fn identity(&self) -> String {
        match self {
            Self::Addon(s) => format!("addon:{}:{}:{}", s.addon_id, s.type_, s.catalog_id),
            Self::Tmdb(s) => format!(
                "tmdb:{}:{}",
                s.source_type.as_str(),
                s.tmdb_id.map(|id| id.to_string()).unwrap_or_default()
            ),
            Self::Trakt(s) => format!("trakt:{}", s.trakt_list_id),
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Addon(s) => s.to_value(),
            Self::Tmdb(s) => s.to_value(),
            Self::Trakt(s) => s.to_value(),
        }
    }

    /// Stable source identity for cache keys: the normalised provider fields plus any preserved
    /// extras, independent of the folder or collection that names the source.
    pub fn cache_signature(&self) -> String {
        serde_json::to_string(&self.to_value()).unwrap_or_default()
    }
}

/// The cache key for one resolved source page. Includes the profile, the source signature, the
/// addon role/set fingerprint, and the page number; a configuration or source change misses.
pub fn source_page_cache_key(
    profile: u32,
    backend_fingerprint: &str,
    source: &CollectionSource,
    page: u32,
) -> String {
    format!("{profile}\u{0}{backend_fingerprint}\u{0}{}\u{0}{page}", source.cache_signature())
}

/// Official `roundRobinMerge` over source lists, deduplicating on `type:id` and skipping items
/// without an id. Used by the folder All tab.
pub fn round_robin_merge(lists: &[Vec<crate::model::MetaPreview>]) -> Vec<crate::model::MetaPreview> {
    use std::collections::HashSet;
    let max_len = lists.iter().map(Vec::len).max().unwrap_or(0);
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for index in 0..max_len {
        for list in lists {
            let Some(item) = list.get(index) else { continue };
            if item.id.trim().is_empty() {
                continue;
            }
            let key = format!("{}:{}", item.type_, item.id);
            if seen.insert(key) {
                out.push(item.clone());
            }
        }
    }
    out
}

/// One folder of a collection.
#[derive(Clone, Debug, PartialEq)]
pub struct CollectionFolder {
    pub id: String,
    pub title: String,
    pub cover_image_url: Option<String>,
    pub focus_gif_url: Option<String>,
    pub focus_gif_enabled: bool,
    pub cover_emoji: Option<String>,
    pub tile_shape: TileShape,
    pub hide_title: bool,
    pub sources: Vec<CollectionSource>,
    pub hero_backdrop_url: Option<String>,
    pub hero_video_url: Option<String>,
    pub title_logo_url: Option<String>,
    /// Unknown folder keys (but not the derived legacy `catalogSources` projection).
    pub extra: Map<String, Value>,
}

impl CollectionFolder {
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".into(), json!(self.id));
        out.insert("title".into(), json!(self.title));
        out.insert("coverImageUrl".into(), json!(self.cover_image_url));
        out.insert("focusGifUrl".into(), json!(self.focus_gif_url));
        out.insert("focusGifEnabled".into(), json!(self.focus_gif_enabled));
        out.insert("coverEmoji".into(), json!(self.cover_emoji));
        out.insert("tileShape".into(), json!(self.tile_shape.as_str()));
        out.insert("hideTitle".into(), json!(self.hide_title));
        out.insert(
            "sources".into(),
            Value::Array(self.sources.iter().map(CollectionSource::to_value).collect()),
        );
        out.insert("heroBackdropUrl".into(), json!(self.hero_backdrop_url));
        out.insert("heroVideoUrl".into(), json!(self.hero_video_url));
        out.insert("titleLogoUrl".into(), json!(self.title_logo_url));
        insert_extras(&mut out, &self.extra, FOLDER_KEYS);
        Value::Object(out)
    }

    /// The addon-only projection older clients (notably Android) read from `catalogSources`.
    pub fn catalog_sources_value(&self) -> Value {
        let rows = self
            .sources
            .iter()
            .filter_map(|source| match source {
                CollectionSource::Addon(addon) => {
                    let mut row = Map::new();
                    row.insert("addonId".into(), json!(addon.addon_id));
                    row.insert("addonBaseUrl".into(), json!(addon.addon_base_url));
                    row.insert("addonName".into(), json!(addon.addon_name));
                    row.insert("type".into(), json!(addon.type_));
                    row.insert("catalogId".into(), json!(addon.catalog_id));
                    row.insert("catalogName".into(), json!(addon.catalog_name));
                    let title = if !addon.title.is_empty() {
                        Some(addon.title.as_str())
                    } else {
                        addon.catalog_name.as_deref()
                    };
                    row.insert("title".into(), json!(title));
                    row.insert("genre".into(), json!(addon.genre));
                    Some(Value::Object(row))
                }
                _ => None,
            })
            .collect();
        Value::Array(rows)
    }
}

/// One Nuvio collection.
#[derive(Clone, Debug, PartialEq)]
pub struct Collection {
    pub id: String,
    pub title: String,
    pub backdrop_image_url: Option<String>,
    pub pin_to_top: bool,
    pub focus_glow_enabled: bool,
    pub view_mode: ViewMode,
    pub show_all_tab: bool,
    pub folders: Vec<CollectionFolder>,
    /// Unknown collection keys preserved for a future client.
    pub extra: Map<String, Value>,
}

impl Collection {
    /// The canonical on-device shape: `sources` only, no derived `catalogSources` duplicate.
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".into(), json!(self.id));
        out.insert("title".into(), json!(self.title));
        out.insert("backdropImageUrl".into(), json!(self.backdrop_image_url));
        out.insert("pinToTop".into(), json!(self.pin_to_top));
        out.insert("focusGlowEnabled".into(), json!(self.focus_glow_enabled));
        out.insert("viewMode".into(), json!(self.view_mode.as_str()));
        out.insert("showAllTab".into(), json!(self.show_all_tab));
        out.insert(
            "folders".into(),
            Value::Array(self.folders.iter().map(CollectionFolder::to_value).collect()),
        );
        insert_extras(&mut out, &self.extra, COLLECTION_KEYS);
        Value::Object(out)
    }

    /// What leaves the device and goes to the account: the canonical shape plus the legacy
    /// `catalogSources` projection of every addon source inside each folder.
    pub fn to_export_value(&self) -> Value {
        let mut value = self.to_value();
        let Some(folders) = value.get_mut("folders").and_then(Value::as_array_mut) else {
            return value;
        };
        for (folder, source_folder) in folders.iter_mut().zip(self.folders.iter()) {
            if let Some(object) = folder.as_object_mut() {
                object.insert("catalogSources".into(), source_folder.catalog_sources_value());
            }
        }
        value
    }
}

impl serde::Serialize for TmdbFilters {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.to_value(), serializer)
    }
}

impl serde::Serialize for CollectionSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.to_value(), serializer)
    }
}

impl serde::Serialize for CollectionFolder {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.to_value(), serializer)
    }
}

impl serde::Serialize for Collection {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.to_value(), serializer)
    }
}

const COLLECTION_KEYS: &[&str] = &[
    "id",
    "title",
    "backdropImageUrl",
    "pinToTop",
    "focusGlowEnabled",
    "viewMode",
    "showAllTab",
    "folders",
];

const FOLDER_KEYS: &[&str] = &[
    "id",
    "title",
    "coverImageUrl",
    "focusGifUrl",
    "focusGifEnabled",
    "coverEmoji",
    "tileShape",
    "hideTitle",
    "sources",
    "catalogSources",
    "heroBackdropUrl",
    "heroVideoUrl",
    "titleLogoUrl",
];

const ADDON_SOURCE_KEYS: &[&str] = &[
    "provider",
    "addonId",
    "addon_id",
    "addonBaseUrl",
    "addon_base_url",
    "baseUrl",
    "base_url",
    "addonUrl",
    "url",
    "addonName",
    "addon_name",
    "providerName",
    "type",
    "apiType",
    "api_type",
    "catalogId",
    "catalog_id",
    "catalogName",
    "catalog_name",
    "title",
    "name",
    "genre",
];

const TMDB_SOURCE_KEYS: &[&str] = &[
    "provider",
    "tmdbSourceType",
    "title",
    "tmdbId",
    "mediaType",
    "sortBy",
    "filters",
];

const TRAKT_SOURCE_KEYS: &[&str] =
    &["provider", "title", "traktListId", "mediaType", "sortBy", "sortHow"];

const TMDB_FILTER_KEYS: &[&str] = &[
    "withGenres",
    "withoutGenres",
    "releaseDateGte",
    "releaseDateLte",
    "voteAverageGte",
    "voteAverageLte",
    "voteCountGte",
    "withOriginalLanguage",
    "withOriginCountry",
    "withKeywords",
    "withoutKeywords",
    "withCompanies",
    "withoutCompanies",
    "withNetworks",
    "year",
    "watchRegion",
    "withWatchProviders",
    "withoutWatchProviders",
];

fn insert_extras(out: &mut Map<String, Value>, extra: &Map<String, Value>, known: &[&str]) {
    for (key, value) in extra {
        if !known.contains(&key.as_str()) && !out.contains_key(key) {
            out.insert(key.clone(), value.clone());
        }
    }
}

fn extra_fields(obj: &Map<String, Value>, known: &[&str]) -> Map<String, Value> {
    obj.iter()
        .filter(|(key, _)| !known.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn scalar_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

fn string_or_empty(value: Option<&Value>) -> String {
    value.map(scalar_string).unwrap_or_default()
}

fn string_or_null(value: Option<&Value>) -> Option<String> {
    let text = string_or_empty(value);
    (!text.is_empty()).then_some(text)
}

fn first_non_empty(obj: &Map<String, Value>, keys: &[&str]) -> String {
    keys.iter().map(|key| string_or_empty(obj.get(*key))).find(|s| !s.is_empty()).unwrap_or_default()
}

fn first_non_empty_opt(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    let value = first_non_empty(obj, keys);
    (!value.is_empty()).then_some(value)
}

/// Absent and null take `default`; booleans, numbers and the usual string spellings are accepted.
fn bool_or(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(default),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => default,
        },
        _ => default,
    }
}

fn number_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.parse::<f64>().ok().filter(|f| f.is_finite())
        }
        _ => None,
    }
}

fn number_i64(value: Option<&Value>) -> Option<i64> {
    number_f64(value).map(|f| f.trunc() as i64)
}

fn is_absent_genre(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("null")
}

fn normalize_tmdb_filters(value: Option<&Value>) -> TmdbFilters {
    let Some(raw) = value.and_then(Value::as_object) else {
        return TmdbFilters::default();
    };
    let text = |key: &str| string_or_null(raw.get(key));
    TmdbFilters {
        with_genres: text("withGenres"),
        without_genres: text("withoutGenres"),
        release_date_gte: text("releaseDateGte"),
        release_date_lte: text("releaseDateLte"),
        vote_average_gte: number_f64(raw.get("voteAverageGte")),
        vote_average_lte: number_f64(raw.get("voteAverageLte")),
        vote_count_gte: number_i64(raw.get("voteCountGte")),
        with_original_language: text("withOriginalLanguage"),
        with_origin_country: text("withOriginCountry"),
        with_keywords: text("withKeywords"),
        without_keywords: text("withoutKeywords"),
        with_companies: text("withCompanies"),
        without_companies: text("withoutCompanies"),
        with_networks: text("withNetworks"),
        year: number_f64(raw.get("year")).filter(|y| *y > 0.0).map(|y| y.trunc() as i64),
        watch_region: text("watchRegion"),
        with_watch_providers: text("withWatchProviders"),
        without_watch_providers: text("withoutWatchProviders"),
        extra: extra_fields(raw, TMDB_FILTER_KEYS),
    }
}

fn normalize_addon_source(raw: &Map<String, Value>) -> Option<CollectionSource> {
    let addon_base_url = first_non_empty_opt(
        raw,
        &["addonBaseUrl", "addon_base_url", "baseUrl", "base_url", "addonUrl", "url"],
    );
    let mut addon_id = first_non_empty(raw, &["addonId", "addon_id"]);
    if addon_id.is_empty() {
        addon_id = addon_base_url.clone().unwrap_or_default();
    }
    let type_ = first_non_empty(raw, &["type", "apiType", "api_type"]).to_ascii_lowercase();
    let catalog_id = first_non_empty(raw, &["catalogId", "catalog_id"]);
    if addon_id.is_empty() || type_.is_empty() || catalog_id.is_empty() {
        return None;
    }
    let addon_name = first_non_empty_opt(raw, &["addonName", "addon_name", "providerName"]);
    let catalog_name =
        first_non_empty_opt(raw, &["catalogName", "catalog_name", "title", "name"]);
    let title = first_non_empty(raw, &["title", "catalogName", "catalog_name", "name"]);
    let genre = string_or_null(raw.get("genre")).filter(|g| !is_absent_genre(g));
    Some(CollectionSource::Addon(AddonSource {
        addon_id,
        addon_base_url,
        addon_name,
        type_,
        catalog_id,
        catalog_name,
        title,
        genre,
        extra: extra_fields(raw, ADDON_SOURCE_KEYS),
    }))
}

fn normalize_tmdb_source(raw: &Map<String, Value>) -> Option<CollectionSource> {
    let source_type = TmdbSourceType::parse(&first_non_empty(raw, &["tmdbSourceType"]))?;
    let title = {
        let value = string_or_empty(raw.get("title"));
        if value.is_empty() { source_type.default_title().to_string() } else { value }
    };
    let tmdb_id = if source_type == TmdbSourceType::Discover {
        None
    } else {
        number_i64(raw.get("tmdbId")).filter(|id| *id > 0)
    };
    let media_type = MediaType::from_wire(raw.get("mediaType"), MediaType::Movie);
    let raw_sort = string_or_empty(raw.get("sortBy"));
    let absent_sort = raw_sort.is_empty()
        || raw_sort.eq_ignore_ascii_case("none")
        || raw_sort.eq_ignore_ascii_case("null");
    let sort_by = if absent_sort {
        if source_type.uses_original_sort() { "original".to_string() } else { "popularity.desc".to_string() }
    } else if source_type.uses_original_sort()
        && raw_sort.eq_ignore_ascii_case("popularity.desc")
    {
        "original".to_string()
    } else {
        raw_sort
    };
    Some(CollectionSource::Tmdb(TmdbSource {
        source_type,
        title,
        tmdb_id,
        media_type,
        sort_by,
        filters: normalize_tmdb_filters(raw.get("filters")),
        extra: extra_fields(raw, TMDB_SOURCE_KEYS),
    }))
}

fn normalize_trakt_source(raw: &Map<String, Value>) -> Option<CollectionSource> {
    let trakt_list_id = number_i64(raw.get("traktListId")).filter(|id| *id > 0)?;
    let title = {
        let value = string_or_empty(raw.get("title"));
        if value.is_empty() { format!("List {trakt_list_id}") } else { value }
    };
    let media_type = MediaType::from_wire(raw.get("mediaType"), MediaType::Movie);
    let sort_by = TraktSource::normalize_sort(&string_or_empty(raw.get("sortBy")));
    let sort_how = TraktSource::normalize_sort_how(&string_or_empty(raw.get("sortHow")));
    Some(CollectionSource::Trakt(TraktSource {
        title,
        trakt_list_id,
        media_type,
        sort_by,
        sort_how,
        extra: extra_fields(raw, TRAKT_SOURCE_KEYS),
    }))
}

/// Normalise one source object. Unknown providers and sources missing their provider's required
/// fields return `None`; a bad source never invalidates the rest of the folder.
pub fn normalize_source(value: &Value) -> Option<CollectionSource> {
    let raw = value.as_object()?;
    let provider = {
        let text = string_or_empty(raw.get("provider"));
        if text.is_empty() { "addon".to_string() } else { text.to_ascii_lowercase() }
    };
    match provider.as_str() {
        "addon" => normalize_addon_source(raw),
        "tmdb" => normalize_tmdb_source(raw),
        "trakt" => normalize_trakt_source(raw),
        _ => None,
    }
}

/// Normalise one folder object. A folder without a non-empty id or title is dropped.
pub fn normalize_folder(value: &Value) -> Option<CollectionFolder> {
    let raw = value.as_object()?;
    let id = string_or_empty(raw.get("id"));
    let title = string_or_empty(raw.get("title"));
    if id.is_empty() || title.is_empty() {
        return None;
    }
    let sources = match raw.get("sources") {
        Some(Value::Array(primary)) if !primary.is_empty() => {
            primary.iter().filter_map(normalize_source).collect()
        }
        _ => raw
            .get("catalogSources")
            .and_then(Value::as_array)
            .map(|legacy| {
                legacy.iter().filter_map(|source| {
                    let mut object = source.as_object()?.clone();
                    object.insert("provider".into(), json!("addon"));
                    normalize_source(&Value::Object(object))
                }).collect()
            })
            .unwrap_or_default(),
    };
    Some(CollectionFolder {
        id,
        title,
        cover_image_url: string_or_null(raw.get("coverImageUrl")),
        focus_gif_url: string_or_null(raw.get("focusGifUrl")),
        focus_gif_enabled: bool_or(raw.get("focusGifEnabled"), true),
        cover_emoji: string_or_null(raw.get("coverEmoji")),
        tile_shape: TileShape::from_wire(raw.get("tileShape")),
        hide_title: bool_or(raw.get("hideTitle"), false),
        sources,
        hero_backdrop_url: string_or_null(raw.get("heroBackdropUrl")),
        hero_video_url: string_or_null(raw.get("heroVideoUrl")),
        title_logo_url: string_or_null(raw.get("titleLogoUrl")),
        extra: extra_fields(raw, FOLDER_KEYS),
    })
}

/// Normalise one collection object. A collection without a non-empty id or title is dropped.
pub fn normalize_collection(value: &Value) -> Option<Collection> {
    let raw = value.as_object()?;
    let id = string_or_empty(raw.get("id"));
    let title = string_or_empty(raw.get("title"));
    if id.is_empty() || title.is_empty() {
        return None;
    }
    Some(Collection {
        id,
        title,
        backdrop_image_url: string_or_null(raw.get("backdropImageUrl")),
        pin_to_top: bool_or(raw.get("pinToTop"), false),
        focus_glow_enabled: bool_or(raw.get("focusGlowEnabled"), true),
        view_mode: ViewMode::from_wire(raw.get("viewMode")),
        show_all_tab: bool_or(raw.get("showAllTab"), true),
        folders: raw
            .get("folders")
            .and_then(Value::as_array)
            .map(|folders| folders.iter().filter_map(normalize_folder).collect())
            .unwrap_or_default(),
        extra: extra_fields(raw, COLLECTION_KEYS),
    })
}

/// Largest collections JSON document accepted on import. `data:` artwork lives inside this
/// document; an over-limit import is refused whole so one profile cannot force an unbounded parse.
pub const MAX_COLLECTIONS_JSON_BYTES: usize = 16 * 1024 * 1024;
/// Largest number of collections in one profile document.
pub const MAX_COLLECTIONS: usize = 64;
/// Largest number of folders in one collection.
pub const MAX_COLLECTION_FOLDERS: usize = 512;
/// Largest number of sources in one folder.
pub const MAX_FOLDER_SOURCES: usize = 128;
/// Largest single artwork URL (an 8 MiB image base64-encoded plus its data-URL prefix).
pub const MAX_COLLECTION_ART_URL_CHARS: usize = 12 * 1024 * 1024;

fn count_cap(label: &str, count: usize, cap: usize) -> Result<(), String> {
    if count > cap {
        return Err(format!("{label} count {count} exceeds the limit of {cap}"));
    }
    Ok(())
}

fn validate_art_url(field: &str, url: Option<&str>) -> Result<(), String> {
    let Some(url) = url else { return Ok(()) };
    if url.len() > MAX_COLLECTION_ART_URL_CHARS {
        return Err(format!("{field} exceeds the artwork URL size limit"));
    }
    if url.starts_with("https://") || url.starts_with("data:image/") {
        return Ok(());
    }
    Err(format!("{field} must be an HTTPS or data:image URL"))
}

fn collection_value_array(value: &Value) -> &[Value] {
    match value {
        Value::Array(rows) => rows.as_slice(),
        Value::Object(object) => object.get("collections").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]),
        _ => &[],
    }
}

fn validate_raw_collection_caps(array: &[Value]) -> Result<(), String> {
    count_cap("collection", array.len(), MAX_COLLECTIONS)?;
    for collection in array {
        let Some(object) = collection.as_object() else { continue };
        let Some(folders) = object.get("folders").and_then(Value::as_array) else { continue };
        count_cap("collection folder", folders.len(), MAX_COLLECTION_FOLDERS)?;
        for folder in folders {
            let Some(folder) = folder.as_object() else { continue };
            if let Some(sources) = folder.get("sources").and_then(Value::as_array) {
                count_cap("folder source", sources.len(), MAX_FOLDER_SOURCES)?;
            }
            if let Some(sources) = folder.get("catalogSources").and_then(Value::as_array) {
                count_cap("folder source", sources.len(), MAX_FOLDER_SOURCES)?;
            }
        }
    }
    Ok(())
}

/// Strict normalisation of a payload: either an array of collections or an object with a
/// `collections` array. Duplicate collection ids keep the first position and the last value,
/// matching Android's `associateBy {it.id}`. Unlike [`parse_value`], size/count caps and
/// unsupported artwork URL schemes are errors, never a partial or truncated import.
pub fn try_parse_value(value: &Value) -> Result<Vec<Collection>, String> {
    let encoded = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if encoded.len() > MAX_COLLECTIONS_JSON_BYTES {
        return Err(format!(
            "collections JSON is {} bytes, exceeding the limit of {MAX_COLLECTIONS_JSON_BYTES}",
            encoded.len()
        ));
    }
    let array = collection_value_array(value);
    validate_raw_collection_caps(array)?;
    let mut out: Vec<Collection> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for collection in array.iter().filter_map(normalize_collection) {
        validate_art_url("backdropImageUrl", collection.backdrop_image_url.as_deref())?;
        for folder in &collection.folders {
            validate_art_url("coverImageUrl", folder.cover_image_url.as_deref())?;
            validate_art_url("focusGifUrl", folder.focus_gif_url.as_deref())?;
            validate_art_url("heroBackdropUrl", folder.hero_backdrop_url.as_deref())?;
            validate_art_url("heroVideoUrl", folder.hero_video_url.as_deref())?;
            validate_art_url("titleLogoUrl", folder.title_logo_url.as_deref())?;
        }
        if let Some(index) = positions.get(&collection.id).copied() {
            out[index] = collection;
        } else {
            positions.insert(collection.id.clone(), out.len());
            out.push(collection);
        }
    }
    Ok(out)
}

fn required_string(object: &Map<String, Value>, key: &str) -> Option<String> {
    let value = object.get(key)?.as_str()?.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn is_valid_tile_shape(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_uppercase().as_str(),
        "SQUARE" | "POSTER" | "LANDSCAPE" | "WIDE"
    )
}

fn validate_source_shape(
    source: &Value,
    collection_title: &str,
    folder_title: &str,
    source_index: usize,
) -> Result<(), String> {
    let where_ = format!(
        "Source {source_index} of folder '{folder_title}' in collection '{collection_title}'"
    );
    let object = source.as_object().ok_or_else(|| format!("{where_} must be an object"))?;
    let provider = match object.get("provider") {
        None | Some(Value::Null) => "addon".to_string(),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() { "addon".to_string() } else { trimmed.to_ascii_lowercase() }
        }
        Some(_) => return Err(format!("{where_} has an invalid provider")),
    };
    match provider.as_str() {
        "addon" => {
            for field in ["addonId", "type", "catalogId"] {
                if required_string(object, field).is_none() {
                    return Err(format!("{where_} is missing {field}"));
                }
            }
        }
        "tmdb" => {
            let source_type = required_string(object, "tmdbSourceType")
                .ok_or_else(|| format!("{where_} is missing tmdbSourceType"))?;
            if TmdbSourceType::parse(&source_type).is_none() {
                return Err(format!("{where_} has an invalid tmdbSourceType"));
            }
        }
        "trakt" => {
            let id = match object.get("traktListId") {
                Some(Value::Number(number)) => number.as_i64().or_else(|| number.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
                Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
                _ => None,
            };
            if id.is_none_or(|id| id <= 0) {
                return Err(format!("{where_} is missing a positive numeric traktListId"));
            }
        }
        other => return Err(format!("{where_} has an unsupported provider '{other}'")),
    }
    Ok(())
}

fn validate_folder_shape(
    folder: &Value,
    collection_title: &str,
    folder_index: usize,
) -> Result<(), String> {
    let where_ = format!("Folder {folder_index} of collection '{collection_title}'");
    let object = folder.as_object().ok_or_else(|| format!("{where_} must be an object"))?;
    if required_string(object, "id").is_none() {
        return Err(format!("{where_} is missing an id"));
    }
    let folder_title = required_string(object, "title")
        .ok_or_else(|| format!("{where_} is missing a title"))?;
    if let Some(shape) = object.get("tileShape").filter(|value| !value.is_null()) {
        let valid = shape.as_str().is_some_and(is_valid_tile_shape);
        if !valid {
            return Err(format!(
                "Folder '{folder_title}' in collection '{collection_title}' has an invalid tileShape"
            ));
        }
    }
    let sources = match object.get("sources") {
        Some(Value::Array(sources)) => Some(sources),
        Some(Value::Null) => None,
        Some(_) => {
            return Err(format!(
                "Folder '{folder_title}' in collection '{collection_title}' has invalid sources"
            ));
        }
        None => None,
    };
    let catalog_sources = match object.get("catalogSources") {
        Some(Value::Array(sources)) => Some(sources),
        Some(Value::Null) => None,
        Some(_) => {
            return Err(format!(
                "Folder '{folder_title}' in collection '{collection_title}' has invalid catalogSources"
            ));
        }
        None => None,
    };
    let Some(sources) = sources.or(catalog_sources) else {
        return Err(format!(
            "Folder '{folder_title}' in collection '{collection_title}' is missing sources"
        ));
    };
    for (i, source) in sources.iter().enumerate() {
        validate_source_shape(source, collection_title, &folder_title, i + 1)?;
    }
    Ok(())
}

/// Strict validation matching NuvioTV's `CollectionsDataStore.validateCollectionsJson`, followed
/// by the fork's normalisation, count caps and artwork URL checks. The input MUST be a JSON array
/// of collections; errors name the collection, folder and source by 1-based index or title.
pub fn validate_collections_value(value: &Value) -> Result<Vec<Collection>, String> {
    let array = value
        .as_array()
        .ok_or_else(|| "Collections JSON must be an array".to_string())?;
    if array.is_empty() {
        return Err("Collections JSON must contain at least one collection".into());
    }
    for (collection_index, collection) in array.iter().enumerate() {
        let number = collection_index + 1;
        let object = collection
            .as_object()
            .ok_or_else(|| format!("Collection {number} must be an object"))?;
        let id = required_string(object, "id")
            .ok_or_else(|| format!("Collection {number} is missing an id"))?;
        let title = required_string(object, "title")
            .ok_or_else(|| format!("Collection '{id}' is missing a title"))?;
        let folders = match object.get("folders") {
            Some(Value::Array(folders)) => folders,
            Some(_) => return Err(format!("Collection '{title}' has invalid folders")),
            None => return Err(format!("Collection '{title}' is missing folders")),
        };
        for (folder_index, folder) in folders.iter().enumerate() {
            validate_folder_shape(folder, &title, folder_index + 1)?;
        }
    }
    try_parse_value(value)
}

/// Strict JSON import with the Android editor validation: blank input, malformed JSON, a non-array
/// root, missing required fields and invalid field types are errors that name the offending
/// collection, folder or source. Unknown fields are preserved, duplicates are de-duplicated by
/// collection id (last value wins in first position), and size/count/art caps refuse the document
/// whole.
pub fn validate_collections_json(json: &str) -> Result<Vec<Collection>, String> {
    if json.trim().is_empty() {
        return Err("Collections JSON is empty".into());
    }
    if json.len() > MAX_COLLECTIONS_JSON_BYTES {
        return Err(format!(
            "collections JSON is {} bytes, exceeding the limit of {MAX_COLLECTIONS_JSON_BYTES}",
            json.len()
        ));
    }
    let value: Value = serde_json::from_str(json)
        .map_err(|e| format!("collections JSON is malformed: {e}"))?;
    validate_collections_value(&value)
}

/// Lenient normalisation for callers that already hold a parsed value and cannot fail; cap and
/// URL violations read as an empty document. Import/RPC paths use [`try_parse_value`].
pub fn parse_value(value: &Value) -> Vec<Collection> {
    try_parse_value(value).unwrap_or_default()
}

/// Lenient JSON import, matching `CollectionsStore.importFromJson`: malformed or empty input reads
/// as no collections. Storage and RPC callers that must distinguish corruption use [`try_parse_json`].
pub fn parse_json(json: &str) -> Vec<Collection> {
    try_parse_json(json).unwrap_or_default()
}

/// Strict JSON parse of a payload the caller already trusts as JSON; malformed JSON, over-limit
/// documents and unsupported artwork URLs are errors, not an empty document.
pub fn try_parse_json(json: &str) -> Result<Vec<Collection>, String> {
    if json.trim().is_empty() {
        return Err("collections JSON is empty".into());
    }
    if json.len() > MAX_COLLECTIONS_JSON_BYTES {
        return Err(format!(
            "collections JSON is {} bytes, exceeding the limit of {MAX_COLLECTIONS_JSON_BYTES}",
            json.len()
        ));
    }
    let value: Value = serde_json::from_str(json).map_err(|e| format!("collections JSON is malformed: {e}"))?;
    try_parse_value(&value)
}

/// Canonical on-device value: no derived `catalogSources` duplication.
pub fn canonical_value(collections: &[Collection]) -> Value {
    Value::Array(collections.iter().map(Collection::to_value).collect())
}

/// Account/export value: canonical shape plus the legacy `catalogSources` projection in each
/// folder. This is what `sync_push_collections` sends.
// ---- TMDB collection source resolution (pure) ----------------------------------------------

/// The TMDB language a profile's settings blob names, falling back to `"en"`. The Nuvio
/// profile-settings blob nests feature payloads under `features.tmdb_settings`; earlier local
/// documents may carry the bare key, and both forms are accepted without requiring this build to
/// own the TMDB settings sync.
pub fn tmdb_language_from_settings(extra: &Map<String, Value>) -> String {
    fn nested<'a>(root: &'a Map<String, Value>, path: &[&str]) -> Option<&'a str> {
        let mut current: &'a Value = root.get(*path.first()?)?;
        for key in &path[1..] {
            current = current.get(*key)?;
        }
        current.as_str()
    }
    let found = nested(extra, &["features", "tmdb_settings", "tmdb_language"])
        .or_else(|| nested(extra, &["tmdb_settings", "tmdb_language"]))
        .or_else(|| nested(extra, &["tmdb_language"]))
        .or_else(|| nested(extra, &["features", "tmdb_settings", "language"]))
        .or_else(|| nested(extra, &["tmdbSettings", "language"]));
    normalize_tmdb_language(found.unwrap_or(""))
}

/// Trim and normalize a TMDB language code (`en_us` → `en-US`); blank means the default `"en"`.
pub fn normalize_tmdb_language(value: &str) -> String {
    let normalized = value.trim().replace('_', "-");
    if normalized.is_empty() {
        return "en".to_string();
    }
    let mut parts = normalized.splitn(2, '-');
    let language = parts.next().unwrap_or("").to_ascii_lowercase();
    let language = if language.is_empty() { "en".to_string() } else { language };
    let region = parts.next().unwrap_or("");
    if region.is_empty() {
        return language;
    }
    let region = if region.len() == 2 && region.chars().all(|c| c.is_ascii_alphabetic()) {
        region.to_ascii_uppercase()
    } else {
        region.to_string()
    };
    format!("{language}-{region}")
}

/// Append a non-blank query parameter. Empty strings and absent values are never sent.
pub fn push_tmdb_text(params: &mut Vec<(&'static str, String)>, key: &'static str, value: &str) {
    let value = value.trim();
    if !value.is_empty() {
        params.push((key, value.to_string()));
    }
}

fn push_tmdb_value(params: &mut Vec<(&'static str, String)>, key: &'static str, value: Option<&str>) {
    if let Some(value) = value {
        push_tmdb_text(params, key, value);
    }
}

fn encoded_query_string(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                crate::addon_http::encode_component(key),
                crate::addon_http::encode_component(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Percent-encoded query string from the ordered parameter list.
pub fn tmdb_query_string(params: &[(&str, String)]) -> String {
    encoded_query_string(params)
}

/// A TMDB path with its already-built query parameters attached (no API key: the client adds it).
pub fn tmdb_path_with_query(path: &str, params: &[(&str, String)]) -> String {
    let query = tmdb_query_string(params);
    if query.is_empty() { path.to_string() } else { format!("{path}?{query}") }
}

/// `GET /list/{id}` parameters.
pub fn tmdb_list_params(language: &str, page: u32) -> Vec<(&'static str, String)> {
    let mut params = Vec::new();
    push_tmdb_text(&mut params, "language", &normalize_tmdb_language(language));
    push_tmdb_text(&mut params, "page", &page.max(1).to_string());
    params
}

/// `GET /collection/{id}` parameters.
pub fn tmdb_collection_params(language: &str) -> Vec<(&'static str, String)> {
    let mut params = Vec::new();
    push_tmdb_text(&mut params, "language", &normalize_tmdb_language(language));
    params
}

/// `GET /person/{id}/combined_credits` parameters.
pub fn tmdb_person_credits_params(language: &str) -> Vec<(&'static str, String)> {
    let mut params = Vec::new();
    push_tmdb_text(&mut params, "language", &normalize_tmdb_language(language));
    params
}

/// Network sources always discover TV; every other TMDB source uses its stored media type.
pub fn tmdb_discover_media_type(source: &TmdbSource) -> MediaType {
    if source.source_type == TmdbSourceType::Network { MediaType::Tv } else { source.media_type }
}

/// Map the source's sort value onto the discover endpoint's movie/tv vocabulary.
pub fn tmdb_discover_sort(source: &TmdbSource, media_type: MediaType) -> String {
    let sort = source.sort_by.trim();
    match media_type {
        MediaType::Movie => match sort {
            "first_air_date.desc" => "primary_release_date.desc".to_string(),
            "" => "popularity.desc".to_string(),
            other => {
                if other.eq_ignore_ascii_case("none") || other.eq_ignore_ascii_case("null") {
                    "popularity.desc".to_string()
                } else {
                    other.to_string()
                }
            }
        },
        MediaType::Tv => match sort {
            "primary_release_date.desc" => "first_air_date.desc".to_string(),
            "" => "popularity.desc".to_string(),
            other => {
                if other.eq_ignore_ascii_case("none") || other.eq_ignore_ascii_case("null") {
                    "popularity.desc".to_string()
                } else {
                    other.to_string()
                }
            }
        },
    }
}

/// `GET /discover/movie|tv` parameters for a COMPANY, NETWORK or DISCOVER source. `today` is the
/// network upper bound (`YYYY-MM-DD`). Unset filters are omitted, never serialized as zero.
pub fn tmdb_discover_params(
    source: &TmdbSource,
    language: &str,
    page: u32,
    today: &str,
) -> Vec<(&'static str, String)> {
    let media_type = tmdb_discover_media_type(source);
    let filters = &source.filters;
    let mut params = Vec::new();
    push_tmdb_text(&mut params, "language", &normalize_tmdb_language(language));
    push_tmdb_text(&mut params, "page", &page.max(1).to_string());
    push_tmdb_text(&mut params, "sort_by", &tmdb_discover_sort(source, media_type));

    let company = if source.source_type == TmdbSourceType::Company {
        source.tmdb_id.map(|id| id.to_string())
    } else {
        filters.with_companies.clone()
    };
    push_tmdb_value(&mut params, "with_companies", company.as_deref());

    if media_type == MediaType::Tv {
        let network = if source.source_type == TmdbSourceType::Network {
            source.tmdb_id.map(|id| id.to_string())
        } else {
            filters.with_networks.clone()
        };
        push_tmdb_value(&mut params, "with_networks", network.as_deref());
    }

    let date_lte = filters.release_date_lte.as_deref().map(str::trim).filter(|v| !v.is_empty()).or_else(|| {
        (source.source_type == TmdbSourceType::Network)
            .then(|| today.trim())
            .filter(|v| !v.is_empty())
    });
    match media_type {
        MediaType::Movie => push_tmdb_value(&mut params, "primary_release_date.lte", date_lte),
        MediaType::Tv => push_tmdb_value(&mut params, "first_air_date.lte", date_lte),
    }
    if media_type == MediaType::Tv && source.source_type == TmdbSourceType::Network {
        push_tmdb_text(&mut params, "with_status", "0|3|4");
    }

    if let Some(v) = filters.vote_count_gte {
        params.push(("vote_count.gte", v.to_string()));
    }
    push_tmdb_value(&mut params, "with_genres", filters.with_genres.as_deref());
    match media_type {
        MediaType::Movie => {
            push_tmdb_value(&mut params, "primary_release_date.gte", filters.release_date_gte.as_deref());
        }
        MediaType::Tv => {
            push_tmdb_value(&mut params, "first_air_date.gte", filters.release_date_gte.as_deref());
        }
    }
    if let Some(v) = filters.vote_average_gte {
        params.push(("vote_average.gte", v.to_string()));
    }
    if let Some(v) = filters.vote_average_lte {
        params.push(("vote_average.lte", v.to_string()));
    }
    push_tmdb_value(&mut params, "with_original_language", filters.with_original_language.as_deref());
    push_tmdb_value(&mut params, "with_origin_country", filters.with_origin_country.as_deref());
    push_tmdb_value(&mut params, "with_keywords", filters.with_keywords.as_deref());
    if let Some(year) = filters.year {
        match media_type {
            MediaType::Movie => params.push(("year", year.to_string())),
            MediaType::Tv => params.push(("first_air_date_year", year.to_string())),
        }
    }
    let has_watch_providers = filters.with_watch_providers.as_deref().is_some_and(|v| !v.trim().is_empty())
        || filters.without_watch_providers.as_deref().is_some_and(|v| !v.trim().is_empty());
    if has_watch_providers {
        let region = filters
            .watch_region
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("US");
        push_tmdb_text(&mut params, "watch_region", region);
    }
    push_tmdb_value(&mut params, "with_watch_providers", filters.with_watch_providers.as_deref());
    if filters.with_watch_providers.as_deref().is_some_and(|v| !v.trim().is_empty()) {
        push_tmdb_text(&mut params, "with_watch_monetization_types", "flatrate|free|ads|rent|buy");
    }
    push_tmdb_value(&mut params, "without_companies", filters.without_companies.as_deref());
    push_tmdb_value(&mut params, "without_genres", filters.without_genres.as_deref());
    push_tmdb_value(&mut params, "without_keywords", filters.without_keywords.as_deref());
    push_tmdb_value(&mut params, "without_watch_providers", filters.without_watch_providers.as_deref());
    params
}

/// Parse a TMDB id from a bare number, a TMDB URL path (`/list/123`, `/person/638`, …) or an
/// `?id=123` link. Matching mirrors the official resolver's `parseTmdbId`.
pub fn parse_tmdb_id(input: &str) -> Option<i64> {
    let raw = input.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(id) = raw.parse::<i64>() {
        return Some(id);
    }
    let lower = raw.to_ascii_lowercase();
    let path = ["list/", "collection/", "company/", "network/", "person/"]
        .iter()
        .filter_map(|kind| lower.find(kind).map(|index| (index + kind.len(), *kind)))
        .min_by_key(|(start, _)| *start);
    if let Some((start, _)) = path {
        let digits: String = lower[start..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            if let Ok(id) = digits.parse::<i64>() {
                return Some(id);
            }
        }
    }
    for marker in ["?id=", "&id="] {
        if let Some(index) = lower.find(marker) {
            let start = index + marker.len();
            let digits: String = lower[start..].chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                if let Ok(id) = digits.parse::<i64>() {
                    return Some(id);
                }
            }
        }
    }
    None
}

// ---- Trakt collection source resolution (pure) --------------------------------------------

/// Official Trakt public-list page size (also the folder cursor step).
pub const TRAKT_PAGE_LIMIT: u32 = 50;

/// A Trakt path with its already-built query parameters attached (the client adds auth headers).
pub fn trakt_path_with_query(path: &str, params: &[(&str, String)]) -> String {
    let query = encoded_query_string(params);
    if query.is_empty() { path.to_string() } else { format!("{path}?{query}") }
}

fn trakt_extended_param() -> (&'static str, String) {
    ("extended", "full,images".to_string())
}

/// `GET /lists/{id-or-slug}` parameters.
pub fn trakt_list_details_params() -> Vec<(&'static str, String)> {
    vec![trakt_extended_param()]
}

pub fn trakt_list_details_path(reference: &str) -> String {
    let path = format!("/lists/{}", crate::addon_http::encode_component(reference.trim()));
    trakt_path_with_query(&path, &trakt_list_details_params())
}

/// `GET /lists/{id}/items/{movie|show}` parameters: `extended=full,images`, page, 50-per-page
/// limit, and the normalized sort pair.
pub fn trakt_list_items_params(
    sort_by: &str,
    sort_how: &str,
    page: u32,
) -> Vec<(&'static str, String)> {
    vec![
        trakt_extended_param(),
        ("page", page.max(1).to_string()),
        ("limit", TRAKT_PAGE_LIMIT.to_string()),
        ("sort_by", TraktSource::normalize_sort(sort_by)),
        ("sort_how", TraktSource::normalize_sort_how(sort_how)),
    ]
}

/// The path segment Trakt's list-items endpoint uses for a collection media type.
pub fn trakt_media_type_path(media_type: MediaType) -> &'static str {
    match media_type {
        MediaType::Movie => "movie",
        MediaType::Tv => "show",
    }
}

pub fn trakt_list_items_path(
    list_id: i64,
    media_type: MediaType,
    sort_by: &str,
    sort_how: &str,
    page: u32,
) -> String {
    let path = format!(
        "/lists/{list_id}/items/{}",
        trakt_media_type_path(media_type)
    );
    trakt_path_with_query(&path, &trakt_list_items_params(sort_by, sort_how, page))
}

fn trakt_editor_params(page: u32, limit: u32) -> Vec<(&'static str, String)> {
    vec![
        trakt_extended_param(),
        ("page", page.to_string()),
        ("limit", limit.to_string()),
    ]
}

/// `GET /lists/trending` parameters (editor picker).
pub fn trakt_trending_lists_params() -> Vec<(&'static str, String)> {
    trakt_editor_params(1, 20)
}

pub fn trakt_trending_lists_path() -> String {
    trakt_path_with_query("/lists/trending", &trakt_trending_lists_params())
}

/// `GET /lists/popular` parameters (editor picker).
pub fn trakt_popular_lists_params() -> Vec<(&'static str, String)> {
    trakt_editor_params(1, 20)
}

pub fn trakt_popular_lists_path() -> String {
    trakt_path_with_query("/lists/popular", &trakt_popular_lists_params())
}

/// `GET /search/list` parameters (editor picker).
pub fn trakt_search_lists_params(query: &str) -> Vec<(&'static str, String)> {
    let mut params = Vec::new();
    push_tmdb_text(&mut params, "query", query);
    params.extend(trakt_editor_params(1, 20));
    params
}

pub fn trakt_search_lists_path(query: &str) -> String {
    trakt_path_with_query("/search/list", &trakt_search_lists_params(query))
}

/// Parse a Trakt list input to the reference path segment the API accepts: a bare numeric id, an
/// `?id=`/`&id=` link, `/lists/<id-or-slug>`, `/users/<user>/lists/<slug>`, or a bare slug.
/// Mirrors the official resolver's `parseTraktListPath`.
pub fn parse_trakt_list_path(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(id) = trimmed.parse::<i64>() {
        return (id > 0).then(|| id.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let query_marker = ["?id=", "&id="]
        .iter()
        .filter_map(|marker| lower.find(marker).map(|index| (index, marker.len())))
        .min_by_key(|(index, _)| *index);
    if let Some((index, length)) = query_marker {
        let rest = &trimmed[index + length..];
        let value: String = rest.chars().take_while(|c| !matches!(c, '&' | '#' | '/')).collect();
        if !value.trim().is_empty() {
            return Some(value.trim().to_string());
        }
    }
    let url_list_start = lower
        .find("trakt.tv/lists/")
        .map(|index| index + "trakt.tv/lists/".len())
        .or_else(|| {
            lower.find("trakt.tv/users/").and_then(|user| {
                lower[user..]
                    .find("/lists/")
                    .map(|offset| user + offset + "/lists/".len())
            })
        });
    if let Some(start) = url_list_start {
        let rest = &trimmed[start..];
        let value: String = rest.chars().take_while(|c| !matches!(c, '/' | '?' | '#')).collect();
        if !value.trim().is_empty() {
            return Some(value.trim().to_string());
        }
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Some(trimmed.to_string());
    }
    None
}

/// Parse a numeric Trakt list id from a numeric string or numeric `/lists/N` URL; slugs return
/// `None`, matching `parseTraktListId`.
pub fn parse_trakt_list_id(input: &str) -> Option<i64> {
    let reference = parse_trakt_list_path(input)?;
    reference.parse::<i64>().ok().filter(|id| *id > 0)
}

fn trakt_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn trakt_best_poster(images: &TraktImages) -> Option<String> {
    first_trakt_image(images.poster.as_deref())
        .or_else(|| first_trakt_image(images.fanart.as_deref()))
}

fn trakt_best_backdrop(images: &TraktImages) -> Option<String> {
    first_trakt_image(images.fanart.as_deref())
        .or_else(|| first_trakt_image(images.banner.as_deref()))
        .or_else(|| first_trakt_image(images.thumb.as_deref()))
        .or_else(|| first_trakt_image(images.poster.as_deref()))
}

fn trakt_best_logo(images: &TraktImages) -> Option<String> {
    first_trakt_image(images.logo.as_deref())
        .or_else(|| first_trakt_image(images.clearart.as_deref()))
}

fn trakt_release_info(media: &TraktMedia, series: bool) -> Option<String> {
    if let Some(year) = media.year {
        return Some(year.to_string());
    }
    let date = if series { media.first_aired.as_deref() } else { media.released.as_deref() };
    let trimmed = trakt_trimmed(date)?;
    Some(trimmed.chars().take(4).collect())
}

fn trakt_content_id(ids: &crate::trakt::TraktIds, series: bool) -> Option<String> {
    if let Some(imdb) = trakt_trimmed(ids.imdb.as_deref()) {
        return Some(imdb.to_string());
    }
    if let Some(tmdb) = ids.tmdb.filter(|id| *id > 0) {
        return Some(format!("tmdb:{tmdb}"));
    }
    if let Some(trakt) = ids.trakt.filter(|id| *id > 0) {
        return Some(format!("trakt:{trakt}"));
    }
    let slug = trakt_trimmed(ids.slug.as_deref())?;
    let prefix = if series { "series" } else { "movie" };
    Some(format!("{prefix}:{slug}"))
}

fn preview_from_trakt_media(media: &TraktMedia, series: bool) -> Option<MetaPreview> {
    let name = trakt_trimmed(Some(media.title.as_str()))?.to_string();
    let id = trakt_content_id(&media.ids, series)?;
    let rating = media
        .rating
        .filter(|value| value.is_finite())
        .map(|value| value.to_string());
    Some(MetaPreview {
        id,
        type_: if series { "series" } else { "movie" }.to_string(),
        name,
        poster: trakt_best_poster(&media.images),
        background: trakt_best_backdrop(&media.images),
        logo: trakt_best_logo(&media.images),
        description: trakt_trimmed(media.overview.as_deref()).map(str::to_string),
        release_info: trakt_release_info(media, series),
        imdb_rating: rating,
        genres: media.genres.clone().unwrap_or_default(),
        runtime: media
            .runtime
            .filter(|runtime| *runtime > 0)
            .map(|runtime| format!("{runtime} min")),
        certification: trakt_trimmed(media.certification.as_deref()).map(str::to_string),
        ..MetaPreview::default()
    })
}

/// Map one page of Trakt list items for the source's media type, dropping rows without a title
/// or usable id and de-duplicating on `type:id` in server order.
pub fn trakt_list_previews(items: &[TraktListItem], media_type: MediaType) -> Vec<MetaPreview> {
    let series = media_type == MediaType::Tv;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let media = match media_type {
            MediaType::Movie => item.movie.as_ref(),
            MediaType::Tv => item.show.as_ref(),
        };
        let Some(media) = media else { continue };
        let Some(preview) = preview_from_trakt_media(media, series) else { continue };
        let key = format!("{}:{}", preview.type_, preview.id);
        if seen.insert(key) {
            out.push(preview);
        }
    }
    out
}

#[derive(Clone, Debug)]
struct TmdbCandidate {
    id: u64,
    series: bool,
    name: String,
    poster: Option<String>,
    background: Option<String>,
    overview: Option<String>,
    release_info: Option<String>,
    vote_average: Option<f64>,
    vote_count: Option<i64>,
}

impl TmdbCandidate {
    fn into_preview(self) -> MetaPreview {
        MetaPreview {
            id: format!("tmdb:{}", self.id),
            type_: if self.series { "series" } else { "movie" }.to_string(),
            name: self.name,
            poster: self.poster,
            background: self.background,
            description: self.overview,
            release_info: self.release_info,
            imdb_rating: self
                .vote_average
                .filter(|value| value.is_finite())
                .map(|value| value.to_string()),
            ..MetaPreview::default()
        }
    }
}

fn pick_text<'a>(values: &[Option<&'a str>]) -> Option<&'a str> {
    values
        .iter()
        .flatten()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
}

fn tmdb_image(path: Option<&str>, size: &str) -> Option<String> {
    let path = path?.trim();
    if !path.starts_with('/') {
        return None;
    }
    Some(format!("{}/{size}{path}", tmdb_image_base().trim_end_matches('/')))
}

fn tmdb_poster(poster_path: Option<&str>, backdrop_path: Option<&str>) -> Option<String> {
    tmdb_image(poster_path, "w500").or_else(|| tmdb_image(backdrop_path, "w780"))
}

fn tmdb_release_year(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    Some(value.chars().take(4).collect())
}

fn first_non_blank<'a>(values: &[Option<&'a str>]) -> Option<&'a str> {
    pick_text(values)
}

fn candidate_from_list_item(item: &TmdbListItem, series: bool) -> Option<TmdbCandidate> {
    if item.id == 0 {
        return None;
    }
    let name = first_non_blank(&[
        item.title.as_deref(),
        item.name.as_deref(),
        item.original_title.as_deref(),
        item.original_name.as_deref(),
    ])?;
    // The official preview mapping uses `releaseDate ?: firstAirDate` (not a blank-aware
    // fallback): a present blank movie date stays absent.
    let date = item.release_date.as_deref().or(item.first_air_date.as_deref());
    Some(TmdbCandidate {
        id: item.id,
        series,
        name: name.to_string(),
        poster: tmdb_poster(item.poster_path.as_deref(), item.backdrop_path.as_deref()),
        background: tmdb_image(item.backdrop_path.as_deref(), "w1280"),
        overview: item.overview.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string),
        release_info: tmdb_release_year(date),
        vote_average: item.vote_average,
        vote_count: item.vote_count,
    })
}

fn candidate_from_list_source_item(item: &TmdbListItem) -> Option<TmdbCandidate> {
    let series = item
        .media_type
        .as_deref()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("tv"));
    candidate_from_list_item(item, series)
}

fn candidate_from_discover_item(item: &TmdbListItem, media_type: MediaType) -> Option<TmdbCandidate> {
    let series = media_type == MediaType::Tv;
    let date = match media_type {
        MediaType::Movie => item.release_date.as_deref(),
        MediaType::Tv => item.first_air_date.as_deref(),
    };
    if item.id == 0 {
        return None;
    }
    let name = first_non_blank(&[
        item.title.as_deref(),
        item.name.as_deref(),
        item.original_title.as_deref(),
        item.original_name.as_deref(),
    ])?;
    Some(TmdbCandidate {
        id: item.id,
        series,
        name: name.to_string(),
        poster: tmdb_poster(item.poster_path.as_deref(), item.backdrop_path.as_deref()),
        background: tmdb_image(item.backdrop_path.as_deref(), "w1280"),
        overview: item.overview.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string),
        release_info: tmdb_release_year(date),
        vote_average: item.vote_average,
        vote_count: item.vote_count,
    })
}

fn candidate_from_collection_movie(movie: &TmdbMovie) -> Option<TmdbCandidate> {
    if movie.id == 0 {
        return None;
    }
    // Collection parts name their title only, mirroring `TmdbCollectionSourceResolver`; a blank
    // title drops the part rather than falling back to `original_title`.
    let name = pick_text(&[Some(movie.title.as_str())])?;
    Some(TmdbCandidate {
        id: movie.id,
        series: false,
        name: name.to_string(),
        poster: tmdb_poster(movie.poster_path.as_deref(), movie.backdrop_path.as_deref()),
        background: tmdb_image(movie.backdrop_path.as_deref(), "w1280"),
        overview: movie.overview.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string),
        release_info: tmdb_release_year(movie.release_date.as_deref()),
        vote_average: movie.vote_average,
        vote_count: movie.vote_count,
    })
}

fn credit_matches_media(credit: &TmdbCredit, media_type: MediaType) -> bool {
    let actual = credit.media_type.trim().to_ascii_lowercase();
    match media_type {
        MediaType::Movie => actual == "movie",
        MediaType::Tv => actual == "tv",
    }
}

fn candidate_from_credit(credit: &TmdbCredit, media_type: MediaType) -> Option<TmdbCandidate> {
    if credit.id == 0 || !credit_matches_media(credit, media_type) {
        return None;
    }
    // Person credits fall back from a film's `title` to a show's `name` only (the official
    // resolver uses no `original_*` fallback here).
    let name = first_non_blank(&[
        Some(credit.title.as_str()),
        Some(credit.name.as_str()),
    ])?;
    let date = match media_type {
        MediaType::Movie => credit.release_date.as_deref(),
        MediaType::Tv => credit.first_air_date.as_deref(),
    };
    Some(TmdbCandidate {
        id: credit.id,
        series: media_type == MediaType::Tv,
        name: name.to_string(),
        poster: tmdb_poster(credit.poster_path.as_deref(), credit.backdrop_path.as_deref()),
        background: tmdb_image(credit.backdrop_path.as_deref(), "w1280"),
        overview: credit.overview.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string),
        release_info: tmdb_release_year(date),
        vote_average: credit.vote_average,
        vote_count: credit.vote_count,
    })
}

fn sort_candidates(items: &mut [TmdbCandidate], sort_by: &str) {
    match sort_by.trim() {
        "vote_average.desc" => items.sort_by(|a, b| {
            let rating = b
                .vote_average
                .unwrap_or(-1.0)
                .partial_cmp(&a.vote_average.unwrap_or(-1.0))
                .unwrap_or(Ordering::Equal);
            rating.then_with(|| {
                b.release_info
                    .as_deref()
                    .unwrap_or("")
                    .cmp(a.release_info.as_deref().unwrap_or(""))
            })
        }),
        "vote_count.desc" => items.sort_by(|a, b| {
            let votes = b.vote_count.unwrap_or(-1).cmp(&a.vote_count.unwrap_or(-1));
            votes.then_with(|| {
                b.vote_average
                    .unwrap_or(-1.0)
                    .partial_cmp(&a.vote_average.unwrap_or(-1.0))
                    .unwrap_or(Ordering::Equal)
            })
        }),
        "release_date.desc" | "primary_release_date.desc" | "first_air_date.desc" => {
            items.sort_by(|a, b| {
                b.release_info
                    .as_deref()
                    .unwrap_or("")
                    .cmp(a.release_info.as_deref().unwrap_or(""))
            })
        }
        _ => {}
    }
}

fn dedup_candidates(items: Vec<TmdbCandidate>, by_id_only: bool) -> Vec<TmdbCandidate> {
    let mut seen: HashSet<(bool, u64)> = HashSet::new();
    items
        .into_iter()
        .filter(|item| {
            let key = if by_id_only { (false, item.id) } else { (item.series, item.id) };
            seen.insert(key)
        })
        .collect()
}

fn candidates_to_previews(items: Vec<TmdbCandidate>) -> Vec<MetaPreview> {
    items.into_iter().map(TmdbCandidate::into_preview).collect()
}

/// Map one `/list/{id}` page through the source's sort and de-duplication rules.
pub fn tmdb_list_previews(response: &TmdbListDetails, source: &TmdbSource) -> Vec<MetaPreview> {
    let mut items: Vec<TmdbCandidate> = response
        .items
        .iter()
        .filter_map(candidate_from_list_source_item)
        .collect();
    sort_candidates(&mut items, &source.sort_by);
    candidates_to_previews(dedup_candidates(items, false))
}

/// Map one `/collection/{id}` response: its parts are movies, sorted by the source's sort.
pub fn tmdb_collection_previews(collection: &TmdbCollection, source: &TmdbSource) -> Vec<MetaPreview> {
    let mut items: Vec<TmdbCandidate> =
        collection.parts.iter().filter_map(candidate_from_collection_movie).collect();
    sort_candidates(&mut items, &source.sort_by);
    candidates_to_previews(items)
}

/// Map a person's combined credits through the `PERSON` cast / `DIRECTOR` director-crew rule.
pub fn tmdb_person_previews(credits: &TmdbCombinedCredits, source: &TmdbSource) -> Vec<MetaPreview> {
    let mut items: Vec<TmdbCandidate> = match source.source_type {
        TmdbSourceType::Director => credits
            .crew
            .iter()
            .filter(|credit| credit.job.trim().eq_ignore_ascii_case("Director"))
            .filter_map(|credit| candidate_from_credit(credit, source.media_type))
            .collect(),
        _ => credits
            .cast
            .iter()
            .filter_map(|credit| candidate_from_credit(credit, source.media_type))
            .collect(),
    };
    items = dedup_candidates(items, false);
    sort_candidates(&mut items, &source.sort_by);
    candidates_to_previews(items)
}

/// Map one discover page: all rows share the requested media kind and de-duplicate by id.
pub fn tmdb_discover_previews(
    response: &TmdbDiscoverResponse,
    source: &TmdbSource,
) -> Vec<MetaPreview> {
    let media_type = tmdb_discover_media_type(source);
    let items: Vec<TmdbCandidate> = response
        .results
        .iter()
        .filter_map(|item| candidate_from_discover_item(item, media_type))
        .collect();
    candidates_to_previews(dedup_candidates(items, true))
}

pub fn export_value(collections: &[Collection]) -> Value {
    Value::Array(collections.iter().map(Collection::to_export_value).collect())
}

pub fn export_json(collections: &[Collection]) -> Result<String, serde_json::Error> {
    serde_json::to_string(&export_value(collections))
}

pub fn canonical_json(collections: &[Collection]) -> Result<String, serde_json::Error> {
    serde_json::to_string(&canonical_value(collections))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PERFECT: &str = include_str!("../tests/fixtures/collections_perfect.json");
    const KAPTAIN: &str = include_str!("../tests/fixtures/collections_kaptain.json");
    const MALIKING: &str = include_str!("../tests/fixtures/collections_maliking.json");

    #[test]
    fn defaults_and_normalisation_match_the_official_clients() {
        let mut value = json!({
            "id": " c1 ",
            "title": " Collection ",
            "focusGlowEnabled": false,
            "viewMode": "rows",
            "showAllTab": false,
            "unknownCollectionField": {"kept": true},
            "folders": [
                {
                    "id": "f1",
                    "title": "Folder",
                    "tileShape": "wide",
                    "hideTitle": true,
                    "focusGifEnabled": false,
                    "unknownFolderField": 7,
                    "catalogSources": [
                        {"addonId": "a", "type": "Movie", "catalogId": "top", "genre": "None"}
                    ]
                }
            ]
        });
        value["folders"][0]["catalogSources"] = json!([
            {"addonId": "a", "type": "Movie", "catalogId": "top", "genre": "None"}
        ]);
        let c = normalize_collection(&value).unwrap();
        assert_eq!((c.id.as_str(), c.title.as_str()), ("c1", "Collection"));
        assert!(!c.focus_glow_enabled);
        assert_eq!(c.view_mode, ViewMode::Rows);
        assert!(!c.show_all_tab);
        assert_eq!(c.extra["unknownCollectionField"], json!({"kept": true}));
        let f = &c.folders[0];
        assert_eq!(f.tile_shape, TileShape::Landscape);
        assert!(!f.focus_gif_enabled);
        assert!(f.hide_title);
        assert_eq!(f.extra["unknownFolderField"], json!(7));
        assert!(f.extra.get("catalogSources").is_none(), "legacy projection is derived, never stored");
        let CollectionSource::Addon(source) = &f.sources[0] else { panic!("addon source") };
        assert_eq!(source.type_, "movie");
        assert_eq!(source.genre, None, "literal None is not a genre");
        assert_eq!(source.title, "");
    }

    #[test]
    fn missing_or_empty_required_fields_are_dropped_not_crashed() {
        assert!(normalize_collection(&json!({"id": "", "title": "x"})).is_none());
        assert!(normalize_collection(&json!({"id": "x", "title": " "})).is_none());
        let c = normalize_collection(&json!({
            "id": "c", "title": "C",
            "folders": [
                {"id": "", "title": "bad"},
                {"id": "ok", "title": "Good", "sources": [
                    {"provider": "addon", "addonId": "a", "type": "movie", "catalogId": "c"},
                    {"provider": "tmdb", "tmdbSourceType": "not-a-type"},
                    {"provider": "trakt", "traktListId": -3},
                    {"provider": "future", "whatever": true}
                ]}
            ]
        })).unwrap();
        assert_eq!(c.folders.len(), 1);
        assert_eq!(c.folders[0].sources.len(), 1);
        assert!(normalize_collection(&json!({"id": "c", "title": "C", "focusGlowEnabled": "nope"})).unwrap().focus_glow_enabled);
    }

    #[test]
    fn duplicate_collection_ids_keep_first_position_and_last_value() {
        let parsed = parse_value(&json!([
            {"id": "a", "title": "first", "folders": []},
            {"id": "b", "title": "second", "folders": []},
            {"id": "a", "title": "last", "folders": []}
        ]));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "a");
        assert_eq!(parsed[0].title, "last");
        assert_eq!(parsed[1].id, "b");
    }

    #[test]
    fn sources_prefer_primary_and_fall_back_to_legacy_catalog_sources() {
        let primary_empty = json!({
            "id": "f", "title": "F",
            "sources": [],
            "catalogSources": [{"addonId": "a", "type": "series", "catalogId": "shows"}]
        });
        let normalized = normalize_folder(&primary_empty).unwrap();
        assert_eq!(normalized.sources.len(), 1);
        assert_eq!(normalized.sources[0].identity(), "addon:a:series:shows");

        // A non-empty primary array wins even when every entry is invalid (web behaviour).
        let primary_invalid = json!({
            "id": "f", "title": "F",
            "sources": [{"provider": "addon"}],
            "catalogSources": [{"addonId": "a", "type": "series", "catalogId": "shows"}]
        });
        assert!(normalize_folder(&primary_invalid).unwrap().sources.is_empty());
    }

    #[test]
    fn source_aliases_and_nullable_filters_are_normalised() {
        let addon = normalize_source(&json!({
            "addon_base_url": " https://addon.example/ ",
            "api_type": " SERIES ",
            "catalog_id": " shows ",
            "addon_name": " Name ",
            "title": " Label ",
            "genre": "null",
            "future": 1
        })).unwrap();
        let CollectionSource::Addon(addon) = addon else { panic!("addon") };
        assert_eq!(addon.addon_id, "https://addon.example/");
        assert_eq!(addon.addon_base_url.as_deref(), Some("https://addon.example/"));
        assert_eq!((addon.type_.as_str(), addon.catalog_id.as_str()), ("series", "shows"));
        assert_eq!(addon.addon_name.as_deref(), Some("Name"));
        assert_eq!(addon.title, "Label");
        assert_eq!(addon.genre, None);
        assert_eq!(addon.extra["future"], json!(1));

        let tmdb = normalize_source(&json!({
            "provider": "tmdb",
            "tmdbSourceType": "list",
            "tmdbId": "123",
            "mediaType": "tv",
            "filters": {"voteAverageGte": 0, "voteCountGte": "0", "year": "0", "withGenres": "18", "futureFilter": true}
        })).unwrap();
        let CollectionSource::Tmdb(tmdb) = tmdb else { panic!("tmdb") };
        assert_eq!(tmdb.source_type, TmdbSourceType::List);
        assert_eq!(tmdb.title, "List");
        assert_eq!(tmdb.tmdb_id, Some(123));
        assert_eq!(tmdb.media_type, MediaType::Tv);
        assert_eq!(tmdb.sort_by, "original", "LIST defaults to original order");
        assert_eq!(tmdb.filters.vote_average_gte, Some(0.0), "zero is preserved, not null");
        assert_eq!(tmdb.filters.vote_count_gte, Some(0));
        assert_eq!(tmdb.filters.year, None, "year must be positive");
        assert_eq!(tmdb.filters.with_genres.as_deref(), Some("18"));
        assert_eq!(tmdb.filters.extra["futureFilter"], json!(true));

        let discover = normalize_source(&json!({
            "provider": "tmdb", "tmdbSourceType": "DISCOVER", "tmdbId": 99,
            "sortBy": "vote_average.desc"
        })).unwrap();
        let CollectionSource::Tmdb(discover) = discover else { panic!("tmdb") };
        assert_eq!(discover.tmdb_id, None, "DISCOVER never carries an id");
        assert_eq!(discover.media_type, MediaType::Movie);
        assert_eq!(discover.sort_by, "vote_average.desc");

        let trakt = normalize_source(&json!({
            "provider": "TRAKT", "traktListId": "42", "mediaType": "tv",
            "sortBy": "votes", "sortHow": "DESC", "extraTrakt": "x"
        })).unwrap();
        let CollectionSource::Trakt(trakt) = trakt else { panic!("trakt") };
        assert_eq!((trakt.trakt_list_id, trakt.media_type), (42, MediaType::Tv));
        assert_eq!(trakt.title, "List 42");
        assert_eq!((trakt.sort_by.as_str(), trakt.sort_how.as_str()), ("votes", "desc"));
        assert_eq!(trakt.extra["extraTrakt"], json!("x"));
    }

    #[test]
    fn real_packs_normalise_and_export_with_legacy_projection() {
        let perfect = parse_json(PERFECT);
        assert_eq!(perfect.len(), 8);
        assert_eq!(perfect.iter().map(|c| c.folders.len()).sum::<usize>(), 83);
        let perfect_sources: usize = perfect
            .iter()
            .flat_map(|c| &c.folders)
            .map(|f| f.sources.len())
            .sum();
        assert_eq!(perfect_sources, 174);
        assert!(perfect.iter().all(|c| c.view_mode == ViewMode::FollowLayout));
        let addon_absent_genres = perfect
            .iter()
            .flat_map(|c| &c.folders)
            .flat_map(|f| &f.sources)
            .filter(|s| matches!(s, CollectionSource::Addon(a) if a.genre.is_none()))
            .count();
        assert_eq!(addon_absent_genres, 140, "literal None is not a genre; real genres survive");
        assert!(perfect
            .iter()
            .flat_map(|c| &c.folders)
            .flat_map(|f| &f.sources)
            .any(|s| matches!(s, CollectionSource::Addon(a) if a.genre.as_deref() == Some("Animation"))));
        let exported = export_value(&perfect);
        let first_folder = &exported[0]["folders"][0];
        assert!(first_folder.get("sources").is_some());
        assert_eq!(first_folder["catalogSources"].as_array().unwrap().len(), 2);
        assert!(first_folder["catalogSources"][0].get("provider").is_none());
        assert!(first_folder["catalogSources"][0]["genre"].is_null());

        let kaptain = parse_json(KAPTAIN);
        assert_eq!(kaptain.len(), 11);
        let kaptain_folders: usize = kaptain.iter().map(|c| c.folders.len()).sum();
        assert_eq!(kaptain_folders, 362);
        let mut tmdb = 0usize;
        let mut trakt = 0usize;
        for source in kaptain.iter().flat_map(|c| &c.folders).flat_map(|f| &f.sources) {
            match source {
                CollectionSource::Tmdb(_) => tmdb += 1,
                CollectionSource::Trakt(_) => trakt += 1,
                CollectionSource::Addon(_) => {}
            }
        }
        assert_eq!((tmdb, trakt), (822, 933));

        let maliking = parse_json(MALIKING);
        assert_eq!(maliking.len(), 13);
        let maliking_folders: usize = maliking.iter().map(|c| c.folders.len()).sum();
        assert_eq!(maliking_folders, 247);
        let maliking_sources: usize = maliking
            .iter()
            .flat_map(|c| &c.folders)
            .map(|f| f.sources.len())
            .sum();
        assert_eq!(maliking_sources, 940);
        assert!(maliking
            .iter()
            .all(|c| matches!(c.view_mode, ViewMode::Rows | ViewMode::TabbedGrid)));
        let has_network = maliking.iter().flat_map(|c| &c.folders).flat_map(|f| &f.sources).any(|s| {
            matches!(s, CollectionSource::Tmdb(t) if t.source_type == TmdbSourceType::Network && t.media_type == MediaType::Tv)
        });
        assert!(has_network);

        // Normalising an export payload again is stable and keeps only the canonical shape.
        let round_trip = parse_value(&exported);
        assert_eq!(round_trip, perfect);
    }

    #[test]
    fn unknown_fields_survive_a_round_trip_for_collections_folders_and_sources() {
        let original = json!([{
            "id": "c", "title": "C", "newCollectionFlag": "keep",
            "folders": [{
                "id": "f", "title": "F", "newFolderFlag": 3,
                "sources": [{
                    "provider": "tmdb", "tmdbSourceType": "DISCOVER", "title": "D",
                    "mediaType": "MOVIE", "sortBy": "popularity.desc",
                    "filters": {"withGenres": "18", "newFilter": "keep"},
                    "newSourceFlag": [1, 2]
                }]
            }]
        }]);
        let normalized = parse_value(&original);
        let value = canonical_value(&normalized);
        assert_eq!(value[0]["newCollectionFlag"], json!("keep"));
        assert_eq!(value[0]["folders"][0]["newFolderFlag"], json!(3));
        assert_eq!(value[0]["folders"][0]["sources"][0]["newSourceFlag"], json!([1, 2]));
        assert_eq!(value[0]["folders"][0]["sources"][0]["filters"]["newFilter"], json!("keep"));
        // And another normalise pass is a fixed point.
        assert_eq!(parse_value(&value), normalized);
    }

    #[test]
    fn import_caps_and_artwork_schemes_refuse_the_whole_document() {
        let ok = json!([{
            "id": "c1", "title": "C",
            "backdropImageUrl": "data:image/png;base64,AAAA",
            "folders": [{
                "id": "f1", "title": "F",
                "coverImageUrl": "https://cdn.test/cover.webp",
                "sources": []
            }]
        }]);
        assert!(try_parse_value(&ok).is_ok());

        for bad in ["http://cdn.test/cover.webp", "javascript:alert(1)", "data:text/html,oops"] {
            let doc = json!([{
                "id": "c1", "title": "C",
                "folders": [{"id": "f1", "title": "F", "coverImageUrl": bad, "sources": []}]
            }]);
            assert!(try_parse_value(&doc).is_err(), "{bad} must be refused");
        }
        let too_many_collections: Vec<Value> = (0..=MAX_COLLECTIONS)
            .map(|i| json!({"id": format!("c{i}"), "title": "C", "folders": []}))
            .collect();
        assert!(try_parse_value(&Value::Array(too_many_collections)).is_err());
        let too_many_folders: Vec<Value> = (0..=MAX_COLLECTION_FOLDERS)
            .map(|i| json!({"id": format!("f{i}"), "title": "F", "sources": []}))
            .collect();
        let doc = json!([{"id": "c1", "title": "C", "folders": too_many_folders}]);
        assert!(try_parse_value(&doc).is_err());
        let too_many_sources: Vec<Value> = (0..=MAX_FOLDER_SOURCES)
            .map(|i| json!({"provider": "addon", "addonId": "a", "type": "movie", "catalogId": format!("x{i}")}))
            .collect();
        let doc = json!([{"id": "c1", "title": "C", "folders": [{"id": "f1", "title": "F", "sources": too_many_sources}]}]);
        assert!(try_parse_value(&doc).is_err());
        let doc = json!([{"id": "c1", "title": "C", "folders": [{
            "id": "f1", "title": "F", "sources": [],
            "coverImageUrl": format!("data:image/png;base64,{}", "A".repeat(MAX_COLLECTION_ART_URL_CHARS))
        }]}]);
        assert!(try_parse_value(&doc).is_err(), "one over-limit artwork URL refuses the document");
        let huge = format!("[{}]", " ".repeat(MAX_COLLECTIONS_JSON_BYTES));
        assert!(try_parse_json(&huge).is_err(), "an over-limit document is refused before parsing");
        assert!(try_parse_json("").is_err());
    }

    fn tmdb_source(value: Value) -> TmdbSource {
        match normalize_source(&value).expect("TMDB source") {
            CollectionSource::Tmdb(source) => source,
            other => panic!("expected TMDB source, got {other:?}"),
        }
    }

    fn param<'a>(params: &'a [(&str, String)], key: &str) -> Option<&'a str> {
        params.iter().find(|(name, _)| *name == key).map(|(_, value)| value.as_str())
    }

    #[test]
    fn recorded_tmdb_list_page_maps_sorts_and_dedupes_like_the_official_resolver() {
        let response: TmdbListDetails =
            serde_json::from_str(include_str!("../tests/fixtures/tmdb_list_details.json")).unwrap();
        let original = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "LIST", "tmdbId": 1234, "mediaType": "MOVIE"
        }));
        assert_eq!(original.sort_by, "original");
        let items = tmdb_list_previews(&response, &original);
        let names: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Low Rated", "Show A", "High Rated", "Original Fallback", "Same Id Show"],
            "original order, type:id de-dup (same TMDB id as another kind survives), title fallback"
        );
        assert_eq!(items[0].id, "tmdb:101");
        assert_eq!(items[0].type_, "movie");
        assert_eq!(items[0].description.as_deref(), Some("First movie."), "overview is trimmed");
        assert_eq!(items[0].imdb_rating.as_deref(), Some("6"));
        assert!(items[0].poster.as_deref().unwrap().ends_with("/w500/p101.jpg"));
        assert!(items[0].background.as_deref().unwrap().ends_with("/w1280/b101.jpg"));
        assert_eq!(items[1].type_, "series", "media_type tv maps to series");
        assert_eq!(items[1].name, "Show A");
        assert_eq!(items[1].release_info.as_deref(), Some("2019"));
        assert!(items[1].poster.as_deref().unwrap().ends_with("/w780/b201.jpg"), "poster falls back to w780 backdrop");
        assert_eq!(items[3].name, "Original Fallback", "blank title falls back to original_title");
        assert!(items[4].poster.is_none());

        let by_rating = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "LIST", "tmdbId": 1234,
            "sortBy": "vote_average.desc"
        }));
        let names: Vec<String> = tmdb_list_previews(&response, &by_rating)
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(
            names,
            vec!["High Rated", "Show A", "Original Fallback", "Low Rated", "Same Id Show"]
        );

        let by_votes = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "LIST", "tmdbId": 1234,
            "sortBy": "vote_count.desc"
        }));
        let names: Vec<String> = tmdb_list_previews(&response, &by_votes)
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(
            names,
            vec!["Low Rated", "High Rated", "Show A", "Same Id Show", "Original Fallback"],
            "vote_count desc, then rating desc"
        );

        let by_date = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "LIST", "tmdbId": 1234,
            "sortBy": "first_air_date.desc"
        }));
        let names: Vec<String> = tmdb_list_previews(&response, &by_date)
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(
            names,
            vec!["High Rated", "Low Rated", "Show A", "Original Fallback", "Same Id Show"]
        );
    }

    #[test]
    fn recorded_tmdb_collection_parts_are_movies_with_source_sorting() {
        let collection: TmdbCollection =
            serde_json::from_str(include_str!("../tests/fixtures/tmdb_collection_10.json")).unwrap();
        let original = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "COLLECTION", "tmdbId": 10
        }));
        let items = tmdb_collection_previews(&collection, &original);
        let names: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Part Two", "Part One"],
            "a blank part title is dropped instead of falling back to original_title"
        );
        assert!(items.iter().all(|item| item.type_ == "movie"));
        assert_eq!(items[1].imdb_rating.as_deref(), Some("9"));
        assert!(items[1].poster.as_deref().unwrap().ends_with("/w780/b1.jpg"));

        let by_votes = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "COLLECTION", "tmdbId": 10,
            "sortBy": "vote_count.desc"
        }));
        let names: Vec<String> = tmdb_collection_previews(&collection, &by_votes)
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(names, vec!["Part One", "Part Two"]);

        let by_primary_date = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "COLLECTION", "tmdbId": 10,
            "sortBy": "primary_release_date.desc"
        }));
        let names: Vec<String> = tmdb_collection_previews(&collection, &by_primary_date)
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(names, vec!["Part Two", "Part One"], "release-date sort applies to the parts page");
    }

    #[test]
    fn recorded_tmdb_person_credits_filter_cast_director_and_media_type() {
        let credits: TmdbCombinedCredits = serde_json::from_str(include_str!(
            "../tests/fixtures/tmdb_person_combined_credits.json"
        ))
        .unwrap();
        let person_movie = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "PERSON", "tmdbId": 638, "mediaType": "MOVIE"
        }));
        let names: Vec<String> = tmdb_person_previews(&credits, &person_movie)
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(names, vec!["Film A", "Film C"], "cast only, movie only, de-duplicated");

        let person_movie_rating = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "PERSON", "tmdbId": 638,
            "mediaType": "MOVIE", "sortBy": "vote_average.desc"
        }));
        let names: Vec<String> = tmdb_person_previews(&credits, &person_movie_rating)
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(names, vec!["Film C", "Film A"]);

        let person_tv = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "PERSON", "tmdbId": 638, "mediaType": "TV"
        }));
        let tv = tmdb_person_previews(&credits, &person_tv);
        assert_eq!(tv.len(), 1);
        assert_eq!(tv[0].name, "Show B");
        assert_eq!(tv[0].type_, "series");
        assert_eq!(tv[0].release_info.as_deref(), Some("2015"));
        assert!(tv[0].poster.as_deref().unwrap().ends_with("/w780/b102.jpg"));

        let director = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "DIRECTOR", "tmdbId": 525,
            "mediaType": "MOVIE", "sortBy": "vote_average.desc"
        }));
        let names: Vec<String> = tmdb_person_previews(&credits, &director)
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(names, vec!["Directed Two", "Directed One"], "crew job Director, case-insensitive");

        let director_tv = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "DIRECTOR", "tmdbId": 525, "mediaType": "TV"
        }));
        let tv = tmdb_person_previews(&credits, &director_tv);
        assert_eq!(tv.len(), 1);
        assert_eq!(tv[0].name, "Show B");
    }

    #[test]
    fn recorded_tmdb_discover_pages_map_media_type_and_dedupe_by_id() {
        let movie_response: TmdbDiscoverResponse = serde_json::from_str(include_str!(
            "../tests/fixtures/tmdb_discover_movie.json"
        ))
        .unwrap();
        let movie_source = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "DISCOVER", "mediaType": "MOVIE"
        }));
        let movies = tmdb_discover_previews(&movie_response, &movie_source);
        let names: Vec<&str> = movies.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Discover Film", "Title Wins Over Name", "Original Title Fallback"]
        );
        assert!(movies.iter().all(|item| item.type_ == "movie"));
        assert_eq!(movies[0].id, "tmdb:501");
        assert_eq!(movies[0].description.as_deref(), Some("A discovered movie."));
        assert_eq!(movies[0].release_info.as_deref(), Some("2021"));
        assert_eq!(movies[0].imdb_rating.as_deref(), Some("7.8"));
        assert!(movies[1].poster.as_deref().unwrap().ends_with("/w780/b502.jpg"));
        assert_eq!(movies[1].release_info, None, "blank movie date stays absent");
        assert_eq!(movies[2].name, "Original Title Fallback");

        let tv_response: TmdbDiscoverResponse = serde_json::from_str(include_str!(
            "../tests/fixtures/tmdb_discover_tv.json"
        ))
        .unwrap();
        let tv_source = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "DISCOVER", "mediaType": "TV"
        }));
        let shows = tmdb_discover_previews(&tv_response, &tv_source);
        let names: Vec<&str> = shows.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, vec!["Discover Show", "Original Show Fallback"]);
        assert!(shows.iter().all(|item| item.type_ == "series"));
        assert_eq!(shows[0].release_info.as_deref(), Some("2018"));
        assert_eq!(shows[1].release_info.as_deref(), Some("2014"));
        assert!(shows[1].poster.as_deref().unwrap().ends_with("/w780/b602.jpg"));

        let network_source = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "NETWORK", "tmdbId": 213, "mediaType": "MOVIE"
        }));
        assert_eq!(tmdb_discover_media_type(&network_source), MediaType::Tv);
        let forced = tmdb_discover_previews(&tv_response, &network_source);
        assert!(forced.iter().all(|item| item.type_ == "series"), "NETWORK always maps TV");
    }

    #[test]
    fn tmdb_discover_params_map_filters_sorts_company_network_and_watch_region() {
        let discover = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "DISCOVER", "mediaType": "MOVIE",
            "sortBy": "first_air_date.desc",
            "filters": {
                "withGenres": "18|35", "withoutGenres": "99",
                "releaseDateGte": "2000-01-01", "releaseDateLte": "2024-12-31",
                "voteAverageGte": 0.0, "voteAverageLte": 8.5, "voteCountGte": 0,
                "withOriginalLanguage": "en", "withOriginCountry": "US",
                "withKeywords": "10|20", "withoutKeywords": "30",
                "withCompanies": "420", "withoutCompanies": "1",
                "withNetworks": "213", "year": 2020, "watchRegion": "GB",
                "withWatchProviders": "8|1796", "withoutWatchProviders": "9"
            }
        }));
        let params = tmdb_discover_params(&discover, "en_us", 2, "2026-12-22");
        assert_eq!(param(&params, "language"), Some("en-US"));
        assert_eq!(param(&params, "page"), Some("2"));
        assert_eq!(param(&params, "sort_by"), Some("primary_release_date.desc"));
        assert_eq!(param(&params, "with_companies"), Some("420"));
        assert_eq!(param(&params, "with_networks"), None, "movie discover has no network key");
        assert_eq!(param(&params, "primary_release_date.lte"), Some("2024-12-31"));
        assert_eq!(param(&params, "primary_release_date.gte"), Some("2000-01-01"));
        assert_eq!(param(&params, "first_air_date.lte"), None);
        assert_eq!(param(&params, "with_status"), None);
        assert_eq!(param(&params, "vote_count.gte"), Some("0"));
        assert_eq!(param(&params, "vote_average.gte"), Some("0"));
        assert_eq!(param(&params, "vote_average.lte"), Some("8.5"));
        assert_eq!(param(&params, "with_genres"), Some("18|35"));
        assert_eq!(param(&params, "without_genres"), Some("99"));
        assert_eq!(param(&params, "with_original_language"), Some("en"));
        assert_eq!(param(&params, "with_origin_country"), Some("US"));
        assert_eq!(param(&params, "with_keywords"), Some("10|20"));
        assert_eq!(param(&params, "without_keywords"), Some("30"));
        assert_eq!(param(&params, "year"), Some("2020"));
        assert_eq!(param(&params, "watch_region"), Some("GB"));
        assert_eq!(param(&params, "with_watch_providers"), Some("8|1796"));
        assert_eq!(param(&params, "with_watch_monetization_types"), Some("flatrate|free|ads|rent|buy"));
        assert_eq!(param(&params, "without_companies"), Some("1"));
        assert_eq!(param(&params, "without_watch_providers"), Some("9"));
        let query = tmdb_path_with_query("/discover/movie", &params);
        assert!(query.starts_with("/discover/movie?"), "{query}");
        assert!(query.contains("with_genres=18%7C35"), "{query}");
        assert!(!query.contains("api_key"), "the client adds the key");

        let bare = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "DISCOVER", "mediaType": "TV",
            "filters": {"watchRegion": "GB"}
        }));
        let params = tmdb_discover_params(&bare, "en", 1, "2026-12-22");
        assert_eq!(param(&params, "sort_by"), Some("popularity.desc"));
        for absent in [
            "vote_count.gte", "vote_average.gte", "vote_average.lte", "with_genres",
            "first_air_date.lte", "first_air_date.gte", "watch_region",
            "with_watch_providers", "with_watch_monetization_types", "with_status",
            "first_air_date_year", "year",
        ] {
            assert_eq!(param(&params, absent), None, "{absent} must not be sent when unset");
        }

        let network = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "NETWORK", "tmdbId": 213,
            "mediaType": "MOVIE", "sortBy": "primary_release_date.desc",
            "filters": {"releaseDateGte": "2012-01-01", "withoutGenres": "10763|10767|10766"}
        }));
        assert_eq!(tmdb_discover_sort(&network, MediaType::Tv), "first_air_date.desc");
        let params = tmdb_discover_params(&network, "en", 1, "2026-12-22");
        assert_eq!(param(&params, "with_networks"), Some("213"));
        assert_eq!(param(&params, "first_air_date.lte"), Some("2026-12-22"));
        assert_eq!(param(&params, "first_air_date.gte"), Some("2012-01-01"));
        assert_eq!(param(&params, "with_status"), Some("0|3|4"));
        assert_eq!(param(&params, "without_genres"), Some("10763|10767|10766"));
        assert_eq!(param(&params, "primary_release_date.gte"), None);

        let network_explicit = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "NETWORK", "tmdbId": 213,
            "filters": {"releaseDateLte": "2020-01-01"}
        }));
        let params = tmdb_discover_params(&network_explicit, "en", 1, "2026-12-22");
        assert_eq!(param(&params, "first_air_date.lte"), Some("2020-01-01"));

        let company = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "COMPANY", "tmdbId": 420,
            "mediaType": "MOVIE", "filters": {"withCompanies": "999", "voteCountGte": 30}
        }));
        let params = tmdb_discover_params(&company, "en", 1, "2026-12-22");
        assert_eq!(param(&params, "with_companies"), Some("420"), "COMPANY id wins over filter");
        assert_eq!(param(&params, "vote_count.gte"), Some("30"));

        let tv_discover = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "DISCOVER", "mediaType": "TV",
            "sortBy": "primary_release_date.desc",
            "filters": {"year": 2021, "releaseDateLte": "2023-05-06", "withNetworks": "49"}
        }));
        let params = tmdb_discover_params(&tv_discover, "en", 1, "2026-12-22");
        assert_eq!(param(&params, "sort_by"), Some("first_air_date.desc"));
        assert_eq!(param(&params, "first_air_date_year"), Some("2021"));
        assert_eq!(param(&params, "first_air_date.lte"), Some("2023-05-06"));
        assert_eq!(param(&params, "with_networks"), Some("49"));
        assert_eq!(param(&params, "with_status"), None, "status is NETWORK-only");
        assert_eq!(param(&params, "year"), None);
    }

    #[test]
    fn tmdb_id_parsing_and_language_settings_match_the_reference_rules() {
        assert_eq!(parse_tmdb_id(" 603 "), Some(603));
        assert_eq!(parse_tmdb_id("https://www.themoviedb.org/list/1234?language=en"), Some(1234));
        assert_eq!(parse_tmdb_id("https://www.themoviedb.org/COLLECTION/10-saga"), Some(10));
        assert_eq!(parse_tmdb_id("https://www.themoviedb.org/company/420?x=1"), Some(420));
        assert_eq!(parse_tmdb_id("https://www.themoviedb.org/network/213"), Some(213));
        assert_eq!(parse_tmdb_id("https://www.themoviedb.org/person/638"), Some(638));
        assert_eq!(parse_tmdb_id("https://www.themoviedb.org/search?query=x&id=42"), Some(42));
        assert_eq!(parse_tmdb_id("https://example.test/?ID=44"), Some(44));
        assert_eq!(parse_tmdb_id("not-an-id"), None);
        assert_eq!(parse_tmdb_id(""), None);

        assert_eq!(normalize_tmdb_language("  en_us "), "en-US");
        assert_eq!(normalize_tmdb_language(""), "en");
        let empty = Map::new();
        assert_eq!(tmdb_language_from_settings(&empty), "en");
        let nested = json!({"features": {"tmdb_settings": {"tmdb_language": "it_it"}}});
        assert_eq!(tmdb_language_from_settings(nested.as_object().unwrap()), "it-IT");
        let bare = json!({"tmdb_language": "fr"});
        assert_eq!(tmdb_language_from_settings(bare.as_object().unwrap()), "fr");
        let legacy = json!({"tmdbSettings": {"language": "de-DE"}});
        assert_eq!(tmdb_language_from_settings(legacy.as_object().unwrap()), "de-DE");
        let blank = json!({"tmdb_language": "   "});
        assert_eq!(tmdb_language_from_settings(blank.as_object().unwrap()), "en");
    }


    #[test]
    fn recorded_trakt_pages_map_to_previews_with_the_official_id_and_image_rules() {
        let movies: Vec<TraktListItem> = serde_json::from_str(include_str!(
            "../tests/fixtures/trakt_list_items_movies.json"
        ))
        .unwrap();
        let previews = trakt_list_previews(&movies, MediaType::Movie);
        assert_eq!(previews.len(), 2);
        let first = &previews[0];
        assert_eq!(first.id, "tt0111161");
        assert_eq!(first.type_, "movie");
        assert_eq!(first.name, "The Shawshank Redemption");
        assert_eq!(first.poster.as_deref(), Some("https://media.trakt.tv/movies/234/medium/poster.webp"));
        assert_eq!(first.background.as_deref(), Some("https://media.trakt.tv/movies/234/medium/fanart.webp"));
        assert_eq!(first.logo.as_deref(), Some("https://media.trakt.tv/movies/234/medium/logo.webp"));
        assert_eq!(first.release_info.as_deref(), Some("1994"));
        assert!(first.imdb_rating.as_deref().unwrap().starts_with("9.16"), "{:?}", first.imdb_rating);
        assert_eq!(first.runtime.as_deref(), Some("142 min"));
        assert_eq!(first.certification.as_deref(), Some("R"));
        assert!(first.genres.contains(&"drama".to_string()));
        assert!(first.description.as_deref().unwrap().contains("Andy Dufresne"));

        let shows: Vec<TraktListItem> = serde_json::from_str(include_str!(
            "../tests/fixtures/trakt_list_items_shows.json"
        ))
        .unwrap();
        let previews = trakt_list_previews(&shows, MediaType::Tv);
        assert_eq!(previews.len(), 2);
        let first = &previews[0];
        assert_eq!(first.id, "tt44113382");
        assert_eq!(first.type_, "series");
        assert_eq!(first.name, "Death of the Pastor's Wife");
        assert_eq!(first.poster.as_deref(), Some("https://media.trakt.tv/shows/327172/medium/poster.webp"));
        assert_eq!(first.background.as_deref(), Some("https://media.trakt.tv/shows/327172/medium/fanart.webp"));
        assert_eq!(first.release_info.as_deref(), Some("2026"));
        assert_eq!(first.runtime.as_deref(), Some("40 min"));
        assert_eq!(first.certification.as_deref(), Some("TV-MA"));
    }

    #[test]
    fn trakt_preview_ids_dedup_and_image_fallbacks_match_the_reference_rules() {
        let item = |value: Value| -> TraktListItem { serde_json::from_value(value).unwrap() };
        let movies = vec![
            item(json!({"type": "movie", "movie": {
                "title": "IMDb", "year": 2020, "ids": {"imdb": "tt1234567", "tmdb": 9, "trakt": 8},
                "images": {"fanart": ["media.trakt.tv/fanart.webp"], "clearart": ["media.trakt.tv/clearart.png"]}
            }})),
            item(json!({"type": "movie", "movie": {
                "title": "TMDB", "ids": {"tmdb": 70, "trakt": 8},
                "overview": "  ", "runtime": 0, "certification": " ",
                "images": {"banner": ["media.trakt.tv/banner.webp"], "poster": []}
            }})),
            item(json!({"type": "movie", "movie": {
                "title": "Trakt", "ids": {"trakt": 8}
            }})),
            item(json!({"type": "movie", "movie": {
                "title": "Slug Movie", "released": "2021-05-01", "ids": {"slug": "slug-movie"}
            }})),
            item(json!({"type": "movie", "movie": {
                "title": "IMDb", "year": 2020, "ids": {"imdb": "tt1234567"}
            }})),
            item(json!({"type": "movie", "movie": {"title": "No IDs", "ids": {}}})),
            item(json!({"type": "movie", "movie": {"title": "   ", "ids": {"trakt": 99}}})),
        ];
        let previews = trakt_list_previews(&movies, MediaType::Movie);
        let ids: Vec<&str> = previews.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["tt1234567", "tmdb:70", "trakt:8", "movie:slug-movie"]);
        assert_eq!(previews[0].poster.as_deref(), Some("https://media.trakt.tv/fanart.webp"));
        assert_eq!(previews[0].background.as_deref(), Some("https://media.trakt.tv/fanart.webp"));
        assert_eq!(previews[0].logo.as_deref(), Some("https://media.trakt.tv/clearart.png"));
        assert_eq!(previews[1].background.as_deref(), Some("https://media.trakt.tv/banner.webp"));
        assert_eq!(previews[1].description, None);
        assert_eq!(previews[1].runtime, None);
        assert_eq!(previews[1].certification, None);
        assert_eq!(previews[3].release_info.as_deref(), Some("2021"));
        assert_eq!(previews[0].release_info.as_deref(), Some("2020"));

        let shows = vec![
            item(json!({"type": "show", "show": {
                "title": "Slug Show", "first_aired": "2020-04-05", "ids": {"slug": "slug-show"}
            }})),
            item(json!({"type": "show", "show": {
                "title": "Thumb Show", "ids": {"trakt": 5},
                "images": {"thumb": ["//media.trakt.tv/thumb.webp"]}
            }})),
        ];
        let previews = trakt_list_previews(&shows, MediaType::Tv);
        assert_eq!(previews[0].id, "series:slug-show");
        assert_eq!(previews[0].release_info.as_deref(), Some("2020"));
        assert_eq!(previews[1].id, "trakt:5");
        assert_eq!(previews[1].background.as_deref(), Some("https://media.trakt.tv/thumb.webp"));
    }

    #[test]
    fn trakt_paths_params_and_input_parsing_match_the_reference_rules() {
        assert_eq!(
            trakt_list_items_params("bogus", "DESC", 0),
            vec![
                ("extended", "full,images".to_string()),
                ("page", "1".to_string()),
                ("limit", "50".to_string()),
                ("sort_by", "rank".to_string()),
                ("sort_how", "desc".to_string()),
            ]
        );
        assert_eq!(
            trakt_list_items_path(77, MediaType::Tv, "votes", "nope", 2),
            "/lists/77/items/show?extended=full%2Cimages&page=2&limit=50&sort_by=votes&sort_how=asc"
        );
        assert_eq!(
            trakt_list_details_path("weekend"),
            "/lists/weekend?extended=full%2Cimages"
        );
        assert!(trakt_trending_lists_path().contains("page=1"));
        assert!(trakt_trending_lists_path().contains("limit=20"));
        assert!(trakt_popular_lists_path().contains("limit=20"));
        let search = trakt_search_lists_path(" sci-fi & tv ");
        assert!(search.starts_with("/search/list?"), "{search}");
        assert!(search.contains("query=sci-fi%20%26%20tv"), "{search}");
        assert!(search.contains("limit=20"), "{search}");

        assert_eq!(parse_trakt_list_path(" 123 ").as_deref(), Some("123"));
        assert_eq!(parse_trakt_list_path("-3"), None);
        assert_eq!(parse_trakt_list_path("https://trakt.tv/lists/456").as_deref(), Some("456"));
        assert_eq!(
            parse_trakt_list_path("https://trakt.tv/users/nuvio/lists/weekend/items").as_deref(),
            Some("weekend")
        );
        assert_eq!(
            parse_trakt_list_path("https://trakt.tv/lists/x?foo=1&id=77&bar=2").as_deref(),
            Some("77")
        );
        assert_eq!(parse_trakt_list_path("my-list_2").as_deref(), Some("my-list_2"));
        assert_eq!(parse_trakt_list_path("https://example.test/no-list"), None);
        assert_eq!(parse_trakt_list_path("   "), None);
        assert_eq!(parse_trakt_list_id("123"), Some(123));
        assert_eq!(parse_trakt_list_id("https://trakt.tv/lists/456"), Some(456));
        assert_eq!(parse_trakt_list_id("https://trakt.tv/users/nuvio/lists/weekend"), None);
    }


    #[test]
    fn strict_editor_validation_names_collection_folder_and_source_errors() {
        let valid = json!([{
            "id": "c1", "title": "Collection", "viewMode": "TABBED_GRID",
            "unknownCollectionField": {"kept": true},
            "folders": [{
                "id": "f1", "title": "Folder", "tileShape": "POSTER",
                "sources": [
                    {"provider": "addon", "addonId": "a", "type": "movie", "catalogId": "top"},
                    {"provider": "tmdb", "tmdbSourceType": "DISCOVER", "mediaType": "TV"},
                    {"provider": "trakt", "traktListId": 77, "mediaType": "MOVIE"}
                ]
            }]
        }]);
        let parsed = validate_collections_value(&valid).expect("valid document");
        assert_eq!(parsed[0].extra["unknownCollectionField"], json!({"kept": true}));

        assert_eq!(
            validate_collections_value(&json!({"collections": []})).unwrap_err(),
            "Collections JSON must be an array"
        );
        assert_eq!(
            validate_collections_value(&json!([])).unwrap_err(),
            "Collections JSON must contain at least one collection"
        );
        assert!(validate_collections_json("  ").unwrap_err().contains("empty"));
        assert!(validate_collections_json("{bad").unwrap_err().contains("malformed"));

        let err = validate_collections_value(&json!([{"title": "X", "folders": []}])).unwrap_err();
        assert_eq!(err, "Collection 1 is missing an id");
        let err = validate_collections_value(&json!([{"id": "c1", "folders": []}])).unwrap_err();
        assert_eq!(err, "Collection 'c1' is missing a title");
        let err = validate_collections_value(&json!([{"id": "c1", "title": "C"}])).unwrap_err();
        assert_eq!(err, "Collection 'C' is missing folders");
        let err = validate_collections_value(&json!([
            {"id": "c1", "title": "C", "folders": [{"title": "F", "sources": []}]}
        ])).unwrap_err();
        assert_eq!(err, "Folder 1 of collection 'C' is missing an id");
        let err = validate_collections_value(&json!([
            {"id": "c1", "title": "C", "folders": [{"id": "f1", "sources": []}]}
        ])).unwrap_err();
        assert_eq!(err, "Folder 1 of collection 'C' is missing a title");
        let err = validate_collections_value(&json!([
            {"id": "c1", "title": "C", "folders": [{"id": "f1", "title": "F"}]}
        ])).unwrap_err();
        assert_eq!(err, "Folder 'F' in collection 'C' is missing sources");
        let err = validate_collections_value(&json!([
            {"id": "c1", "title": "C", "folders": [{
                "id": "f1", "title": "F", "tileShape": "TALL", "sources": []
            }]}
        ])).unwrap_err();
        assert_eq!(err, "Folder 'F' in collection 'C' has an invalid tileShape");
        let err = validate_collections_value(&json!([
            {"id": "c1", "title": "C", "folders": [{
                "id": "f1", "title": "F", "sources": [
                    {"provider": "addon", "type": "movie", "catalogId": "top"}
                ]
            }]}
        ])).unwrap_err();
        assert!(err.contains("Source 1 of folder 'F' in collection 'C' is missing addonId"), "{err}");
        let err = validate_collections_value(&json!([
            {"id": "c1", "title": "C", "folders": [{
                "id": "f1", "title": "F", "sources": [{"provider": "tmdb", "tmdbSourceType": "NOPE"}]
            }]}
        ])).unwrap_err();
        assert!(err.contains("Source 1 of folder 'F' in collection 'C' has an invalid tmdbSourceType"), "{err}");
        let err = validate_collections_value(&json!([
            {"id": "c1", "title": "C", "folders": [{
                "id": "f1", "title": "F", "sources": [{"provider": "trakt", "traktListId": 0}]
            }]}
        ])).unwrap_err();
        assert!(err.contains("Source 1 of folder 'F' in collection 'C' is missing a positive numeric traktListId"), "{err}");
        let err = validate_collections_value(&json!([
            {"id": "c1", "title": "C", "folders": [{
                "id": "f1", "title": "F", "sources": [{"provider": "mystery"}]
            }]}
        ])).unwrap_err();
        assert!(err.contains("Source 1 of folder 'F' in collection 'C' has an unsupported provider 'mystery'"), "{err}");
        // Artwork URLs are still checked by the fork's cap/scheme pass after shape validation.
        let err = validate_collections_value(&json!([
            {"id": "c1", "title": "C", "backdropImageUrl": "http://insecure.example/x.jpg", "folders": []}
        ])).unwrap_err();
        assert!(err.contains("backdropImageUrl must be an HTTPS or data:image URL"), "{err}");
        // The legacy `catalogSources` projection satisfies the required sources property.
        validate_collections_value(&json!([
            {"id": "legacy", "title": "Legacy", "folders": [{
                "id": "f1", "title": "F",
                "catalogSources": [{"addonId": "a", "type": "movie", "catalogId": "top"}]
            }]}
        ])).expect("legacy catalogSources accepted");
    }
}
