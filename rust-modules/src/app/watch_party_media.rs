//! Watch Party's media resolver for Nuvio Native.
//!
//! A party descriptor is OWP's portable media object (kind, title, ids, optional series/season/
//! episode). This adapter maps that descriptor onto the local Nuvio shim's catalogue rows and
//! produces one candidate per playable version/stream a room member can choose. It deliberately
//! keeps the same shape the upstream Plex resolver used, but reads the fork's Nuvio shim instead
//! of Plex servers.

use plx_owp::json::{Json, Text};
use plx_owp::matching::Candidate;
use plx_owp::party::HostError;
use plx_plex::plex::{ClientKeys, KeyedClients, Media, Metadata};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Via {
    Nuvio,
    Guid,
    Title,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Resolution {
    pub answer: Result<Vec<Candidate>, HostError>,
    pub via: Option<Via>,
    pub unanswered: usize,
    pub parts: Vec<(String, Vec<i64>)>,
}

impl Resolution {
    pub(crate) fn failed(reason: &str) -> Resolution {
        Resolution { answer: Err(HostError::new(reason)), via: None, unanswered: 0, parts: Vec::new() }
    }
}

/// The portable lookup key derived from an OWP descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Query {
    pub kind: Kind,
    pub title: String,
    pub year: Option<i64>,
    pub ids: BTreeMap<String, String>,
    pub show: Option<Box<Identity>>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    pub title: String,
    pub year: Option<i64>,
    pub ids: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Movie,
    Episode,
    Video,
}

impl Kind {
    fn from_str(value: &str) -> Option<Kind> {
        match value {
            "movie" => Some(Kind::Movie),
            "episode" => Some(Kind::Episode),
            "video" => Some(Kind::Video),
            _ => None,
        }
    }
}

pub(crate) trait Library {
    fn servers(&self) -> Vec<String>;
    fn item(&self, machine: &str, rating_key: &str) -> Option<Metadata>;
    /// Find catalogue rows matching a portable query. `Err(())` means this server did not answer.
    fn find(&self, machine: &str, query: &Query) -> Result<Vec<Metadata>, ()>;
}

pub(crate) struct Servers {
    keys: ClientKeys,
}

impl Servers {
    pub(crate) fn now() -> Servers {
        let mut keys = ClientKeys::default();
        super::adapters::stores::refill_client_keys(&mut keys);
        Servers { keys }
    }

    fn client(&self, machine: &str) -> Option<&'static plx_plex::plex::Client> {
        let sid = self.keys.sid_of_machine(machine)?;
        KeyedClients::new(&self.keys, plx_plex::plex::client_for).client(sid)
    }
}

impl Library for Servers {
    fn servers(&self) -> Vec<String> {
        self.keys.slots().filter_map(|sid| self.keys.machine_of(sid).map(str::to_owned)).collect()
    }

    fn item(&self, machine: &str, rating_key: &str) -> Option<Metadata> {
        self.client(machine)?.metadata_background(rating_key)
    }

    fn find(&self, machine: &str, query: &Query) -> Result<Vec<Metadata>, ()> {
        let client = self.client(machine).ok_or(())?;
        let hits = client.search(&query.title, 20, 0).ok_or(())?;
        let mut rows: Vec<Metadata> = hits.search_result.into_iter().filter_map(|row| row.metadata).collect();
        rows.retain(|row| kind_matches_query(row, query));
        if query.kind == Kind::Episode {
            if let Some(show) = rows.into_iter().find(|row| row.kind == "show") {
                if let Some(found) = find_episode(client, &show, query) {
                    return Ok(vec![found]);
                }
            }
            return Ok(Vec::new());
        }
        Ok(rows)
    }
}

fn find_episode(client: &plx_plex::plex::Client, show: &Metadata, query: &Query) -> Option<Metadata> {
    let seasons = client.children(&show.rating_key)?;
    let wanted_season = query.season;
    for season in seasons.metadata {
        if season.kind != "season" { continue; }
        if let Some(wanted) = wanted_season {
            if season.index != wanted { continue; }
        }
        let episodes = client.children(&season.rating_key)?;
        for episode in episodes.metadata {
            if episode.kind != "episode" { continue; }
            if query.episode.is_some_and(|number| episode.index != number) { continue; }
            if ids_match(&catalog_ids(&episode), &query.ids) {
                return Some(episode);
            }
        }
    }
    None
}

