//! Trakt public-list client for Nuvio collections.
//!
//! Public lists only: the client sends `trakt-api-key` and `trakt-api-version: 2` and never an
//! OAuth token. It covers the folder-page items endpoint and the editor's list metadata/search/
//! trending/popular lookups over the shared HTTP door in [`crate::addon_http`]. The client id is
//! read with `option_env!("TRAKT_CLIENT_ID")` (filled from the gitignored local env by the
//! Makefile) and may be overridden at run time; an unset id disables only Trakt sources.

use std::sync::OnceLock;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::addon_http;
use crate::model::{Error, Result};

const API_BASE: &str = "https://api.trakt.tv";

// ---- public wire shapes ---------------------------------------------------------------------

/// One media item's external identifiers. Missing ids stay `None`; `slug` is the last fallback.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TraktIds {
    pub trakt: Option<i64>,
    pub slug: Option<String>,
    pub imdb: Option<String>,
    pub tmdb: Option<i64>,
    pub tvdb: Option<i64>,
}

/// A Trakt movie/show image block. The API returns URL strings (often without the `https://`
/// scheme); unknown image kinds are ignored.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TraktImages {
    pub fanart: Option<Vec<String>>,
    pub poster: Option<Vec<String>>,
    pub logo: Option<Vec<String>>,
    pub clearart: Option<Vec<String>>,
    pub banner: Option<Vec<String>>,
    pub thumb: Option<Vec<String>>,
}

/// The shared movie/show media shape returned inside a list item. Movies spell the date as
/// `released`; shows use `first_aired`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TraktMedia {
    pub title: String,
    pub year: Option<i32>,
    pub ids: TraktIds,
    pub tagline: Option<String>,
    pub overview: Option<String>,
    pub released: Option<String>,
    pub first_aired: Option<String>,
    pub runtime: Option<i64>,
    pub country: Option<String>,
    pub status: Option<String>,
    pub rating: Option<f64>,
    pub genres: Option<Vec<String>>,
    pub certification: Option<String>,
    pub languages: Option<Vec<String>>,
    pub original_title: Option<String>,
    pub images: TraktImages,
}

/// One row of `GET /lists/{id}/items/{movie|show}`. `type` is `movie` or `show`; the matching
/// nested object is the only one populated.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TraktListItem {
    pub rank: Option<i64>,
    pub id: Option<i64>,
    pub listed_at: Option<String>,
    pub notes: Option<String>,
    #[serde(rename = "type")]
    pub type_: String,
    pub movie: Option<TraktMedia>,
    pub show: Option<TraktMedia>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TraktListIds {
    pub trakt: Option<i64>,
    pub slug: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TraktListImages {
    pub posters: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TraktUser {
    pub username: Option<String>,
    pub name: Option<String>,
}

/// A public Trakt list summary (`GET /lists/{id}`, and the nested `list` object of the picker
/// endpoints).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TraktListSummary {
    pub name: String,
    pub description: Option<String>,
    pub privacy: Option<String>,
    pub share_link: Option<String>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    pub display_numbers: Option<bool>,
    pub allow_comments: Option<bool>,
    pub sort_by: Option<String>,
    pub sort_how: Option<String>,
    pub item_count: Option<i64>,
    pub comment_count: Option<i64>,
    pub likes: Option<i64>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub ids: TraktListIds,
    pub user: Option<TraktUser>,
    pub images: TraktListImages,
}

/// One entry of `GET /lists/trending` or `GET /lists/popular`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TraktProminentList {
    pub like_count: Option<i64>,
    pub comment_count: Option<i64>,
    pub list: Option<TraktListSummary>,
}

/// One entry of `GET /search/list`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TraktSearchResult {
    pub score: Option<i64>,
    #[serde(rename = "type")]
    pub type_: String,
    pub list: Option<TraktListSummary>,
}

// ---- client result shapes -------------------------------------------------------------------

