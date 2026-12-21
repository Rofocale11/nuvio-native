//! Nuvio collections: the shared schema, lenient normalisation and the stable JSON projections
//! used by the account sync RPCs and the durable store.
//!
//! A collection is a user-ordered list of folders; a folder is a list of sources (addon
//! catalogues, TMDB rails or public Trakt lists). The wire shape and defaults follow the official
//! Nuvio clients: NuvioTVSmart's `collectionsStore.js` first, NuvioTV's `CollectionsDataStore.kt`
//! second. [`normalize_collection`] keeps every field this fork does not know yet in `extra`, so a
//! read → edit → write round trip never drops a newer client's data.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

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

}