fn kind_matches_query(row: &Metadata, query: &Query) -> bool {
    match query.kind {
        Kind::Movie => row.kind == "movie",
        Kind::Episode => row.kind == "show",
        Kind::Video => row.kind != "show" && row.kind != "season",
    }
}

fn ids_match(ids: &BTreeMap<String, String>, want: &BTreeMap<String, String>) -> bool {
    !want.is_empty() && want.iter().all(|(namespace, value)| ids.get(namespace) == Some(value))
}

fn catalog_ids(item: &Metadata) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut add = |raw: &str| {
        for namespace in ["imdb", "tmdb", "tvdb", "plex"] {
            if let Some(value) = raw.strip_prefix(&format!("{namespace}://")).or_else(|| raw.strip_prefix(&format!("{namespace}:"))) {
                if !value.is_empty() { out.insert(namespace.to_owned(), value.to_owned()); }
                return;
            }
        }
        // nuvio's own guid form: `nuvio://movie/tmdb:603` or `nuvio://series/imdb:tt...`.
        if raw.starts_with("nuvio://") {
            if let Some(tail) = raw.rsplit('/').next() {
                if let Some((namespace, value)) = tail.split_once(':') {
                    if matches!(namespace, "imdb" | "tmdb" | "tvdb") && !value.is_empty() {
                        out.insert(namespace.to_owned(), value.to_owned());
                    }
                }
            }
        }
    };
    add(&item.guid);
    for guid in &item.guids { add(&guid.id); }
    out
}

pub(crate) fn query_of(media: &Json) -> Option<Query> {
    let kind = Kind::from_str(media.get("kind")?.as_text()?.value.as_str())?;
    let ids = ids_from(media.get("ids"));
    match kind {
        Kind::Movie => Some(Query {
            kind,
            title: text_of(media.get("title")),
            year: int_of(media.get("year")),
            ids,
            show: None,
            season: None,
            episode: None,
        }),
        Kind::Episode => {
            let series = media.get("series")?;
            let show = Identity {
                title: text_of(series.get("title")),
                year: int_of(series.get("year")),
                ids: ids_from(series.get("ids")),
            };
            Some(Query {
                kind,
                title: show.title.clone(),
                year: show.year,
                ids,
                show: Some(Box::new(show)),
                season: int_of(media.get("season")),
                episode: int_of(media.get("episode")),
            })
        }
        Kind::Video => Some(Query { kind, title: text_of(media.get("title")), year: None, ids, show: None, season: None, episode: None }),
    }
}

fn ids_from(ids: Option<&Json>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(ids) = ids else { return out };
    for namespace in ["imdb", "tmdb", "tvdb", "plex"] {
        if let Some(value) = ids.get(namespace).and_then(Json::as_text).map(|text| text.value.clone()) {
            let valid = match namespace {
                "imdb" => value.starts_with("tt") && value.len() <= 16,
                "tmdb" | "tvdb" => !value.is_empty() && value.len() <= 24 && value.bytes().all(|b| b.is_ascii_digit()),
                "plex" => value.len() <= 128 && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'/' | b'-')),
                _ => false,
            };
            if valid { out.insert(namespace.to_owned(), value); }
        }
    }
    out
}

fn text_of(value: Option<&Json>) -> String {
    value.and_then(Json::as_text).map(|text| text.value.clone()).unwrap_or_default()
}

fn int_of(value: Option<&Json>) -> Option<i64> {
    value.and_then(Json::as_int)
}


pub(crate) fn candidates(machine: &str, item: &Metadata, first: Option<&str>) -> Vec<Candidate> {
    let mut versions: Vec<&Media> = item.media.iter().filter(|version| !version.part.is_empty()).collect();
    if let Some(at) = first.and_then(|first| versions.iter().position(|version| version.id.0.to_string() == first)) {
        let shared = versions.remove(at);
        versions.insert(0, shared);
    }
    versions
        .into_iter()
        .map(|version| {
            let reference = reference_of(machine, item, version);
            let duration_ms = version_duration(item, version);
            Candidate {
                id: reference.clone(),
                reference,
                duration_ms,
                size_bytes: version.part.iter().map(|part| (part.size > 0).then_some(part.size)).sum(),
                oshash: None,
                name: single_part_name(version),
                probe: duration_ms.is_none(),
            }
        })
        .collect()
}