/// One fixed page of list items plus the `X-Pagination-Page-Count` response header, when sent.
#[derive(Clone, Debug, Default)]
pub struct TraktListPage {
    pub items: Vec<TraktListItem>,
    pub page_count: Option<u32>,
}

/// Resolved editor metadata for a public list URL, slug, or numeric id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraktListMetadata {
    pub title: Option<String>,
    pub cover_image_url: Option<String>,
    pub trakt_list_id: i64,
}

/// One Trakt list row for the editor's search/trending/popular pickers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraktListSearchResult {
    pub trakt_list_id: i64,
    pub title: String,
    pub subtitle: String,
    pub cover_image_url: Option<String>,
    pub sort_by: Option<String>,
    pub sort_how: Option<String>,
}

// ---- image URL helpers ----------------------------------------------------------------------

/// Base URL used to rewrite Trakt's relative image paths in hermetic loopback fixtures. Production
/// leaves it unset; live image URLs are absolute/`media.trakt.tv` URLs as Trakt returns them.
pub fn trakt_image_base() -> Option<&'static str> {
    static BASE: OnceLock<Option<String>> = OnceLock::new();
    BASE.get_or_init(|| {
        std::env::var("TRAKT_IMAGE_BASE")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| !value.is_empty())
    })
    .as_deref()
}

/// Mirror the official `TraktImageUtils.toTraktImageUrl` normalization: upgrade `http://`, add
/// `https:` to protocol-relative URLs, and prepend `https://` to bare host paths (Trakt's images
/// array omits the scheme). A loopback fixture may return a root-relative path; when
/// `TRAKT_IMAGE_BASE` is configured it is prefixed there instead.
pub fn normalize_trakt_image_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let normalized = if lower.starts_with("https://") {
        trimmed.to_string()
    } else if lower.starts_with("http://") {
        format!("https://{}", &trimmed["http://".len()..])
    } else if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    if normalized.starts_with('/') {
        if let Some(base) = trakt_image_base() {
            return Some(format!("{base}{normalized}"));
        }
    }
    Some(normalized)
}

/// First non-blank image URL, normalized for the client.
pub fn first_trakt_image(values: Option<&[String]>) -> Option<String> {
    values?
        .iter()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .and_then(normalize_trakt_image_url)
}

fn nonblank(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

// ---- client ---------------------------------------------------------------------------------

/// A Trakt public-list client. `Clone` is cheap; `Debug` prints only whether it is configured,
/// never the client id.
#[derive(Clone)]
pub struct TraktClient {
    client_id: String,
    api_base: String,
}

impl std::fmt::Debug for TraktClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TraktClient")
            .field("configured", &self.configured())
            .finish_non_exhaustive()
    }
}

impl Default for TraktClient {
    fn default() -> Self {
        Self::new()
    }
}

impl TraktClient {
    /// The process-wide production client: `None` when no `TRAKT_CLIENT_ID` is configured, so
    /// callers can disable only Trakt sources. Resolved once per process, matching `TmdbClient`.
    pub fn from_env() -> Option<Self> {
        static CLIENT: OnceLock<Option<TraktClient>> = OnceLock::new();
        CLIENT
            .get_or_init(|| {
                let client = Self::new();
                client.configured().then_some(client)
            })
            .clone()
    }

