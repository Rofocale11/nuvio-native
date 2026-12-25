//! Stremio addon protocol types (https://github.com/Stremio/stremio-addon-sdk/tree/master/docs/api).
//! Field names follow the wire format; unknown fields are ignored.

/// A provider answer that can tell "nobody had anything" from "a provider failed".
///
/// The old `Vec`-returning fetch methods could not: an addon that timed out and an addon that
/// honestly answered `{"streams":[]}` both looked like an empty vector, so a transient outage
/// could be cached as "this title has no streams". `faulted` means at least one provider did not
/// answer; rows that did arrive are still useful, but they are partial, not final.
#[derive(Clone, Debug, Default)]
pub struct Fetch<T> {
    pub rows: Vec<T>,
    pub faulted: bool,
    /// Providers that answered successfully, and providers that were asked.
    pub answered: usize,
    pub asked: usize,
}

impl<T> Fetch<T> {
    pub fn ok(rows: Vec<T>, answered: usize, asked: usize) -> Self {
        Fetch { rows, faulted: false, answered, asked }
    }
    pub fn with_fault(rows: Vec<T>, answered: usize, asked: usize) -> Self {
        Fetch { rows, faulted: true, answered, asked }
    }
}

use serde::{Deserialize, Serialize};

/// `"movie"`, `"series"`, `"channel"`, `"tv"`, or anything an addon declares.
pub type ContentType = String;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub description: Option<String>,
    pub logo: Option<String>,
    /// Either plain names (`"stream"`) or objects; normalised by [`Manifest::resources`].
    #[serde(rename = "resources")]
    pub raw_resources: Vec<serde_json::Value>,
    pub types: Vec<ContentType>,
    pub id_prefixes: Option<Vec<String>>,
    pub catalogs: Vec<CatalogDecl>,
    pub behavior_hints: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceDecl {
    pub name: String,
    pub types: Option<Vec<ContentType>>,
    pub id_prefixes: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CatalogDecl {
    /// `apiType` is the field name in Nuvio's cached (already-mapped) manifests.
    #[serde(rename = "type", alias = "apiType")]
    pub type_: ContentType,
    pub id: String,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub name: Option<String>,
    #[serde(deserialize_with = "crate::lenient::extras")]
    pub extra: Vec<ExtraDecl>,
    /// Legacy form of `extra[].isRequired`.
    pub extra_required: Vec<String>,
    pub extra_supported: Vec<String>,
    /// The addon's `showInHome`: when ANY catalog of an addon sets it explicitly, Nuvio puts on
    /// Home only the ones set to true.
    #[serde(deserialize_with = "crate::lenient::opt_bool")]
    pub show_in_home: Option<bool>,
    /// Page size for `skip` paging, when the addon declares one.
    #[serde(deserialize_with = "crate::lenient::opt_u32")]
    pub page_size: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExtraDecl {
    pub name: String,
    pub is_required: bool,
    pub options: Vec<String>,
}

/// An installed addon: where it lives plus its manifest.
/// `Debug` prints the transport URL as host only: configured addon URLs (AIOStreams, Torrentio
/// with debrid) embed credentials, and logs must never carry them.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Addon {
    /// Base URL, WITHOUT the trailing `/manifest.json` (that is how Stremio and Nuvio store it).
    pub transport_url: String,
    pub manifest: Manifest,
    /// User disabled it without uninstalling.
    pub disabled: bool,
    /// The user's display-name override (Nuvio's `name` column), when set.
    pub display_name: Option<String>,
}

impl std::fmt::Debug for Addon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Addon")
            .field("transport_url", &redact_url(&self.transport_url))
            .field("id", &self.manifest.id)
            .field("name", &self.manifest.name)
            .field("disabled", &self.disabled)
            .field("display_name", &self.display_name)
            .finish()
    }
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("url", &self.url.as_deref().map(redact_url))
            .field("info_hash", &self.info_hash)
            .field("file_idx", &self.file_idx)
            .field("external_url", &self.external_url.as_deref().map(redact_url))
            .field("name", &self.name)
            .field("title", &self.title)
            .field("description", &self.description)
            .field("behavior_hints", &self.behavior_hints)
            .field("subtitles", &self.subtitles.len())
            .field("addon_name", &self.addon_name)
            .finish()
    }
}

/// `scheme://host` of a URL, for logs: never the path or query, which carry addon configuration
/// and credentials.
pub fn redact_url(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (s, r),
        None => return "<url>".to_string(),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}://{host}")
}