pub(crate) fn version_parts(machine: &str, item: &Metadata) -> Vec<(String, Vec<i64>)> {
    item.media
        .iter()
        .filter(|version| !version.part.is_empty())
        .map(|version| (reference_of(machine, item, version), version.part.iter().map(|part| part.id).collect()))
        .collect()
}

fn reference_of(machine: &str, item: &Metadata, version: &Media) -> String {
    format!("{machine}:{}:{}", item.rating_key, version.id.0)
}

fn version_duration(item: &Metadata, version: &Media) -> Option<i64> {
    let parts: Option<i64> = version.part.iter().map(|part| (part.duration > 0).then_some(part.duration)).sum();
    parts.filter(|ms| *ms > 0).or_else(|| (item.media.len() == 1 && item.duration > 0).then_some(item.duration))
}

fn single_part_name(version: &Media) -> Option<String> {
    let [part] = version.part.as_slice() else { return None };
    part.file.rsplit(['/', '\\']).next().filter(|name| !name.is_empty()).map(str::to_owned)
}

pub(crate) fn parse_reference(reference: &str) -> Option<(&str, &str, i64)> {
    let mut parts = reference.rsplitn(3, ':');
    let version = parts.next()?.parse().ok()?;
    let rating_key = parts.next().filter(|key| is_key(key))?;
    let machine = parts.next().filter(|machine| !machine.is_empty())?;
    Some((machine, rating_key, version))
}