    /// Read `TRAKT_CLIENT_ID` (runtime env first so a harness can override a compiled-in id,
    /// else `option_env!`) and an optional `TRAKT_API_BASE` override for loopback harnesses. A
    /// blank id disables every request.
    pub fn new() -> Self {
        let client_id = std::env::var("TRAKT_CLIENT_ID")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                option_env!("TRAKT_CLIENT_ID")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let api_base = std::env::var("TRAKT_API_BASE")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| API_BASE.to_string());
        Self { client_id, api_base }
    }

    /// A client pinned to an explicit id and HTTP origin, for loopback tests and fixtures.
    pub fn with_endpoint(client_id: &str, api_base: &str) -> Self {
        Self {
            client_id: client_id.trim().to_string(),
            api_base: api_base.trim().trim_end_matches('/').to_string(),
        }
    }

    pub fn configured(&self) -> bool {
        !self.client_id.is_empty()
    }

    fn headers(&self) -> Vec<String> {
        vec![
            format!("trakt-api-key: {}", self.client_id),
            "trakt-api-version: 2".to_string(),
        ]
    }

    fn fetch(&self, path: &str) -> Result<(u16, Vec<u8>, Vec<(String, String)>)> {
        if !self.configured() {
            return Err(Error::NoAddon);
        }
        let url = format!("{}{}", self.api_base, path);
        addon_http::request_status_with_headers(
            &url,
            "GET",
            &self.headers(),
            None,
            addon_http::ADDON,
        )
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let (status, body, _) = self.fetch(path)?;
        if status == 204 {
            return Err(Error::Status(404));
        }
        if !(200..300).contains(&status) {
            return Err(Error::Status(status));
        }
        if body.iter().all(u8::is_ascii_whitespace) {
            return Err(Error::Parse("empty Trakt response".into()));
        }
        serde_json::from_slice(&body).map_err(|error| Error::Parse(error.to_string()))
    }

    fn get_with_headers<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<(T, Vec<(String, String)>)> {
        let (status, body, headers) = self.fetch(path)?;
        if status == 204 {
            return Err(Error::Status(404));
        }
        if !(200..300).contains(&status) {
            return Err(Error::Status(status));
        }
        if body.iter().all(u8::is_ascii_whitespace) {
            return Err(Error::Parse("empty Trakt response".into()));
        }
        let value = serde_json::from_slice(&body)
            .map_err(|error| Error::Parse(error.to_string()))?;
        Ok((value, headers))
    }

    /// `GET /lists/{id-or-slug}?extended=full,images` — editor metadata and title/cover lookup.
    pub fn list_details(&self, id_or_slug: &str) -> Result<TraktListSummary> {
        let reference = id_or_slug.trim();
        if reference.is_empty() {
            return Err(Error::Parse("Enter a Trakt list ID or URL".into()));
        }
        let path = crate::collections::trakt_list_details_path(reference);
        self.get(&path)
    }

    /// `GET /lists/{id}/items/{movie|show}` — one page (50 items) with sort and pagination.
    pub fn list_items(
        &self,
        list_id: i64,
        media_type: crate::collections::MediaType,
        sort_by: &str,
        sort_how: &str,
        page: u32,
    ) -> Result<TraktListPage> {
        if list_id <= 0 {
            return Err(Error::Parse("Trakt list ID is missing".into()));
        }
        let path = crate::collections::trakt_list_items_path(
            list_id, media_type, sort_by, sort_how, page,
        );
        let (items, headers): (Vec<TraktListItem>, _) = self.get_with_headers(&path)?;
        let page_count = addon_http::header_value(&headers, "X-Pagination-Page-Count")
            .and_then(|value| value.trim().parse::<u32>().ok());
        Ok(TraktListPage { items, page_count })
    }

    /// Resolve an editor input (numeric id, list URL, user list URL, or slug) to list metadata.
    pub fn list_import_metadata(&self, input: &str) -> Result<TraktListMetadata> {
        let reference = crate::collections::parse_trakt_list_path(input)
            .ok_or_else(|| Error::Parse("Enter a Trakt list ID or URL".into()))?;
        let list = self.list_details(&reference)?;
        let id = list
            .ids
            .trakt
            .filter(|id| *id > 0)
            .or_else(|| reference.parse::<i64>().ok().filter(|id| *id > 0))
            .ok_or_else(|| Error::Parse("Trakt list did not include a numeric ID".into()))?;
        Ok(TraktListMetadata {
            title: nonblank(Some(list.name.as_str())),
            cover_image_url: first_trakt_image(list.images.posters.as_deref()),
            trakt_list_id: id,
        })
    }

    /// `GET /search/list?query&extended=full,images&page=1&limit=20` — editor list search.
    /// A blank query returns an empty list without a request, matching the official picker.
    pub fn search_lists(&self, query: &str) -> Result<Vec<TraktListSearchResult>> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let path = crate::collections::trakt_search_lists_path(query);
        let rows: Vec<TraktSearchResult> = self.get(&path)?;
        Ok(rows.iter().filter_map(search_result_row).collect())
    }

    /// `GET /lists/trending?extended=full,images&page=1&limit=20` — editor trending lists.
    pub fn trending_lists(&self) -> Result<Vec<TraktListSearchResult>> {
        let rows: Vec<TraktProminentList> =
            self.get(&crate::collections::trakt_trending_lists_path())?;
        Ok(rows.iter().filter_map(prominent_row).collect())
    }

    /// `GET /lists/popular?extended=full,images&page=1&limit=20` — editor popular lists.
    pub fn popular_lists(&self) -> Result<Vec<TraktListSearchResult>> {
        let rows: Vec<TraktProminentList> =
            self.get(&crate::collections::trakt_popular_lists_path())?;
        Ok(rows.iter().filter_map(prominent_row).collect())
    }
}