impl Addon {
    /// What the UI calls this addon: the override, else the manifest name, else the id.
    pub fn label(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(Some(self.manifest.name.as_str()).filter(|s| !s.trim().is_empty()))
            .unwrap_or(&self.manifest.id)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MetaPreview {
    pub id: String,
    #[serde(rename = "type")]
    pub type_: ContentType,
    pub name: String,
    pub poster: Option<String>,
    pub background: Option<String>,
    pub logo: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub description: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub release_info: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub imdb_rating: Option<String>,
    /// Optional provider scores returned by metadata addons (MDBList's wire shapes).
    pub ratings: serde_json::Value,
    #[serde(rename = "mdbListRatings")]
    pub mdb_list_ratings: serde_json::Value,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub rotten_tomatoes_rating: Option<String>,
    #[serde(deserialize_with = "crate::lenient::string_vec")]
    pub genres: Vec<String>,
    /// The runtime as the addon words it (`"136 min"`, `"2h 5m"`, `"136m"`). A catalog entry has
    /// no other source for it, and a poster's Length line is worded from the row, so this has to
    /// survive the listing parse (Cinemeta sends it; most catalogs do not).
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub runtime: Option<String>,
    /// The addon's content rating. Stremio's standard spelling is `certification`; Nuvio's
    /// TMDB-backed catalogs send `ageRating` instead, so both are read.
    #[serde(alias = "ageRating", deserialize_with = "crate::lenient::opt_string")]
    pub certification: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Meta {
    pub id: String,
    #[serde(rename = "type")]
    pub type_: ContentType,
    pub name: String,
    pub poster: Option<String>,
    pub background: Option<String>,
    pub logo: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub description: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub release_info: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub released: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub imdb_rating: Option<String>,
    /// Optional provider scores returned by metadata addons (MDBList's wire shapes).
    pub ratings: serde_json::Value,
    #[serde(rename = "mdbListRatings")]
    pub mdb_list_ratings: serde_json::Value,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub rotten_tomatoes_rating: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub runtime: Option<String>,
    /// The addon's content rating, as [`MetaPreview::certification`].
    #[serde(alias = "ageRating", deserialize_with = "crate::lenient::opt_string")]
    pub certification: Option<String>,
    #[serde(deserialize_with = "crate::lenient::string_vec")]
    pub genres: Vec<String>,
    #[serde(deserialize_with = "crate::lenient::string_vec")]
    pub cast: Vec<String>,
    #[serde(deserialize_with = "crate::lenient::string_vec")]
    pub director: Vec<String>,
    #[serde(deserialize_with = "crate::lenient::string_vec")]
    pub writer: Vec<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub country: Option<String>,
    pub videos: Vec<Video>,
    /// IMDb id when the meta's own id is not one (`tmdb:…` catalogs carry it here).
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub imdb_id: Option<String>,
    // Cinemeta carries TMDB's numeric id here; the shim reads it before paying
    // a `/find` round trip. Upstream's Plex-only model has no equivalent field. The lenient
    // deserializer keeps both the number and string wire shapes harmless.
    #[serde(rename = "moviedb_id", deserialize_with = "crate::lenient::opt_u64")]
    pub moviedb_id: Option<u64>,
    pub trailers: Vec<serde_json::Value>,
    /// the old fork's trailer candidates from addon meta. Empty for addons that
    /// do not send the field; the shim reads it before falling back to TMDB videos.
    pub trailer_streams: Vec<serde_json::Value>,
    /// The addon's `links[]` as sent. Nuvio's TMDB catalogs put the title's TMDB id here
    /// (`https://www.themoviedb.org/movie/603`) and send no `moviedb_id`, so `parse_meta`
    /// reads it rather than paying `GET /find/tt…` on the title's first open.
    pub links: Vec<serde_json::Value>,
    pub behavior_hints: serde_json::Value,
    /// The transport URL of the addon that answered this meta, stamped by the addon layer. The
    /// shim's meta cache uses it for provenance: when the addon set changes it can drop exactly
    /// the rows whose provider is gone instead of the whole cache. `None` on a meta that did not
    /// come from an addon (a fake, or a row written before the stamp existed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// A series episode (or a channel video).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Video {
    /// For series, conventionally `tt1234567:1:2` (imdb:season:episode).
    pub id: String,
    /// Some addons use `name` instead of `title`.
    pub title: Option<String>,
    pub name: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_u32")]
    pub season: Option<u32>,
    #[serde(deserialize_with = "crate::lenient::opt_u32")]
    pub episode: Option<u32>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub released: Option<String>,
    pub thumbnail: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub overview: Option<String>,
}

/// `Debug` redacts `url`/`external_url` to host only (debrid/AIOStreams playback URLs embed
/// credentials).
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Stream {
    pub url: Option<String>,
    pub info_hash: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_u32")]
    pub file_idx: Option<u32>,
    pub file_must_include: Option<serde_json::Value>,
    pub yt_id: Option<String>,
    pub external_url: Option<String>,
    /// Usually the addon/provider label plus quality, e.g. `"Torrentio\n4k DV"`.
    pub name: Option<String>,
    /// Legacy; newer addons use `description`. Torrentio puts size/seeders/file name here.
    pub title: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub description: Option<String>,
    pub sources: Vec<String>,
    pub subtitles: Vec<Subtitle>,
    pub behavior_hints: StreamBehaviorHints,
    /// Filled by this crate, not the wire: the addon that returned it.
    #[serde(skip_deserializing)]
    pub addon_name: String,
    #[serde(skip_deserializing)]
    pub addon_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StreamBehaviorHints {
    pub not_web_ready: bool,
    pub binge_group: Option<String>,
    pub filename: Option<String>,
    #[serde(deserialize_with = "crate::lenient::opt_u64")]
    pub video_size: Option<u64>,
    pub video_hash: Option<String>,
    /// `{ "request": {hdr: val}, "response": {...} }`
    pub proxy_headers: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Subtitle {
    pub id: Option<String>,
    pub url: String,
    pub lang: String,
    /// OpenSubtitles v3's release name (`movieReleaseName`), the identity the
    /// shim compares an installed sidecar by, as on a real PMS (`docs/pms-api.md` §8).
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub movie_release_name: Option<String>,
    /// The delivered file's name (`subtitleFileName`), the release-name fallback.
    #[serde(deserialize_with = "crate::lenient::opt_string")]
    pub subtitle_file_name: Option<String>,
    /// The addon that answered, stamped where known; never on the wire.
    #[serde(skip)]
    pub provider: Option<String>,
}

impl Subtitle {
    /// the release name this candidate is identified by, or empty when the addon
    /// named nothing.
    pub fn release_title(&self) -> String {
        let named = |s: &Option<String>| s.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        if let Some(name) = named(&self.movie_release_name) { return name; }
        if let Some(file) = named(&self.subtitle_file_name) {
            return strip_subtitle_ext(&file).to_string();
        }
        self.id.clone().unwrap_or_default()
    }
}

/// `Some.File.Name.srt` → `Some.File.Name`; anything but a subtitle extension is left alone.
fn strip_subtitle_ext(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, ext)) if matches!(ext.to_ascii_lowercase().as_str(), "srt" | "ass" | "ssa" | "vtt" | "sub" | "smi") => stem,
        _ => name,
    }
}

#[derive(Debug)]
pub enum Error {
    /// Transport failure or timeout.
    Network,
    /// Non-2xx status.
    Status(u16),
    /// Body was not the expected JSON.
    Parse(String),
    /// No installed addon serves this request.
    NoAddon,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Network => write!(f, "network error"),
            Error::Status(s) => write!(f, "HTTP {s}"),
            Error::Parse(m) => write!(f, "parse error: {m}"),
            Error::NoAddon => write!(f, "no addon serves this request"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    fn subtitle() -> Subtitle {
        Subtitle {
            id: Some("fallback-id".into()),
            url: "https://subs.example/a.srt".into(),
            lang: "eng".into(),
            movie_release_name: None,
            subtitle_file_name: None,
            provider: None,
        }
    }

    #[test]
    fn release_title_prefers_the_movie_release_name() {
        let mut s = subtitle();
        s.movie_release_name = Some("  Some.Movie.2020.1080p  ".into());
        s.subtitle_file_name = Some("file.name.srt".into());
        assert_eq!(s.release_title(), "Some.Movie.2020.1080p");
    }

    #[test]
    fn release_title_strips_known_subtitle_extensions_from_the_file_name() {
        for ext in ["srt", "ass", "ssa", "vtt", "sub", "smi", "SRT"] {
            let mut s = subtitle();
            s.subtitle_file_name = Some(format!("  Some.File.Name.{ext}  "));
            assert_eq!(s.release_title(), "Some.File.Name", "ext={ext}");
        }
        let mut s = subtitle();
        s.subtitle_file_name = Some("Some.File.Name.mkv".into());
        assert_eq!(s.release_title(), "Some.File.Name.mkv", "a non-subtitle extension is kept");
    }

    #[test]
    fn release_title_falls_back_to_the_id_when_both_names_are_blank() {
        let mut s = subtitle();
        s.movie_release_name = Some("   ".into());
        s.subtitle_file_name = Some(String::new());
        assert_eq!(s.release_title(), "fallback-id");
        s.id = None;
        assert_eq!(s.release_title(), "");
    }
}