fn is_key(value: &str) -> bool {
    !value.is_empty() && value.len() <= 20 && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub(crate) fn resolve(media: &Json, library: &(impl Library + ?Sized)) -> Resolution {
    let servers = library.servers();
    let mut found: Vec<Candidate> = Vec::new();
    let mut parts = Vec::new();
    let mut via = None;
    let mut unanswered = 0;
    let query = query_of(media);
    if let Some(ref query) = query {
        for machine in &servers {
            let Ok(rows) = library.find(machine, &query) else {
                unanswered += 1;
                continue;
            };
            for row in &rows {
                for candidate in candidates(machine, row, None) {
                    if !found.iter().any(|known| known.reference == candidate.reference) {
                        found.push(candidate);
                    }
                }
                parts.extend(version_parts(machine, row));
            }
            via = via.or(Some(if query.ids.is_empty() { Via::Title } else { Via::Guid }));
        }
    }
    if found.is_empty() && unanswered == 0 && query.is_some() {
        via = Some(Via::Nuvio);
    }
    let answer = if found.is_empty() && unanswered > 0 { Err(HostError::new("a server did not answer")) } else { Ok(found) };
    Resolution { answer, via, unanswered, parts }
}

pub(crate) fn probe(reference: &str, library: &(impl Library + ?Sized)) -> Option<i64> {
    let (machine, rating_key, version) = parse_reference(reference)?;
    let item = library.item(machine, rating_key)?;
    let media = item.media.iter().find(|media| media.id.0 == version)?;
    version_duration(&item, media)
}

pub(crate) fn describe_playing(
    machine: &str,
    rating_key: &str,
    part_id: i64,
    player_duration_ms: Option<i64>,
    library: &(impl Library + ?Sized),
) -> Option<(Json, String)> {
    let item = library.item(machine, rating_key)?;
    let show = (item.kind == "episode" && is_key(&item.grandparent_rating_key))
        .then(|| library.item(machine, &item.grandparent_rating_key))
        .flatten();
    let version = item.media.iter().find(|version| version.part.iter().any(|part| part.id == part_id));
    let media = describe(&item, show.as_ref(), version, player_duration_ms)?;
    let reference = format!("{machine}:{rating_key}:{}", version.map_or(0, |version| version.id.0));
    Some((media, reference))
}

pub(crate) fn describe(item: &Metadata, show: Option<&Metadata>, version: Option<&Media>, player_duration_ms: Option<i64>) -> Option<Json> {
    let kind = match item.kind.as_str() {
        "movie" => "movie",
        "episode" => "episode",
        _ => "video",
    };
    let mut members = vec![member("kind", text(kind)), member("title", text(&descriptor_text(&item.title)?))];
    if kind == "movie" && item.year > 0 {
        members.push(member("year", Json::Int(item.year)));
    }
    if let Some(ids) = ids_json(&catalog_ids(item)) {
        members.push(member("ids", ids));
    }
    if kind == "episode" {
        let series_title = show.and_then(|show| descriptor_text(&show.title)).or_else(|| descriptor_text(&item.grandparent_title));
        if let Some(series_title) = series_title {
            let mut series = vec![member("title", text(&series_title))];
            if let Some(show) = show {
                if show.year > 0 {
                    series.push(member("year", Json::Int(show.year)));
                }
                if let Some(ids) = ids_json(&catalog_ids(show)) {
                    series.push(member("ids", ids));
                }
            }
            members.push(member("series", Json::Object(series)));
        }
        if let Some(season) = item.parent_index.filter(|season| *season >= 0) {
            members.push(member("season", Json::Int(season)));
        }
        if item.index > 0 {
            members.push(member("episode", Json::Int(item.index)));
        }
    }
    let duration = version.and_then(|version| version_duration(item, version)).or(player_duration_ms).filter(|ms| *ms > 0);
    if let Some(ms) = duration {
        members.push(member("durationMs", Json::Int(ms)));
    }
    let hints = version.and_then(file_hints);
    let with_file = hints.map(|hints| {
        let mut full = members.clone();
        full.push(member("file", hints));
        Json::Object(full)
    });
    with_file
        .filter(|media| plx_owp::media::check(media, plx_owp::media::Direction::Send).is_ok())
        .or_else(|| Some(Json::Object(members)).filter(|media| plx_owp::media::check(media, plx_owp::media::Direction::Send).is_ok()))
}

fn file_hints(version: &Media) -> Option<Json> {
    let mut members = Vec::new();
    let size: Option<i64> = version.part.iter().map(|part| (part.size > 0).then_some(part.size)).sum();
    if let Some(size) = size.filter(|size| *size > 0) {
        members.push(member("sizeBytes", Json::Int(size)));
    }
    if let Some(name) = single_part_name(version).as_deref().and_then(descriptor_text) {
        members.push(member("name", text(&name)));
    }
    (!members.is_empty()).then_some(Json::Object(members))
}

fn ids_json(ids: &BTreeMap<String, String>) -> Option<Json> {
    let members: Vec<(Text, Json)> = ids.iter().map(|(namespace, id)| member(namespace, text(id))).collect();
    (!members.is_empty()).then_some(Json::Object(members))
}

fn member(name: &str, value: Json) -> (Text, Json) {
    (Text::new(name), value)
}

fn text(value: &str) -> Json {
    Json::Str(Text::new(value))
}

pub(crate) fn descriptor_text(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut space = false;
    for c in raw.chars() {
        if matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ') {
            space = !out.is_empty();
            continue;
        }
        if plx_owp::text::forbidden(c) {
            continue;
        }
        if space {
            out.push(' ');
        }
        space = false;
        out.push(c);
    }
    (!out.is_empty()).then_some(out)
}

pub(crate) fn describe_line(describe: u64, described: bool) -> String {
    let outcome = if described { "built" } else { "refused" };
    format!("watchparty: describe #{describe}: descriptor {outcome}")
}

pub(crate) fn resolve_line(search: u64, resolution: &Resolution) -> String {
    let via = match resolution.via {
        Some(Via::Nuvio) => " via nuvio",
        Some(Via::Guid) => " via guid",
        Some(Via::Title) => " via title",
        None => "",
    };
    let silent = match resolution.unanswered {
        0 => String::new(),
        servers => format!(", {servers} server(s) did not answer"),
    };
    match &resolution.answer {
        Ok(found) => format!("watchparty: resolve #{search}: {} candidate(s){via}{silent}", found.len()),
        Err(_) => format!("watchparty: resolve #{search}: no answer{silent}"),
    }
}

pub(crate) fn probe_line(probe: u64, duration_ms: Option<i64>) -> String {
    let known = if duration_ms.is_some() { "known" } else { "unknown" };
    format!("watchparty: probe #{probe}: duration {known}")
}

#[cfg(test)]
#[path = "watch_party_media_tests.rs"]
mod tests;