fn search_result_row(row: &TraktSearchResult) -> Option<TraktListSearchResult> {
    if !row.type_.trim().eq_ignore_ascii_case("list") {
        return None;
    }
    row.list.as_ref().and_then(|list| summary_row(list, None))
}

fn prominent_row(row: &TraktProminentList) -> Option<TraktListSearchResult> {
    row.list
        .as_ref()
        .and_then(|list| summary_row(list, row.like_count))
}

fn summary_row(
    list: &TraktListSummary,
    like_count_override: Option<i64>,
) -> Option<TraktListSearchResult> {
    let id = list.ids.trakt.filter(|id| *id > 0)?;
    let title = nonblank(Some(list.name.as_str())).unwrap_or_else(|| format!("Trakt List {id}"));
    let owner = list
        .user
        .as_ref()
        .and_then(|user| nonblank(user.username.as_deref()));
    let mut parts: Vec<String> = Vec::new();
    if let Some(owner) = owner {
        parts.push(owner);
    }
    if let Some(count) = list.item_count {
        parts.push(format!("{count} items"));
    }
    if let Some(likes) = like_count_override.or(list.likes) {
        parts.push(format!("{likes} likes"));
    }
    let subtitle = if parts.is_empty() {
        "Trakt public list".to_string()
    } else {
        parts.join(" • ")
    };
    Some(TraktListSearchResult {
        trakt_list_id: id,
        title,
        subtitle,
        cover_image_url: first_trakt_image(list.images.posters.as_deref()),
        sort_by: nonblank(list.sort_by.as_deref()),
        sort_how: nonblank(list.sort_how.as_deref()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::MediaType;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    const MOVIE_ITEMS: &str = include_str!("../tests/fixtures/trakt_list_items_movies.json");
    const SHOW_ITEMS: &str = include_str!("../tests/fixtures/trakt_list_items_shows.json");
    const LIST_DETAILS: &str = include_str!("../tests/fixtures/trakt_list_details.json");
    const TRENDING: &str = include_str!("../tests/fixtures/trakt_lists_trending.json");
    const POPULAR: &str = include_str!("../tests/fixtures/trakt_lists_popular.json");
    const SEARCH: &str = include_str!("../tests/fixtures/trakt_search_list.json");

    #[test]
    fn unconfigured_client_makes_no_request_and_hides_its_id() {
        let c = TraktClient::with_endpoint("", "http://127.0.0.1:9");
        assert!(!c.configured());
        assert!(!format!("{:?}", c).contains("127.0.0.1"));
        assert!(matches!(c.list_details("123"), Err(Error::NoAddon)));
        assert!(matches!(
            c.list_items(123, MediaType::Movie, "rank", "asc", 1),
            Err(Error::NoAddon)
        ));
        assert!(matches!(c.list_import_metadata("123"), Err(Error::NoAddon)));
        assert!(matches!(c.search_lists("award"), Err(Error::NoAddon)));
        assert!(matches!(c.trending_lists(), Err(Error::NoAddon)));
        assert!(matches!(c.popular_lists(), Err(Error::NoAddon)));
        let with_id = TraktClient::with_endpoint("super-secret-client-id", "http://127.0.0.1:9");
        assert!(with_id.configured());
        assert!(!format!("{:?}", with_id).contains("super-secret-client-id"));
    }

    #[test]
    fn recorded_wire_shapes_decode() {
        let details: TraktListSummary = serde_json::from_str(LIST_DETAILS).unwrap();
        assert_eq!(details.name, "Netflix US - New Series");
        assert_eq!(details.ids.trakt, Some(34808679));
        assert_eq!(details.item_count, Some(84));
        assert_eq!(details.sort_by.as_deref(), Some("rank"));

        let movies: Vec<TraktListItem> = serde_json::from_str(MOVIE_ITEMS).unwrap();
        assert_eq!(movies.len(), 2);
        assert_eq!(movies[0].type_, "movie");
        assert_eq!(movies[0].movie.as_ref().unwrap().title, "The Shawshank Redemption");
        assert_eq!(movies[0].movie.as_ref().unwrap().ids.imdb.as_deref(), Some("tt0111161"));
        assert_eq!(movies[0].movie.as_ref().unwrap().ids.tmdb, Some(278));
        assert_eq!(movies[1].rank, Some(2));

        let shows: Vec<TraktListItem> = serde_json::from_str(SHOW_ITEMS).unwrap();
        assert_eq!(shows.len(), 2);
        assert_eq!(shows[0].type_, "show");
        assert_eq!(shows[0].show.as_ref().unwrap().ids.trakt, Some(327172));

        let trending: Vec<TraktProminentList> = serde_json::from_str(TRENDING).unwrap();
        assert_eq!(trending.len(), 2);
        assert_eq!(trending[0].list.as_ref().unwrap().ids.trakt, Some(36909266));
        let popular: Vec<TraktProminentList> = serde_json::from_str(POPULAR).unwrap();
        assert_eq!(popular[0].list.as_ref().unwrap().ids.trakt, Some(2142753));
        let search: Vec<TraktSearchResult> = serde_json::from_str(SEARCH).unwrap();
        assert_eq!(search[0].type_, "list");
        assert_eq!(search[0].list.as_ref().unwrap().ids.trakt, Some(2142753));
    }

    #[test]
    fn image_url_normalization_matches_the_official_client() {
        assert_eq!(
            normalize_trakt_image_url("media.trakt.tv/images/movies/1/poster.jpg").as_deref(),
            Some("https://media.trakt.tv/images/movies/1/poster.jpg")
        );
        assert_eq!(
            normalize_trakt_image_url("http://media.trakt.tv/a.png").as_deref(),
            Some("https://media.trakt.tv/a.png")
        );
        assert_eq!(
            normalize_trakt_image_url("//media.trakt.tv/a.png").as_deref(),
            Some("https://media.trakt.tv/a.png")
        );
        assert_eq!(
            normalize_trakt_image_url("https://cdn.example/a.png").as_deref(),
            Some("https://cdn.example/a.png")
        );
        assert_eq!(
            normalize_trakt_image_url("cdn.example/a.png").as_deref(),
            Some("https://cdn.example/a.png")
        );
        assert_eq!(normalize_trakt_image_url("  "), None);
        let images = vec!["".to_string(), "  ".to_string(), "media.trakt.tv/a.png".to_string()];
        assert_eq!(
            first_trakt_image(Some(images.as_slice())).as_deref(),
            Some("https://media.trakt.tv/a.png")
        );
    }

    #[test]
    fn loopback_client_sends_headers_query_and_maps_editor_rows() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind Trakt fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_thread = Arc::clone(&seen);
        let _ = plx_net::net::global_init();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = stream.read(&mut chunk) else { break };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf);
                let mut lines = head.lines();
                let target = lines
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let headers = lines.map(str::trim).collect::<Vec<_>>().join("\n");
                seen_thread
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((target.clone(), headers));
                let path = target.split('?').next().unwrap_or("");
                let (status, page_header, body): (u16, Option<&str>, Vec<u8>) =
                    if path == "/lists/77/items/movie" {
                        (200, Some("3"), MOVIE_ITEMS.as_bytes().to_vec())
                    } else if path == "/lists/78/items/show" {
                        (200, Some("1"), SHOW_ITEMS.as_bytes().to_vec())
                    } else if path == "/lists/88/items/movie" {
                        (200, None, MOVIE_ITEMS.as_bytes().to_vec())
                    } else if path == "/lists/weekend" {
                        let body = serde_json::json!({
                            "name": "Weekend",
                            "ids": {"trakt": 88, "slug": "weekend"},
                            "images": {"posters": ["media.trakt.tv/images/lists/88/poster.jpg"]}
                        });
                        (200, None, serde_json::to_vec(&body).unwrap())
                    } else if path == "/lists/404" {
                        (204, None, Vec::new())
                    } else if let Some(code) = path
                        .strip_prefix("/lists/")
                        .and_then(|rest| rest.split('/').next())
                        .and_then(|id| match id {
                            "401" => Some(401),
                            "403" => Some(403),
                            "404" => Some(404),
                            "429" => Some(429),
                            "500" => Some(500),
                            _ => None,
                        })
                        .filter(|_| path.ends_with("/items/movie"))
                    {
                        (code, None, b"{\"error\":\"fixture\"}".to_vec())
                    } else if path == "/lists/missing-numeric" {
                        let body = serde_json::json!({"name": "Slug Only", "ids": {"slug": "slug-only"}});
                        (200, None, serde_json::to_vec(&body).unwrap())
                    } else if path == "/search/list" {
                        (200, None, SEARCH.as_bytes().to_vec())
                    } else if path == "/lists/trending" {
                        (200, None, TRENDING.as_bytes().to_vec())
                    } else if path == "/lists/popular" {
                        (200, None, POPULAR.as_bytes().to_vec())
                    } else {
                        (404, None, b"[]".to_vec())
                    };
                let reason = match status {
                    200 => "OK",
                    204 => "No Content",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    404 => "Not Found",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let page = page_header
                    .map(|value| format!("X-Pagination-Page-Count: {value}\r\n"))
                    .unwrap_or_default();
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{page}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        let client = TraktClient::with_endpoint("test-key", &format!("http://127.0.0.1:{port}"));

        let page = client.list_items(77, MediaType::Movie, "votes", "DESC", 2).unwrap();
        assert_eq!(page.page_count, Some(3));
        assert_eq!(page.items.len(), 2);
        let page = client.list_items(78, MediaType::Tv, "rank", "asc", 1).unwrap();
        assert_eq!(page.page_count, Some(1));
        assert_eq!(page.items.len(), 2);
        let page = client.list_items(88, MediaType::Movie, "rank", "asc", 1).unwrap();
        assert_eq!(page.page_count, None, "missing header is not invented");

        let metadata = client
            .list_import_metadata("https://trakt.tv/users/nuvio/lists/weekend")
            .unwrap();
        assert_eq!(metadata.trakt_list_id, 88);
        assert_eq!(metadata.title.as_deref(), Some("Weekend"));
        assert_eq!(
            metadata.cover_image_url.as_deref(),
            Some("https://media.trakt.tv/images/lists/88/poster.jpg")
        );
        let metadata = client.list_import_metadata("https://trakt.tv/lists/404");
        assert!(matches!(metadata, Err(Error::Status(404))), "{metadata:?}");
        // 204 is a missing/private list, surfaced as 404.
        assert!(matches!(client.list_details("404"), Err(Error::Status(404))));
        assert!(matches!(
            client.list_items(401, MediaType::Movie, "rank", "asc", 1),
            Err(Error::Status(401))
        ));
        assert!(matches!(
            client.list_items(403, MediaType::Movie, "rank", "asc", 1),
            Err(Error::Status(403))
        ));
        assert!(matches!(
            client.list_items(404, MediaType::Movie, "rank", "asc", 1),
            Err(Error::Status(404))
        ));
        assert!(matches!(
            client.list_items(429, MediaType::Movie, "rank", "asc", 1),
            Err(Error::Status(429))
        ));
        assert!(matches!(
            client.list_items(500, MediaType::Movie, "rank", "asc", 1),
            Err(Error::Status(500))
        ));
        assert!(matches!(
            client.list_import_metadata("https://trakt.tv/lists/missing-numeric"),
            Err(Error::Parse(_))
        ));
        assert!(matches!(client.list_details("  "), Err(Error::Parse(_))));

        let results = client.search_lists(" award ").unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].trakt_list_id, 2142753);
        assert_eq!(results[0].title, "IMDB: Top Rated Movies");
        assert!(results[0].subtitle.contains("Trakt"), "{}", results[0].subtitle);
        assert!(results[0].subtitle.contains("250 items"), "{}", results[0].subtitle);
        assert!(results[0].subtitle.contains("6523 likes"), "{}", results[0].subtitle);
        assert_eq!(
            results[0].cover_image_url.as_deref(),
            Some("https://media.trakt.tv/movies/7/medium/poster.webp")
        );
        assert_eq!(results[0].sort_by.as_deref(), Some("rank"));
        assert_eq!(results[0].sort_how.as_deref(), Some("asc"));
        let blank = client.search_lists("   ").unwrap();
        assert!(blank.is_empty());

        let trending = client.trending_lists().unwrap();
        assert_eq!(trending[0].trakt_list_id, 36909266);
        assert!(trending[0].subtitle.contains("128 items"));
        assert!(trending[0].subtitle.contains("72 likes"));
        let popular = client.popular_lists().unwrap();
        assert_eq!(popular[0].trakt_list_id, 2142753);
        assert!(popular[0].subtitle.contains("6523 likes"));

        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let request = |prefix: &str| {
            seen.iter()
                .find(|(target, _)| target.starts_with(prefix))
                .unwrap_or_else(|| panic!("missing request {prefix}: {seen:?}"))
                .clone()
        };
        let (target, headers) = request("/lists/77/items/movie?");
        assert!(headers.to_ascii_lowercase().contains("trakt-api-key: test-key"), "{headers}");
        assert!(headers.to_ascii_lowercase().contains("trakt-api-version: 2"), "{headers}");
        assert!(target.contains("extended=full%2Cimages"), "{target}");
        assert!(target.contains("page=2"), "{target}");
        assert!(target.contains("limit=50"), "{target}");
        assert!(target.contains("sort_by=votes"), "{target}");
        assert!(target.contains("sort_how=desc"), "{target}");
        let (target, _) = request("/lists/78/items/show?");
        assert!(target.contains("sort_by=rank"), "{target}");
        assert!(target.contains("sort_how=asc"), "{target}");
        let (target, _) = request("/lists/weekend?");
        assert!(target.contains("extended=full%2Cimages"), "{target}");
        let (target, _) = request("/search/list?");
        assert!(target.contains("query=award"), "{target}");
        assert!(target.contains("limit=20"), "{target}");
        let (target, _) = request("/lists/trending?");
        assert!(target.contains("limit=20"), "{target}");
        for path in ["/lists/401/items/movie", "/lists/429/items/movie", "/lists/404"] {
            assert!(seen.iter().any(|(target, _)| target.starts_with(path)), "{path} not requested");
        }
    }
}
