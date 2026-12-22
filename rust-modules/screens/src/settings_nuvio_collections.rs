//! Settings > Collections: manager, collection/folder/source editor, pickers and JSON
//! import/export. One page owns the whole internal flow (manager → collection → folder → source,
//! plus pickers and JSON), so the Settings stack gains one destination while BACK walks the
//! internal modes and discards an unsaved collection draft on the way out.
//!
//! Every IO action goes through `plx_plex::plex::nuvio_collections`: the screen only reads the
//! cached snapshot, mutates the isolated in-memory draft, and queues writes/lookups on workers.
//! Incoming pull/snapshot publishes never replace an open draft.

use std::borrow::Cow;

use plx_machine::machine::{
    Canon, Cx, Delivery, Edge, Effects, EntryId, FocusKey, Fx, GroupId, Handled, InputKind,
    InputOwner, InstanceId, Key, LogicalState, Machine, MachineId, ScreenEvent, TextEdit,
};
use plx_machine::present::Provenance;
use plx_os::i18n::msg;
use plx_plex::plex::nuvio_collections as control;
use plx_ui::form::{Form, FormId, FormSection, FormTable, RowKey, RowKind};
use plx_ui::frame::Budget;
use plx_ui::route_screen::RouteLayout;
use plx_ui::screen::{
    DrawFrame, Enter, FocusSource, FocusTarget, HitSource, RenderStrategy, Screen,
};
use plx_ui::table::Row;
use plx_ui::table_screen::{Header, TableScreen};
use plx_ui::text_buffer::TextBuffer;
use plx_ui::Rect;
use serde_json::{json, Value};

use super::super::family::{form_activate, form_focus, form_right_target, InnerHost, SettingsPage};
use super::super::registry::word;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Id(u32);

impl FormId for Id {
    fn key(&self) -> RowKey {
        RowKey(self.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EditTarget {
    Collection(&'static str),
    Folder(&'static str),
    Source(&'static str),
    Search,
    Json,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Manager,
    Collection,
    Folder(usize),
    Source(usize, usize),
    AddonPicker(usize, Option<usize>),
    TmdbPicker(usize, Option<usize>),
    TraktPicker(usize, Option<usize>),
    Import,
    Export,
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum Act {
    Retry,
    OpenNew,
    OpenEdit(usize),
    OpenImport,
    OpenExport,
    DeleteCollection(usize),
    MoveCollection(usize, isize),
    Save,
    Discard,
    OpenFolder(usize),
    AddFolder,
    MoveFolder(usize, isize),
    DeleteFolder(usize),
    OpenSource(usize),
    MoveSource(usize, isize),
    DeleteSource(usize),
    OpenAddonPicker(usize, Option<usize>),
    OpenTmdbPicker(usize, Option<usize>),
    OpenTraktPicker(usize, Option<usize>),
    Edit(EditTarget),
    Toggle(&'static str),
    Cycle(&'static str),
    PickAddon(usize),
    PickLookup(usize),
    AddEmptySource,
    SearchTmdb,
    SearchTmdbFilter(&'static str),
    TraktLookup(&'static str),
    ImportCommit,
    Done,
}

const SORTS_TMDB: [&str; 6] = [
    "original",
    "popularity.desc",
    "vote_average.desc",
    "vote_count.desc",
    "primary_release_date.desc",
    "first_air_date.desc",
];
const SORTS_TRAKT: [&str; 8] = [
    "rank", "added", "title", "released", "runtime", "popularity", "percentage", "votes",
];
const TMDB_TYPES: [&str; 7] = [
    "LIST", "COLLECTION", "COMPANY", "NETWORK", "DISCOVER", "PERSON", "DIRECTOR",
];

fn cycle_str(values: &[&'static str], current: &str) -> &'static str {
    let idx = values.iter().position(|v| v.eq_ignore_ascii_case(current)).unwrap_or(0);
    values[(idx + 1) % values.len()]
}

fn get_str<'a>(value: &'a Value, key: &str) -> &'a str {
    let mut current = value;
    for part in key.split('.') {
        current = match current.get(part) {
            Some(next) => next,
            None => return "",
        };
    }
    current.as_str().unwrap_or("")
}

fn json_scalar_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn get_text(value: &Value, key: &str) -> String {
    let mut current = value;
    for part in key.split('.') {
        current = match current.get(part) {
            Some(next) => next,
            None => return String::new(),
        };
    }
    json_scalar_text(Some(current))
}

/// The display value of one editor field (maps enum-like fields to their localized labels; every
/// other field shows its stored text). Keeping the field keys here keeps UI text boundaries free
/// of raw JSON field names.
fn field_value_text(value: &Value, key: &str) -> String {
    match key {
        "viewMode" => view_mode_label(get_str(value, key)),
        "tileShape" => shape_label(get_str(value, key)),
        "mediaType" => media_label(get_str(value, key)),
        _ => get_text(value, key),
    }
}

fn display_title(value: &Value) -> String {
    get_text(value, "title")
}

fn collection_folder_count(value: &Value) -> usize {
    value
        .get("folders")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0)
}

fn source_provider_text(value: &Value) -> String {
    get_str(value, "provider").to_string()
}

fn get_bool(value: &Value, key: &str, default: bool) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn set_path(value: &mut Value, path: &str, new_value: Value) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut current = value;
    for (i, part) in parts.iter().enumerate() {
        if i + 1 == parts.len() {
            if let Some(object) = current.as_object_mut() {
                object.insert((*part).to_string(), new_value);
            }
            return;
        }
        if !current.get(*part).is_some_and(Value::is_object) {
            if let Some(object) = current.as_object_mut() {
                object.insert((*part).to_string(), json!({}));
            }
        }
        current = match current.get_mut(*part) {
            Some(next) => next,
            None => return,
        };
    }
}

fn toggle_bool(value: &mut Value, key: &str, default: bool) {
    let next = !get_bool(value, key, default);
    if let Some(object) = value.as_object_mut() {
        object.insert(key.to_string(), json!(next));
    }
}

fn parse_int_id(input: &str, marker: &str) -> Option<i64> {
    let raw = input.trim();
    if let Ok(id) = raw.parse::<i64>() {
        return (id > 0).then_some(id);
    }
    let lower = raw.to_ascii_lowercase();
    if let Some(index) = lower.find(marker) {
        let start = index + marker.len();
        let digits: String = raw[start..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(id) = digits.parse::<i64>() {
            return (id > 0).then_some(id);
        }
    }
    for k in ["?id=", "&id="] {
        if let Some(index) = lower.find(k) {
            let start = index + k.len();
            let digits: String = raw[start..].chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(id) = digits.parse::<i64>() {
                return (id > 0).then_some(id);
            }
        }
    }
    None
}

fn parse_tmdb_input(input: &str) -> Option<i64> {
    for marker in ["list/", "collection/", "company/", "network/", "person/"] {
        if let Some(id) = parse_int_id(input, marker) {
            return Some(id);
        }
    }
    parse_int_id(input, "")
}

fn parse_trakt_input(input: &str) -> Option<i64> {
    if let Some(id) = parse_int_id(input, "lists/") {
        return Some(id);
    }
    parse_int_id(input, "")
}

fn folder_array_mut(value: &mut Value) -> Option<&mut Vec<Value>> {
    value.get_mut("folders")?.as_array_mut()
}

fn source_array_mut(value: &mut Value, folder: usize) -> Option<&mut Vec<Value>> {
    folder_array_mut(value)?.get_mut(folder)?.get_mut("sources")?.as_array_mut()
}

fn blank_folder(id: String, title: String) -> Value {
    json!({
        "id": id,
        "title": title,
        "tileShape": "SQUARE",
        "hideTitle": false,
        "coverImageUrl": null,
        "heroBackdropUrl": null,
        "titleLogoUrl": null,
        "coverEmoji": null,
        "focusGifUrl": null,
        "focusGifEnabled": true,
        "heroVideoUrl": null,
        "sources": [],
    })
}

fn blank_tmdb_source(source_type: &str, media: &str, sort_by: &str) -> Value {
    json!({
        "provider": "tmdb",
        "tmdbSourceType": source_type,
        "title": "",
        "tmdbId": null,
        "mediaType": media,
        "sortBy": sort_by,
        "filters": {
            "withGenres": null, "withoutGenres": null,
            "releaseDateGte": null, "releaseDateLte": null,
            "voteAverageGte": null, "voteAverageLte": null,
            "voteCountGte": null, "withOriginalLanguage": null,
            "withOriginCountry": null, "withKeywords": null,
            "withoutKeywords": null, "withCompanies": null,
            "withoutCompanies": null, "withNetworks": null,
            "year": null, "watchRegion": null,
            "withWatchProviders": null, "withoutWatchProviders": null,
        },
    })
}

fn blank_trakt_source(media: &str, sort_by: &str, sort_how: &str) -> Value {
    json!({
        "provider": "trakt",
        "title": "",
        "traktListId": 0,
        "mediaType": media,
        "sortBy": sort_by,
        "sortHow": sort_how,
    })
}

fn field_label(key: &str) -> String {
    let label = match key {
        "title" => msg::nuvio_collections_field_title(),
        "id" => msg::nuvio_collections_field_id(),
        "viewMode" => msg::nuvio_collections_field_view_mode(),
        "showAllTab" => msg::nuvio_collections_field_show_all(),
        "pinToTop" => msg::nuvio_collections_field_pin_top(),
        "focusGlowEnabled" => msg::nuvio_collections_field_focus_glow(),
        "backdropImageUrl" => msg::nuvio_collections_field_backdrop(),
        "tileShape" => msg::nuvio_collections_field_tile_shape(),
        "hideTitle" => msg::nuvio_collections_field_hide_title(),
        "coverImageUrl" => msg::nuvio_collections_field_cover(),
        "heroBackdropUrl" => msg::nuvio_collections_field_hero_backdrop(),
        "titleLogoUrl" => msg::nuvio_collections_field_logo(),
        "coverEmoji" => msg::nuvio_collections_field_emoji(),
        "focusGifUrl" => msg::nuvio_collections_field_focus_gif(),
        "focusGifEnabled" => msg::nuvio_collections_field_focus_gif_enabled(),
        "heroVideoUrl" => msg::nuvio_collections_field_hero_video(),
        "addonId" => msg::nuvio_collections_field_addon_id(),
        "addonBaseUrl" => msg::nuvio_collections_field_addon_base_url(),
        "addonName" => msg::nuvio_collections_field_addon_name(),
        "type" => msg::nuvio_collections_field_catalog_type(),
        "catalogId" => msg::nuvio_collections_field_catalog_id(),
        "catalogName" => msg::nuvio_collections_field_catalog_name(),
        "genre" => msg::nuvio_collections_field_genre(),
        "tmdbSourceType" => msg::nuvio_collections_field_tmdb_source_type(),
        "mediaType" => msg::nuvio_collections_field_media_type(),
        "tmdbId" => msg::nuvio_collections_field_tmdb_id(),
        "sortBy" => msg::nuvio_collections_field_sort_by(),
        "traktListId" => msg::nuvio_collections_field_trakt_list_id(),
        "sortHow" => msg::nuvio_collections_field_sort_how(),
        "filters.withGenres" => msg::nuvio_collections_filter_with_genres(),
        "filters.withoutGenres" => msg::nuvio_collections_filter_without_genres(),
        "filters.releaseDateGte" => msg::nuvio_collections_filter_release_gte(),
        "filters.releaseDateLte" => msg::nuvio_collections_filter_release_lte(),
        "filters.voteAverageGte" => msg::nuvio_collections_filter_vote_gte(),
        "filters.voteAverageLte" => msg::nuvio_collections_filter_vote_lte(),
        "filters.voteCountGte" => msg::nuvio_collections_filter_vote_count(),
        "filters.withOriginalLanguage" => msg::nuvio_collections_filter_original_language(),
        "filters.withOriginCountry" => msg::nuvio_collections_filter_origin_country(),
        "filters.withKeywords" => msg::nuvio_collections_filter_with_keywords(),
        "filters.withoutKeywords" => msg::nuvio_collections_filter_without_keywords(),
        "filters.withCompanies" => msg::nuvio_collections_filter_with_companies(),
        "filters.withoutCompanies" => msg::nuvio_collections_filter_without_companies(),
        "filters.withNetworks" => msg::nuvio_collections_filter_with_networks(),
        "filters.year" => msg::nuvio_collections_filter_year(),
        "filters.watchRegion" => msg::nuvio_collections_filter_watch_region(),
        "filters.withWatchProviders" => msg::nuvio_collections_filter_watch_providers(),
        "filters.withoutWatchProviders" => msg::nuvio_collections_filter_without_watch_providers(),
        _ => msg::nuvio_collections_field_source(),
    };
    label.to_string()
}

fn view_mode_label(value: &str) -> String {
    match value.to_ascii_uppercase().as_str() {
        "ROWS" => msg::nuvio_collections_view_rows().to_string(),
        "FOLLOW_LAYOUT" => msg::nuvio_collections_view_follow().to_string(),
        _ => msg::nuvio_collections_view_tabbed().to_string(),
    }
}

fn shape_label(value: &str) -> String {
    match value.to_ascii_uppercase().as_str() {
        "POSTER" => msg::nuvio_collections_shape_poster().to_string(),
        "LANDSCAPE" | "WIDE" => msg::nuvio_collections_shape_landscape().to_string(),
        _ => msg::nuvio_collections_shape_square().to_string(),
    }
}

fn media_label(value: &str) -> String {
    if value.eq_ignore_ascii_case("TV") {
        msg::nuvio_collections_media_tv().to_string()
    } else {
        msg::nuvio_collections_media_movie().to_string()
    }
}

fn collection_title(value: &Value) -> String {
    let title = get_str(value, "title").trim();
    if title.is_empty() {
        get_str(value, "id").to_string()
    } else {
        title.to_string()
    }
}

pub(super) struct Page {
    entry: EntryId,
    form: FormTable<Id, Act, SettingsPage>,
    mode: Mode,
    sel: RowKey,
    editing: bool,
    edit_target: Option<EditTarget>,
    text: TextBuffer,
    search: String,
    json: TextBuffer,
    error: Option<String>,
    delete_armed: Option<usize>,
    tmdb_type_idx: usize,
    tmdb_media_tv: bool,
    tmdb_sort_idx: usize,
    trakt_media_tv: bool,
    trakt_sort_idx: usize,
    trakt_sort_how_desc: bool,
    picker_filter_field: Option<&'static str>,
    last_gen: u64,
    last_lookup_gen: u64,
    last_write_seq: Option<u64>,
    pending_write: Option<u64>,
}

fn empty_buffer() -> TextBuffer {
    TextBuffer::new(String::new(), 0)
}

struct FormBuild {
    form: Form<Id, Act, SettingsPage>,
    next: u32,
}

impl FormBuild {
    fn new() -> Self {
        Self { form: Form::new(), next: 1 }
    }
    fn section(&mut self, header: impl Into<String>) -> FormSection<Id, Act, SettingsPage> {
        FormSection::new(header)
    }
    fn item(
        &mut self,
        section: FormSection<Id, Act, SettingsPage>,
        kind: RowKind<SettingsPage>,
        act: Act,
        row: Row,
    ) -> FormSection<Id, Act, SettingsPage> {
        let id = Id(self.next);
        self.next += 1;
        section.item(id, kind, act, row)
    }
    fn push(&mut self, section: FormSection<Id, Act, SettingsPage>) {
        let form = std::mem::take(&mut self.form);
        self.form = form.section(section);
    }
    fn finish(self) -> Form<Id, Act, SettingsPage> {
        self.form
    }
}

impl Page {
    pub fn new(entry: EntryId) -> Self {
        control::refresh();
        let mut page = Self {
            entry,
            form: FormTable::page(super::super::registry::BAND),
            mode: Mode::Manager,
            sel: RowKey(1),
            editing: false,
            edit_target: None,
            text: empty_buffer(),
            search: String::new(),
            json: empty_buffer(),
            error: None,
            delete_armed: None,
            tmdb_type_idx: 0,
            tmdb_media_tv: false,
            tmdb_sort_idx: 0,
            trakt_media_tv: false,
            trakt_sort_idx: 0,
            trakt_sort_how_desc: false,
            picker_filter_field: None,
            last_gen: control::generation(),
            last_lookup_gen: control::lookup_generation(),
            last_write_seq: control::write_outcome().map(|o| o.seq),
            pending_write: None,
        };
        page.rebuild(None);
        page
    }

    fn tmdb_source_type(&self) -> &'static str {
        TMDB_TYPES[self.tmdb_type_idx % TMDB_TYPES.len()]
    }

    fn tmdb_media(&self) -> &'static str {
        if self.tmdb_media_tv { "TV" } else { "MOVIE" }
    }

    fn tmdb_sort(&self) -> &'static str {
        SORTS_TMDB[self.tmdb_sort_idx % SORTS_TMDB.len()]
    }

    fn trakt_media(&self) -> &'static str {
        if self.trakt_media_tv { "TV" } else { "MOVIE" }
    }

    fn trakt_sort(&self) -> &'static str {
        SORTS_TRAKT[self.trakt_sort_idx % SORTS_TRAKT.len()]
    }

    fn trakt_sort_how(&self) -> &'static str {
        if self.trakt_sort_how_desc { "desc" } else { "asc" }
    }

    fn current_field_text(&self, target: EditTarget) -> String {
        match target {
            EditTarget::Search => self.search.clone(),
            EditTarget::Json => self.json.text().to_string(),
            EditTarget::Collection(key) => control::draft().map(|v| get_text(&v, key)).unwrap_or_default(),
            EditTarget::Folder(key) => match self.mode {
                Mode::Folder(folder) => control::draft()
                    .and_then(|v| v.get("folders")?.get(folder)?.get(key).map(|_| get_text(v.get("folders").unwrap().get(folder).unwrap(), key)))
                    .unwrap_or_default(),
                _ => String::new(),
            },
            EditTarget::Source(key) => match self.mode {
                Mode::Source(folder, source) => control::draft()
                    .and_then(|v| {
                        let source_value = v.get("folders")?.get(folder)?.get("sources")?.get(source)?;
                        Some(get_text(source_value, key))
                    })
                    .unwrap_or_default(),
                _ => String::new(),
            },
        }
    }

    fn manager_form(&mut self) -> FormBuild {
        let mut build = FormBuild::new();
        if let Some(error) = &self.error {
            let section = build.section("").note(error.clone());
            build.push(section);
        }
        let snapshot = control::snapshot();
        if !control::loaded() {
            // placeholder-exempt: the loading read-out is a form note row, not a painted placeholder.
            let mut section = build.section(msg::nuvio_collections_title())
                .note(msg::nuvio_collections_loading());
            section = build.item(
                section,
                RowKind::Button,
                Act::Retry,
                Row::new(msg::settings_retry()),
            );
            build.push(section);
            return build;
        }
        let status = if snapshot.pending_push {
            msg::nuvio_collections_sync_pending()
        } else {
            msg::nuvio_collections_sync_saved()
        };
        let mut actions = build.section(msg::nuvio_collections_title()).note(status);
        actions = build.item(
            actions,
            RowKind::Button,
            Act::OpenNew,
            Row::new(msg::nuvio_collections_new()),
        );
        actions = build.item(
            actions,
            RowKind::Button,
            Act::OpenImport,
            Row::new(msg::nuvio_collections_import()),
        );
        actions = build.item(
            actions,
            RowKind::Button,
            Act::OpenExport,
            Row::new(msg::nuvio_collections_export()),
        );
        build.push(actions);
        if snapshot.collections.is_empty() {
            let section = build.section("").note(msg::nuvio_collections_empty());
            build.push(section);
        }
        for (index, collection) in snapshot.collections.iter().enumerate() {
            let title = collection_title(collection);
            let folders = collection_folder_count(collection);
            let mut section = build.section(title);
            section = build.item(
                section,
                RowKind::Button,
                Act::OpenEdit(index),
                Row::new(msg::nuvio_collections_edit())
                    .value(format!("{}: {}", msg::nuvio_collections_folders(), folders)),
            );
            let up = build.item(
                section,
                RowKind::Button,
                Act::MoveCollection(index, -1),
                Row::new(msg::nuvio_collections_move_up()),
            );
            section = if index == 0 { up.disabled(true) } else { up };
            let down = build.item(
                section,
                RowKind::Button,
                Act::MoveCollection(index, 1),
                Row::new(msg::nuvio_collections_move_down()),
            );
            section = if index + 1 >= snapshot.collections.len() { down.disabled(true) } else { down };
            let delete_label = if self.delete_armed == Some(index) {
                msg::nuvio_collections_delete_again()
            } else {
                msg::nuvio_collections_delete()
            };
            section = build.item(
                section,
                RowKind::Button,
                Act::DeleteCollection(index),
                Row::new(delete_label).destructive(true),
            );
            build.push(section);
        }
        build
    }

    fn collection_form(&mut self) -> FormBuild {
        let mut build = FormBuild::new();
        if let Some(error) = &self.error {
            let section = build.section("").note(error.clone());
            build.push(section);
        }
        let Some(draft) = control::draft() else {
            let section = build.section("").note(msg::nuvio_collections_empty());
            build.push(section);
            return build;
        };
        let mut section = build.section(msg::nuvio_collections_section_collection());
        for key in ["title", "id"] {
            let value = get_text(&draft, key);
            section = build.item(
                section,
                RowKind::Button,
                Act::Edit(EditTarget::Collection(key)),
                Row::new(field_label(key)).value(value),
            );
        }
        for key in ["viewMode"] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Cycle(key),
                Row::new(field_label(key)).value(field_value_text(&draft, key)),
            );
        }
        for (key, default) in [
            ("showAllTab", true),
            ("pinToTop", false),
            ("focusGlowEnabled", true),
        ] {
            section = build.item(
                section,
                RowKind::Toggle,
                Act::Toggle(key),
                Row::new(field_label(key)).toggle(get_bool(&draft, key, default)),
            );
        }
        for key in ["backdropImageUrl"] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Edit(EditTarget::Collection(key)),
                Row::new(field_label(key)).value(field_value_text(&draft, key)),
            );
        }
        build.push(section);

        let mut folders = build.section(msg::nuvio_collections_folders());
        let folder_values = draft.get("folders").and_then(Value::as_array).cloned().unwrap_or_default();
        let folder_count = folder_values.len();
        if folder_count == 0 {
            folders = folders.note(msg::nuvio_collections_no_folders());
        }
        folders = build.item(
            folders,
            RowKind::Button,
            Act::AddFolder,
            Row::new(msg::nuvio_collections_add_folder()),
        );
        for (index, folder) in folder_values.iter().enumerate() {
            let title = display_title(folder);
            let title = if title.trim().is_empty() {
                format!("{} {}", msg::nuvio_collections_folder(), index + 1)
            } else {
                title
            };
            folders = build.item(
                folders,
                RowKind::Button,
                Act::OpenFolder(index),
                Row::new(title),
            );
            let up = build.item(
                folders,
                RowKind::Button,
                Act::MoveFolder(index, -1),
                Row::new(msg::nuvio_collections_move_up()),
            );
            folders = if index == 0 { up.disabled(true) } else { up };
            let down = build.item(
                folders,
                RowKind::Button,
                Act::MoveFolder(index, 1),
                Row::new(msg::nuvio_collections_move_down()),
            );
            folders = if index + 1 >= folder_count { down.disabled(true) } else { down };
            folders = build.item(
                folders,
                RowKind::Button,
                Act::DeleteFolder(index),
                Row::new(msg::nuvio_collections_delete()).destructive(true),
            );
        }
        build.push(folders);

        let mut actions = build.section("");
        if self.pending_write.is_some() {
            actions = actions.note(msg::nuvio_collections_saving());
        }
        let save = build.item(
            actions,
            RowKind::Button,
            Act::Save,
            Row::new(msg::nuvio_collections_save()),
        );
        actions = if self.pending_write.is_some() { save.disabled(true) } else { save };
        let discard = build.item(
            actions,
            RowKind::Button,
            Act::Discard,
            Row::new(msg::nuvio_collections_discard()).destructive(true),
        );
        actions = if self.pending_write.is_some() { discard.disabled(true) } else { discard };
        build.push(actions);
        build
    }

    fn folder_form(&mut self, folder: usize) -> FormBuild {
        let mut build = FormBuild::new();
        if let Some(error) = &self.error {
            let section = build.section("").note(error.clone());
            build.push(section);
        }
        let Some(draft) = control::draft() else { return build };
        let Some(folder_value) = draft.get("folders").and_then(Value::as_array).and_then(|a| a.get(folder)).cloned() else {
            return build;
        };
        let mut section = build.section(msg::nuvio_collections_section_folder());
        for key in ["title", "id"] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Edit(EditTarget::Folder(key)),
                Row::new(field_label(key)).value(get_text(&folder_value, key)),
            );
        }
        for key in ["tileShape"] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Cycle(key),
                Row::new(field_label(key)).value(field_value_text(&folder_value, key)),
            );
        }
        for (key, default) in [("hideTitle", false), ("focusGifEnabled", true)] {
            section = build.item(
                section,
                RowKind::Toggle,
                Act::Toggle(key),
                Row::new(field_label(key)).toggle(get_bool(&folder_value, key, default)),
            );
        }
        for key in [
            "coverImageUrl",
            "heroBackdropUrl",
            "titleLogoUrl",
            "coverEmoji",
            "focusGifUrl",
            "heroVideoUrl",
        ] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Edit(EditTarget::Folder(key)),
                Row::new(field_label(key)).value(get_text(&folder_value, key)),
            );
        }
        build.push(section);

        let mut sources = build.section(msg::nuvio_collections_sources());
        let source_values = folder_value.get("sources").and_then(Value::as_array).cloned().unwrap_or_default();
        if source_values.is_empty() {
            sources = sources.note(msg::nuvio_collections_no_sources());
        }
        for (index, source) in source_values.iter().enumerate() {
            let title = display_title(source);
            let title = if title.trim().is_empty() {
                format!("{} {}", msg::nuvio_collections_source(), index + 1)
            } else {
                title
            };
            sources = build.item(
                sources,
                RowKind::Button,
                Act::OpenSource(index),
                Row::new(title).value(source_provider_text(source)),
            );
            let up = build.item(
                sources,
                RowKind::Button,
                Act::MoveSource(index, -1),
                Row::new(msg::nuvio_collections_move_up()),
            );
            sources = if index == 0 { up.disabled(true) } else { up };
            let down = build.item(
                sources,
                RowKind::Button,
                Act::MoveSource(index, 1),
                Row::new(msg::nuvio_collections_move_down()),
            );
            sources = if index + 1 >= source_values.len() { down.disabled(true) } else { down };
            sources = build.item(
                sources,
                RowKind::Button,
                Act::DeleteSource(index),
                Row::new(msg::nuvio_collections_remove()).destructive(true),
            );
        }
        build.push(sources);

        let mut add = build.section(msg::nuvio_collections_add_source());
        add = build.item(
            add,
            RowKind::Button,
            Act::OpenAddonPicker(folder, None),
            Row::new(msg::nuvio_collections_add_addon()),
        );
        add = build.item(
            add,
            RowKind::Button,
            Act::OpenTmdbPicker(folder, None),
            Row::new(msg::nuvio_collections_add_tmdb()),
        );
        add = build.item(
            add,
            RowKind::Button,
            Act::OpenTraktPicker(folder, None),
            Row::new(msg::nuvio_collections_add_trakt()),
        );
        build.push(add);
        build
    }

    fn source_form(&mut self, folder: usize, source: usize) -> FormBuild {
        let mut build = FormBuild::new();
        if let Some(error) = &self.error {
            let section = build.section("").note(error.clone());
            build.push(section);
        }
        let Some(draft) = control::draft() else { return build };
        let Some(value) = draft
            .get("folders")
            .and_then(Value::as_array)
            .and_then(|a| a.get(folder))
            .and_then(|f| f.get("sources"))
            .and_then(Value::as_array)
            .and_then(|a| a.get(source))
            .cloned()
        else {
            return build;
        };
        let provider = {
            let raw = get_str(&value, "provider").trim().to_ascii_lowercase();
            if raw.is_empty() { "addon".to_string() } else { raw }
        };
        let mut section = build.section(msg::nuvio_collections_section_source());
        match provider.as_str() {
            "addon" => {
                for key in [
                    "title",
                    "addonId",
                    "addonBaseUrl",
                    "addonName",
                    "type",
                    "catalogId",
                    "catalogName",
                ] {
                    section = build.item(
                        section,
                        RowKind::Button,
                        Act::Edit(EditTarget::Source(key)),
                        Row::new(field_label(key)).value(get_text(&value, key)),
                    );
                }
                for key in ["genre"] {
                    section = build.item(
                        section,
                        RowKind::Button,
                        Act::Cycle(key),
                        Row::new(field_label(key)).value(field_value_text(&value, key)),
                    );
                    section = build.item(
                        section,
                        RowKind::Button,
                        Act::Edit(EditTarget::Source(key)),
                        Row::new(msg::nuvio_collections_edit_genre()).value(field_value_text(&value, key)),
                    );
                }
                section = build.item(
                    section,
                    RowKind::Button,
                    Act::OpenAddonPicker(folder, Some(source)),
                    Row::new(msg::nuvio_collections_choose_catalog()),
                );
            }
            "tmdb" => {
                for key in ["tmdbSourceType", "mediaType"] {
                    section = build.item(
                        section,
                        RowKind::Button,
                        Act::Cycle(key),
                        Row::new(field_label(key)).value(field_value_text(&value, key)),
                    );
                }
                for key in ["title", "tmdbId"] {
                    section = build.item(
                        section,
                        RowKind::Button,
                        Act::Edit(EditTarget::Source(key)),
                        Row::new(field_label(key)).value(field_value_text(&value, key)),
                    );
                }
                for key in ["sortBy"] {
                    section = build.item(
                        section,
                        RowKind::Button,
                        Act::Cycle(key),
                        Row::new(field_label(key)).value(field_value_text(&value, key)),
                    );
                }
                section = build.item(
                    section,
                    RowKind::Button,
                    Act::SearchTmdb,
                    Row::new(msg::nuvio_collections_load_metadata()),
                );
                section = build.item(
                    section,
                    RowKind::Button,
                    Act::Edit(EditTarget::Search),
                    Row::new(msg::nuvio_collections_search_query()).value(self.search.clone()),
                );
                section = build.item(
                    section,
                    RowKind::Button,
                    Act::SearchTmdbFilter("filters.withKeywords"),
                    Row::new(msg::nuvio_collections_search_keywords()),
                );
                section = build.item(
                    section,
                    RowKind::Button,
                    Act::SearchTmdbFilter("filters.withGenres"),
                    Row::new(msg::nuvio_collections_load_genres()),
                );
                section = build.item(
                    section,
                    RowKind::Button,
                    Act::OpenTmdbPicker(folder, Some(source)),
                    Row::new(msg::nuvio_collections_choose_tmdb_source()),
                );
            }
            "trakt" => {
                for key in ["title", "traktListId"] {
                    section = build.item(
                        section,
                        RowKind::Button,
                        Act::Edit(EditTarget::Source(key)),
                        Row::new(field_label(key)).value(field_value_text(&value, key)),
                    );
                }
                for key in ["mediaType", "sortBy", "sortHow"] {
                    section = build.item(
                        section,
                        RowKind::Button,
                        Act::Cycle(key),
                        Row::new(field_label(key)).value(field_value_text(&value, key)),
                    );
                }
                section = build.item(
                    section,
                    RowKind::Button,
                    Act::Edit(EditTarget::Search),
                    Row::new(msg::nuvio_collections_search_query()).value(self.search.clone()),
                );
                section = build.item(
                    section,
                    RowKind::Button,
                    Act::TraktLookup("import"),
                    Row::new(msg::nuvio_collections_load_metadata()),
                );
                section = build.item(
                    section,
                    RowKind::Button,
                    Act::OpenTraktPicker(folder, Some(source)),
                    Row::new(msg::nuvio_collections_choose_trakt_source()),
                );
            }
            _ => {}
        }
        build.push(section);

        if provider == "tmdb" {
            let mut filters = build.section(msg::nuvio_collections_filters());
            for path in [
                "filters.withGenres",
                "filters.withoutGenres",
                "filters.releaseDateGte",
                "filters.releaseDateLte",
                "filters.voteAverageGte",
                "filters.voteAverageLte",
                "filters.voteCountGte",
                "filters.withOriginalLanguage",
                "filters.withOriginCountry",
                "filters.withKeywords",
                "filters.withoutKeywords",
                "filters.withCompanies",
                "filters.withoutCompanies",
                "filters.withNetworks",
                "filters.year",
                "filters.watchRegion",
                "filters.withWatchProviders",
                "filters.withoutWatchProviders",
            ] {
                let value_text = get_text(&value, path);
                filters = build.item(
                    filters,
                    RowKind::Button,
                    Act::Edit(EditTarget::Source(path)),
                    Row::new(field_label(path)).value(value_text),
                );
            }
            build.push(filters);
        }
        if self.lookup_active() {
            self.lookup_results_section(&mut build);
        }
        build
    }

    fn addon_picker_form(&mut self, _folder: usize, _target: Option<usize>) -> FormBuild {
        let mut build = FormBuild::new();
        if let Some(error) = &self.error {
            let section = build.section("").note(error.clone());
            build.push(section);
        }
        let snapshot = control::snapshot();
        let mut section = build.section(msg::nuvio_collections_choose_catalog());
        if snapshot.catalogs.is_empty() {
            section = section.note(msg::nuvio_collections_no_addon_catalogs());
        }
        for (index, catalog) in snapshot.catalogs.iter().enumerate() {
            let title = format!("{} · {}", catalog.addon_name, catalog.catalog_name);
            section = build.item(
                section,
                RowKind::Button,
                Act::PickAddon(index),
                Row::new(title).value(format!("{} / {}", catalog.type_, catalog.catalog_id)),
            );
        }
        build.push(section);
        build
    }

    fn lookup_active(&self) -> bool {
        let (_, lookup) = control::lookup_state();
        !lookup.kind.is_empty() || lookup.loading || lookup.error.is_some() || !lookup.rows.is_empty()
    }

    fn lookup_results_section(&mut self, build: &mut FormBuild) {
        let (_, lookup) = control::lookup_state();
        let mut section = build.section(msg::nuvio_collections_results());
        if lookup.loading {
            section = section.note(msg::nuvio_collections_searching());
        } else if let Some(error) = &lookup.error {
            section = section.note(error.clone());
        } else if lookup.rows.is_empty() {
            section = section.note(msg::nuvio_collections_no_results());
        }
        for (index, row) in lookup.rows.iter().enumerate() {
            section = build.item(
                section,
                RowKind::Button,
                Act::PickLookup(index),
                Row::new(&row.title).server_label().value(&row.subtitle),
            );
        }
        build.push(section);
    }

    fn tmdb_picker_form(&mut self) -> FormBuild {
        let mut build = FormBuild::new();
        if let Some(error) = &self.error {
            let section = build.section("").note(error.clone());
            build.push(section);
        }
        let mut section = build.section(msg::nuvio_collections_tmdb_picker());
        for key in ["tmdbSourceType"] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Cycle(key),
                Row::new(field_label(key)).value(self.tmdb_source_type()),
            );
        }
        for key in ["mediaType"] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Cycle(key),
                Row::new(field_label(key)).value(media_label(self.tmdb_media())),
            );
        }
        for key in ["sortBy"] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Cycle(key),
                Row::new(field_label(key)).value(self.tmdb_sort()),
            );
        }
        section = build.item(
            section,
            RowKind::Button,
            Act::Edit(EditTarget::Search),
            Row::new(msg::nuvio_collections_search_query()).value(self.search.clone()),
        );
        section = build.item(
            section,
            RowKind::Button,
            Act::SearchTmdb,
            Row::new(msg::nuvio_collections_search()),
        );
        section = build.item(
            section,
            RowKind::Button,
            Act::SearchTmdbFilter("filters.withKeywords"),
            Row::new(msg::nuvio_collections_search_keywords()),
        );
        section = build.item(
            section,
            RowKind::Button,
            Act::SearchTmdbFilter("filters.withGenres"),
            Row::new(msg::nuvio_collections_load_genres()),
        );
        section = build.item(
            section,
            RowKind::Button,
            Act::AddEmptySource,
            Row::new(msg::nuvio_collections_add_empty()),
        );
        build.push(section);
        self.lookup_results_section(&mut build);
        build
    }

    fn trakt_picker_form(&mut self) -> FormBuild {
        let mut build = FormBuild::new();
        if let Some(error) = &self.error {
            let section = build.section("").note(error.clone());
            build.push(section);
        }
        let mut section = build.section(msg::nuvio_collections_trakt_picker());
        for key in ["mediaType"] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Cycle(key),
                Row::new(field_label(key)).value(media_label(self.trakt_media())),
            );
        }
        for key in ["sortBy"] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Cycle(key),
                Row::new(field_label(key)).value(self.trakt_sort()),
            );
        }
        for key in ["sortHow"] {
            section = build.item(
                section,
                RowKind::Button,
                Act::Cycle(key),
                Row::new(field_label(key)).value(self.trakt_sort_how()),
            );
        }
        section = build.item(
            section,
            RowKind::Button,
            Act::Edit(EditTarget::Search),
            Row::new(msg::nuvio_collections_search_query()).value(self.search.clone()),
        );
        section = build.item(
            section,
            RowKind::Button,
            Act::TraktLookup("search"),
            Row::new(msg::nuvio_collections_search()),
        );
        section = build.item(
            section,
            RowKind::Button,
            Act::TraktLookup("trending"),
            Row::new(msg::nuvio_collections_trending()),
        );
        section = build.item(
            section,
            RowKind::Button,
            Act::TraktLookup("popular"),
            Row::new(msg::nuvio_collections_popular()),
        );
        section = build.item(
            section,
            RowKind::Button,
            Act::TraktLookup("import"),
            Row::new(msg::nuvio_collections_load_metadata()),
        );
        section = build.item(
            section,
            RowKind::Button,
            Act::AddEmptySource,
            Row::new(msg::nuvio_collections_add_empty()),
        );
        build.push(section);
        self.lookup_results_section(&mut build);
        build
    }

    fn import_form(&mut self) -> FormBuild {
        let mut build = FormBuild::new();
        if let Some(error) = &self.error {
            let section = build.section("").note(error.clone());
            build.push(section);
        }
        let mut section = build.section(msg::nuvio_collections_import())
            .note(msg::nuvio_collections_import_hint());
        if self.pending_write.is_some() {
            section = section.note(msg::nuvio_collections_saving());
        }
        section = build.item(
            section,
            RowKind::Button,
            Act::Edit(EditTarget::Json),
            Row::new(msg::nuvio_collections_json()).value(self.json.text().to_string()),
        );
        let commit = build.item(
            section,
            RowKind::Button,
            Act::ImportCommit,
            Row::new(msg::nuvio_collections_import_action()),
        );
        section = if self.pending_write.is_some() { commit.disabled(true) } else { commit };
        build.push(section);
        build
    }

    fn export_form(&mut self) -> FormBuild {
        let mut build = FormBuild::new();
        let mut section = build.section(msg::nuvio_collections_export())
            .note(msg::nuvio_collections_export_help())
            .note(control::export_json());
        section = build.item(
            section,
            RowKind::Button,
            Act::Done,
            Row::new(msg::settings_done()),
        );
        build.push(section);
        build
    }

    fn build_form(&mut self) -> Form<Id, Act, SettingsPage> {
        let build = match self.mode {
            Mode::Manager => self.manager_form(),
            Mode::Collection => self.collection_form(),
            Mode::Folder(folder) => self.folder_form(folder),
            Mode::Source(folder, source) => self.source_form(folder, source),
            Mode::AddonPicker(folder, target) => self.addon_picker_form(folder, target),
            Mode::TmdbPicker(..) => self.tmdb_picker_form(),
            Mode::TraktPicker(..) => self.trakt_picker_form(),
            Mode::Import => self.import_form(),
            Mode::Export => self.export_form(),
        };
        build.finish()
    }

    fn rebuild(&mut self, keep: Option<Id>) {
        let form = self.build_form();
        self.form.set(form, keep.as_ref());
        self.sel = self
            .form
            .key_at(self.form.table.sel.max(0) as usize)
            .map_or(RowKey(1), |k| k);
    }

    fn keyboard(&mut self, up: bool, fx: &mut Effects<'_, InnerHost>) {
        if self.editing == up {
            return;
        }
        self.editing = up;
        fx.push(Fx::Deliver(
            MachineId::Instance(InstanceId(0)),
            Delivery::Keyboard { up },
        ));
        fx.invalidate(Provenance::Input);
    }

    fn start_edit(&mut self, target: EditTarget, fx: &mut Effects<'_, InnerHost>) {
        let text = self.current_field_text(target);
        let caret = text.len();
        self.text = TextBuffer::new(text, caret);
        self.edit_target = Some(target);
        self.keyboard(true, fx);
        self.rebuild(self.form.selected_id().cloned());
    }

    fn apply_text_buffer(&mut self) {
        let Some(target) = self.edit_target else { return };
        let text = self.text.text().to_string();
        match target {
            EditTarget::Search => self.search = text,
            EditTarget::Json => {
                let len = text.len();
                self.json = TextBuffer::new(text, len);
            }
            EditTarget::Collection(key) => {
                control::update_draft(|draft| set_path(draft, key, json!(text)));
            }
            EditTarget::Folder(key) => {
                if let Mode::Folder(folder) = self.mode {
                    control::update_draft(|draft| {
                        if let Some(value) = folder_array_mut(draft).and_then(|a| a.get_mut(folder)) {
                            if let Some(object) = value.as_object_mut() {
                                object.insert(key.to_string(), json!(text));
                            }
                        }
                    });
                }
            }
            EditTarget::Source(key) => {
                if let Mode::Source(folder, source) = self.mode {
                    control::update_draft(|draft| {
                        let Some(value) = source_array_mut(draft, folder).and_then(|a| a.get_mut(source)) else {
                            return;
                        };
                        let stored = if key == "tmdbId" {
                            parse_tmdb_input(&text).map(|id| json!(id)).unwrap_or_else(|| json!(text.trim()))
                        } else if key == "traktListId" {
                            parse_trakt_input(&text).map(|id| json!(id)).unwrap_or_else(|| json!(text.trim()))
                        } else {
                            json!(text)
                        };
                        set_path(value, key, stored);
                    });
                }
            }
        }
    }

    fn push_folder_source(&mut self, folder: usize, source_value: Value, target: Option<usize>) -> usize {
        let mut index = 0usize;
        control::update_draft(|draft| {
            let Some(folder_value) = folder_array_mut(draft).and_then(|a| a.get_mut(folder)) else {
                return;
            };
            if !folder_value.get("sources").is_some_and(Value::is_array) {
                if let Some(object) = folder_value.as_object_mut() {
                    object.insert("sources".into(), json!([]));
                }
            }
            let sources = folder_value.get_mut("sources").and_then(Value::as_array_mut).unwrap();
            if let Some(slot) = target.filter(|slot| *slot < sources.len()) {
                sources[slot] = source_value;
                index = slot;
            } else {
                index = sources.len();
                sources.push(source_value);
            }
        });
        index
    }

    fn open_picker(&mut self, mode: Mode) {
        self.search.clear();
        self.picker_filter_field = None;
        control::clear_lookup();
        self.mode = mode;
        self.error = None;
        self.rebuild(Some(Id(1)));
    }

    /// Leaving an editor/picker view drops any picker search answer it owned, so a later source
    /// editor never shows results fetched for another source or mode.
    fn reset_lookup(&mut self) {
        self.picker_filter_field = None;
        control::clear_lookup();
    }

    fn back(&mut self) {
        if !matches!(self.mode, Mode::Manager) {
            self.reset_lookup();
        }
        match self.mode {
            Mode::Manager => {}
            Mode::Collection => {
                control::discard_draft();
                self.mode = Mode::Manager;
                self.rebuild(Some(Id(1)));
            }
            Mode::Folder(_) => {
                self.mode = Mode::Collection;
                self.rebuild(Some(Id(1)));
            }
            Mode::Source(folder, _) => {
                self.mode = Mode::Folder(folder);
                self.rebuild(Some(Id(1)));
            }
            Mode::AddonPicker(folder, Some(source))
            | Mode::TmdbPicker(folder, Some(source))
            | Mode::TraktPicker(folder, Some(source)) => {
                self.mode = Mode::Source(folder, source);
                self.rebuild(Some(Id(1)));
            }
            Mode::AddonPicker(folder, None)
            | Mode::TmdbPicker(folder, None)
            | Mode::TraktPicker(folder, None) => {
                self.mode = Mode::Folder(folder);
                self.rebuild(Some(Id(1)));
            }
            Mode::Import | Mode::Export => {
                self.error = None;
                self.mode = Mode::Manager;
                self.rebuild(Some(Id(1)));
            }
        }
    }

    fn matching_catalog_genres(&self, source: &Value) -> Vec<String> {
        let addon_id = get_str(source, "addonId");
        let type_ = get_str(source, "type");
        let catalog_id = get_str(source, "catalogId");
        let base = catalog_id.split(',').next().unwrap_or(catalog_id);
        control::snapshot()
            .catalogs
            .into_iter()
            .find(|catalog| {
                catalog.addon_id == addon_id
                    && catalog.type_.eq_ignore_ascii_case(type_)
                    && (catalog.catalog_id == catalog_id || catalog.catalog_id == base)
            })
            .map(|catalog| catalog.genres)
            .unwrap_or_default()
    }

    fn start_tmdb_lookup(&mut self, filter_field: Option<&'static str>) {
        let (source_type, media, query) = match self.mode {
            Mode::Source(folder, source) => {
                let draft = control::draft().unwrap_or(Value::Null);
                let value = draft
                    .get("folders")
                    .and_then(Value::as_array)
                    .and_then(|a| a.get(folder))
                    .and_then(|f| f.get("sources"))
                    .and_then(Value::as_array)
                    .and_then(|a| a.get(source));
                let source_type = value.map(|v| get_str(v, "tmdbSourceType")).unwrap_or("LIST").to_string();
                let media = value.map(|v| get_str(v, "mediaType")).unwrap_or("MOVIE").to_string();
                let typed = value.map(|v| get_text(v, "tmdbId")).unwrap_or_default();
                let query = if self.search.trim().is_empty() { typed } else { self.search.clone() };
                (source_type, media, query)
            }
            _ => (
                self.tmdb_source_type().to_string(),
                self.tmdb_media().to_string(),
                self.search.clone(),
            ),
        };
        self.picker_filter_field = filter_field;
        let kind = match filter_field {
            Some("filters.withKeywords") => {
                if query.trim().is_empty() {
                    self.reset_lookup();
                    self.error = Some(msg::nuvio_collections_search_query_missing().to_string());
                    self.rebuild(self.form.selected_id().cloned());
                    return;
                }
                "tmdb:search:keyword".to_string()
            }
            Some("filters.withGenres") => {
                format!("tmdb:genres:{}", if media.eq_ignore_ascii_case("TV") { "tv" } else { "movie" })
            }
            _ => {
                let upper = source_type.to_ascii_uppercase();
                if upper == "DISCOVER" {
                    self.reset_lookup();
                    self.error = Some(msg::nuvio_collections_discover_no_lookup().to_string());
                    self.rebuild(self.form.selected_id().cloned());
                    return;
                }
                let numeric = parse_tmdb_input(&query).is_some();
                match upper.as_str() {
                    "COMPANY" if !numeric => "tmdb:search:company".to_string(),
                    "COLLECTION" if !numeric => "tmdb:search:collection".to_string(),
                    "PERSON" | "DIRECTOR" if !numeric => "tmdb:search:person".to_string(),
                    "LIST" | "NETWORK" if !numeric => {
                        self.reset_lookup();
                        self.error = Some(msg::nuvio_collections_tmdb_id_required().to_string());
                        self.rebuild(self.form.selected_id().cloned());
                        return;
                    }
                    _ => format!("tmdb:import:{upper}"),
                }
            }
        };
        self.error = None;
        if !control::start_lookup(&kind, &query) {
            self.reset_lookup();
            self.error = Some(msg::nuvio_collections_lookup_unavailable().to_string());
        }
        self.rebuild(self.form.selected_id().cloned());
    }

    fn start_trakt_lookup(&mut self, mode: &'static str) {
        let query = match self.mode {
            Mode::Source(folder, source) => {
                if self.search.trim().is_empty() {
                    control::draft()
                        .and_then(|draft| {
                            let v = draft
                                .get("folders")?
                                .get(folder)?
                                .get("sources")?
                                .get(source)?;
                            Some(get_text(v, "traktListId"))
                        })
                        .unwrap_or_default()
                } else {
                    self.search.clone()
                }
            }
            _ => self.search.clone(),
        };
        self.picker_filter_field = None;
        let kind = format!("trakt:{mode}");
        self.error = None;
        if !control::start_lookup(&kind, &query) {
            self.reset_lookup();
            self.error = Some(msg::nuvio_collections_lookup_unavailable().to_string());
        }
        self.rebuild(self.form.selected_id().cloned());
    }

    fn activate(&mut self, act: Act, fx: &mut Effects<'_, InnerHost>) {
        match act {
            Act::Retry => control::refresh(),
            Act::OpenNew => {
                self.reset_lookup();
                control::begin_new();
                control::refresh_for_edit();
                self.mode = Mode::Collection;
                self.error = None;
                self.rebuild(Some(Id(1)));
            }
            Act::OpenEdit(index) => {
                if control::begin_edit(index) {
                    self.reset_lookup();
                    control::refresh_for_edit();
                    self.mode = Mode::Collection;
                    self.error = None;
                    self.rebuild(Some(Id(1)));
                } else {
                    self.error = Some(msg::nuvio_collections_collection_missing().to_string());
                    control::refresh();
                    self.rebuild(self.form.selected_id().cloned());
                }
            }
            Act::OpenImport => {
                self.error = None;
                self.json = empty_buffer();
                self.mode = Mode::Import;
                self.rebuild(Some(Id(1)));
            }
            Act::OpenExport => {
                self.error = None;
                self.mode = Mode::Export;
                self.rebuild(Some(Id(1)));
            }
            Act::DeleteCollection(index) => {
                if self.delete_armed == Some(index) {
                    self.delete_armed = None;
                    if control::delete(index).is_some() {
                        self.error = None;
                    } else {
                        self.error = Some(msg::nuvio_collections_write_failed().to_string());
                    }
                } else {
                    self.delete_armed = Some(index);
                }
                self.rebuild(self.form.selected_id().cloned());
            }
            Act::MoveCollection(index, delta) => {
                if let Some(to) = index.checked_add_signed(delta) {
                    let count = control::collections().len();
                    if to < count {
                        if control::reorder(index, to).is_some() {
                            self.error = None;
                            self.delete_armed = None;
                        } else {
                            self.error = Some(msg::nuvio_collections_write_failed().to_string());
                        }
                    }
                }
                self.rebuild(self.form.selected_id().cloned());
            }
            Act::Save => {
                if let Some(draft) = control::draft() {
                    let index = control::draft_index();
                    if let Some(seq) = control::save_document(index, draft) {
                        self.pending_write = Some(seq);
                        self.error = None;
                    } else {
                        self.error = Some(msg::nuvio_collections_write_failed().to_string());
                    }
                    self.rebuild(self.form.selected_id().cloned());
                }
            }
            Act::Discard => {
                self.reset_lookup();
                control::discard_draft();
                self.mode = Mode::Manager;
                self.error = None;
                self.rebuild(Some(Id(1)));
            }
            Act::AddFolder => {
                let mut index = 0usize;
                control::update_draft(|draft| {
                    let folders = if draft.get("folders").is_some_and(Value::is_array) {
                        folder_array_mut(draft).unwrap()
                    } else {
                        if let Some(object) = draft.as_object_mut() {
                            object.insert("folders".into(), json!([]));
                        }
                        folder_array_mut(draft).unwrap()
                    };
                    let mut n = folders.len() + 1;
                    let id = loop {
                        let candidate = format!("folder-{n}");
                        if !folders.iter().any(|f| get_str(f, "id") == candidate) {
                            break candidate;
                        }
                        n += 1;
                    };
                    let title = format!("{} {}", msg::nuvio_collections_new_folder(), n);
                    index = folders.len();
                    folders.push(blank_folder(id, title));
                });
                self.mode = Mode::Folder(index);
                self.rebuild(Some(Id(1)));
            }
            Act::OpenFolder(index) => {
                self.reset_lookup();
                self.mode = Mode::Folder(index);
                self.rebuild(Some(Id(1)));
            }
            Act::MoveFolder(index, delta) => {
                if let Some(to) = index.checked_add_signed(delta) {
                    control::update_draft(|draft| {
                        if let Some(folders) = folder_array_mut(draft) {
                            if to < folders.len() && index < folders.len() {
                                let item = folders.remove(index);
                                folders.insert(to, item);
                            }
                        }
                    });
                }
                self.rebuild(self.form.selected_id().cloned());
            }
            Act::DeleteFolder(index) => {
                control::update_draft(|draft| {
                    if let Some(folders) = folder_array_mut(draft) {
                        if index < folders.len() {
                            folders.remove(index);
                        }
                    }
                });
                self.mode = Mode::Collection;
                self.rebuild(Some(Id(1)));
            }
            Act::OpenSource(index) => {
                if let Mode::Folder(folder) = self.mode {
                    self.reset_lookup();
                    self.mode = Mode::Source(folder, index);
                    self.search.clear();
                    self.error = None;
                    self.rebuild(Some(Id(1)));
                }
            }
            Act::MoveSource(index, delta) => {
                if let Mode::Folder(folder) = self.mode {
                    if let Some(to) = index.checked_add_signed(delta) {
                        control::update_draft(|draft| {
                            if let Some(sources) = source_array_mut(draft, folder) {
                                if to < sources.len() && index < sources.len() {
                                    let item = sources.remove(index);
                                    sources.insert(to, item);
                                }
                            }
                        });
                    }
                }
                self.rebuild(self.form.selected_id().cloned());
            }
            Act::DeleteSource(index) => {
                if let Mode::Folder(folder) = self.mode {
                    control::update_draft(|draft| {
                        if let Some(sources) = source_array_mut(draft, folder) {
                            if index < sources.len() {
                                sources.remove(index);
                            }
                        }
                    });
                }
                self.rebuild(self.form.selected_id().cloned());
            }
            Act::OpenAddonPicker(folder, target) => {
                self.open_picker(Mode::AddonPicker(folder, target));
            }
            Act::OpenTmdbPicker(folder, target) => {
                if let Some(source) = target {
                    if let Some(draft) = control::draft() {
                        if let Some(value) = draft
                            .get("folders")
                            .and_then(Value::as_array)
                            .and_then(|a| a.get(folder))
                            .and_then(|f| f.get("sources"))
                            .and_then(Value::as_array)
                            .and_then(|a| a.get(source))
                        {
                            let source_type = get_str(value, "tmdbSourceType");
                            self.tmdb_type_idx = TMDB_TYPES
                                .iter()
                                .position(|t| t.eq_ignore_ascii_case(source_type))
                                .unwrap_or(0);
                            self.tmdb_media_tv = get_str(value, "mediaType").eq_ignore_ascii_case("TV");
                            self.tmdb_sort_idx = SORTS_TMDB
                                .iter()
                                .position(|t| *t == get_str(value, "sortBy"))
                                .unwrap_or(0);
                        }
                    }
                }
                self.open_picker(Mode::TmdbPicker(folder, target));
            }
            Act::OpenTraktPicker(folder, target) => {
                if let Some(source) = target {
                    if let Some(draft) = control::draft() {
                        if let Some(value) = draft
                            .get("folders")
                            .and_then(Value::as_array)
                            .and_then(|a| a.get(folder))
                            .and_then(|f| f.get("sources"))
                            .and_then(Value::as_array)
                            .and_then(|a| a.get(source))
                        {
                            self.trakt_media_tv = get_str(value, "mediaType").eq_ignore_ascii_case("TV");
                            self.trakt_sort_idx = SORTS_TRAKT
                                .iter()
                                .position(|t| *t == get_str(value, "sortBy"))
                                .unwrap_or(0);
                            self.trakt_sort_how_desc = get_str(value, "sortHow").eq_ignore_ascii_case("desc");
                        }
                    }
                }
                self.open_picker(Mode::TraktPicker(folder, target));
            }
            Act::Edit(target) => self.start_edit(target, fx),
            Act::Toggle(key) => match self.mode {
                Mode::Collection => {
                    let default = key != "pinToTop";
                    control::update_draft(|draft| toggle_bool(draft, key, default));
                }
                Mode::Folder(folder) => {
                    let default = key != "hideTitle";
                    control::update_draft(|draft| {
                        if let Some(value) = folder_array_mut(draft).and_then(|a| a.get_mut(folder)) {
                            toggle_bool(value, key, default);
                        }
                    });
                }
                _ => {}
            },
            Act::Cycle(key) => match self.mode {
                Mode::Collection => {
                    if key == "viewMode" {
                        control::update_draft(|draft| {
                            let next = cycle_str(&["TABBED_GRID", "ROWS", "FOLLOW_LAYOUT"], get_str(draft, "viewMode"));
                            if let Some(object) = draft.as_object_mut() {
                                object.insert("viewMode".into(), json!(next));
                            }
                        });
                    }
                }
                Mode::Folder(folder) => {
                    if key == "tileShape" {
                        control::update_draft(|draft| {
                            if let Some(value) = folder_array_mut(draft).and_then(|a| a.get_mut(folder)) {
                                let next = cycle_str(&["SQUARE", "POSTER", "LANDSCAPE"], get_str(value, "tileShape"));
                                if let Some(object) = value.as_object_mut() {
                                    object.insert("tileShape".into(), json!(next));
                                }
                            }
                        });
                    }
                }
                Mode::Source(folder, source) => {
                    control::update_draft(|draft| {
                        let Some(value) = source_array_mut(draft, folder).and_then(|a| a.get_mut(source)) else {
                            return;
                        };
                        match key {
                            "tmdbSourceType" => {
                                let next = cycle_str(&TMDB_TYPES, get_str(value, "tmdbSourceType"));
                                if let Some(object) = value.as_object_mut() {
                                    object.insert("tmdbSourceType".into(), json!(next));
                                }
                            }
                            "mediaType" => {
                                let next = if get_str(value, "mediaType").eq_ignore_ascii_case("TV") { "MOVIE" } else { "TV" };
                                if let Some(object) = value.as_object_mut() {
                                    object.insert("mediaType".into(), json!(next));
                                }
                            }
                            "sortBy" => {
                                let pool: &[&str] = if get_str(value, "provider").eq_ignore_ascii_case("trakt") {
                                    &SORTS_TRAKT
                                } else {
                                    &SORTS_TMDB
                                };
                                let current = get_str(value, "sortBy");
                                let effective = if current.trim().is_empty() {
                                    if get_str(value, "provider").eq_ignore_ascii_case("trakt") {
                                        "rank"
                                    } else if matches!(get_str(value, "tmdbSourceType").to_ascii_uppercase().as_str(), "LIST" | "COLLECTION") {
                                        "original"
                                    } else {
                                        "popularity.desc"
                                    }
                                } else {
                                    current
                                };
                                let next = cycle_str(pool, effective);
                                if let Some(object) = value.as_object_mut() {
                                    object.insert("sortBy".into(), json!(next));
                                }
                            }
                            "sortHow" => {
                                let current = get_str(value, "sortHow");
                                let next = if current.trim().is_empty() || current.eq_ignore_ascii_case("asc") {
                                    "desc"
                                } else {
                                    "asc"
                                };
                                if let Some(object) = value.as_object_mut() {
                                    object.insert("sortHow".into(), json!(next));
                                }
                            }
                            "genre" => {
                                let genres = self.matching_catalog_genres(value);
                                if !genres.is_empty() {
                                    let current = get_str(value, "genre").trim().to_string();
                                    let mut choices: Vec<Option<String>> = vec![None];
                                    choices.extend(genres.into_iter().map(Some));
                                    let pos = choices.iter().position(|choice| {
                                        choice.as_deref().unwrap_or("").eq_ignore_ascii_case(&current)
                                    });
                                    let next = choices
                                        .get(pos.map(|p| (p + 1) % choices.len()).unwrap_or(1))
                                        .cloned()
                                        .flatten();
                                    if let Some(object) = value.as_object_mut() {
                                        object.insert("genre".into(), json!(next));
                                    }
                                }
                            }
                            _ => {}
                        }
                    });
                }
                Mode::TmdbPicker(..) => match key {
                    "tmdbSourceType" => self.tmdb_type_idx = (self.tmdb_type_idx + 1) % TMDB_TYPES.len(),
                    "mediaType" => self.tmdb_media_tv = !self.tmdb_media_tv,
                    "sortBy" => self.tmdb_sort_idx = (self.tmdb_sort_idx + 1) % SORTS_TMDB.len(),
                    _ => {}
                },
                Mode::TraktPicker(..) => match key {
                    "mediaType" => self.trakt_media_tv = !self.trakt_media_tv,
                    "sortBy" => self.trakt_sort_idx = (self.trakt_sort_idx + 1) % SORTS_TRAKT.len(),
                    "sortHow" => self.trakt_sort_how_desc = !self.trakt_sort_how_desc,
                    _ => {}
                },
                _ => {}
            },
            Act::PickAddon(index) => {
                let Some(catalog) = control::snapshot().catalogs.get(index).cloned() else { return };
                let source_value = json!({
                    "provider": "addon",
                    "addonId": catalog.addon_id,
                    "addonBaseUrl": catalog.addon_base_url,
                    "addonName": catalog.addon_name,
                    "type": catalog.type_,
                    "catalogId": catalog.catalog_id,
                    "catalogName": catalog.catalog_name,
                    "title": catalog.catalog_name,
                    "genre": null,
                });
                let (folder, target) = match self.mode {
                    Mode::AddonPicker(folder, target) => (folder, target),
                    _ => return,
                };
                let source = self.push_folder_source(folder, source_value, target);
                self.mode = Mode::Source(folder, source);
                self.rebuild(Some(Id(1)));
            }
            Act::PickLookup(index) => {
                let (_, lookup) = control::lookup_state();
                let Some(row) = lookup.rows.get(index).cloned() else { return };
                match self.mode {
                    Mode::TmdbPicker(folder, target) => {
                        let filter_field = self.picker_filter_field;
                        let mut source_value = if let Some(slot) = target {
                            control::draft()
                                .and_then(|draft| {
                                    draft
                                        .get("folders")?
                                        .get(folder)?
                                        .get("sources")?
                                        .get(slot)
                                        .cloned()
                                })
                                .unwrap_or_else(|| blank_tmdb_source(self.tmdb_source_type(), self.tmdb_media(), self.tmdb_sort()))
                        } else {
                            blank_tmdb_source(self.tmdb_source_type(), self.tmdb_media(), self.tmdb_sort())
                        };
                        let source_type = get_str(&source_value, "tmdbSourceType").to_string();
                        if let Some(field) = filter_field {
                            if source_type.eq_ignore_ascii_case("DISCOVER") || source_type.is_empty() {
                                if let Some(object) = source_value.as_object_mut() {
                                    object.insert("tmdbSourceType".into(), json!("DISCOVER"));
                                }
                            }
                            let existing = get_text(&source_value, field);
                            let joined = if existing.trim().is_empty() {
                                row.id.clone()
                            } else {
                                format!("{},{}", existing.trim(), row.id)
                            };
                            set_path(&mut source_value, field, json!(joined));
                            if get_str(&source_value, "title").trim().is_empty() {
                                set_path(&mut source_value, "title", json!(row.title));
                            }
                        } else {
                            if let Some(id) = parse_tmdb_input(&row.id) {
                                set_path(&mut source_value, "tmdbId", json!(id));
                            }
                            set_path(&mut source_value, "title", json!(row.title));
                        }
                        let source = self.push_folder_source(folder, source_value, target);
                        self.mode = Mode::Source(folder, source);
                        self.rebuild(Some(Id(1)));
                    }
                    Mode::TraktPicker(folder, target) => {
                        let mut source_value = if let Some(slot) = target {
                            control::draft()
                                .and_then(|draft| {
                                    draft
                                        .get("folders")?
                                        .get(folder)?
                                        .get("sources")?
                                        .get(slot)
                                        .cloned()
                                })
                                .unwrap_or_else(|| blank_trakt_source(self.trakt_media(), self.trakt_sort(), self.trakt_sort_how()))
                        } else {
                            blank_trakt_source(self.trakt_media(), self.trakt_sort(), self.trakt_sort_how())
                        };
                        if let Some(id) = parse_trakt_input(&row.id) {
                            set_path(&mut source_value, "traktListId", json!(id));
                        }
                        set_path(&mut source_value, "title", json!(row.title));
                        let source = self.push_folder_source(folder, source_value, target);
                        self.mode = Mode::Source(folder, source);
                        self.rebuild(Some(Id(1)));
                    }
                    Mode::Source(folder, source) => {
                        if let Some(field) = self.picker_filter_field {
                            if let Some(id) = parse_tmdb_input(&row.id) {
                                control::update_draft(|draft| {
                                    if let Some(value) = source_array_mut(draft, folder).and_then(|a| a.get_mut(source)) {
                                        let existing = get_text(value, field);
                                        let joined = if existing.trim().is_empty() {
                                            id.to_string()
                                        } else {
                                            format!("{},{}", existing.trim(), id)
                                        };
                                        set_path(value, field, json!(joined));
                                        if get_str(value, "title").trim().is_empty() {
                                            set_path(value, "title", json!(row.title));
                                        }
                                    }
                                });
                            }
                        } else {
                            control::update_draft(|draft| {
                                if let Some(value) = source_array_mut(draft, folder).and_then(|a| a.get_mut(source)) {
                                    let provider = get_str(value, "provider").to_ascii_lowercase();
                                    if provider == "trakt" {
                                        if let Some(id) = parse_trakt_input(&row.id) {
                                            set_path(value, "traktListId", json!(id));
                                        }
                                    } else if let Some(id) = parse_tmdb_input(&row.id) {
                                        set_path(value, "tmdbId", json!(id));
                                    }
                                    set_path(value, "title", json!(row.title));
                                }
                            });
                        }
                        self.mode = Mode::Source(folder, source);
                        self.rebuild(Some(Id(1)));
                    }
                    _ => {}
                }
            }
            Act::AddEmptySource => match self.mode {
                Mode::TmdbPicker(folder, target) => {
                    let source_value = blank_tmdb_source(self.tmdb_source_type(), self.tmdb_media(), self.tmdb_sort());
                    let source = self.push_folder_source(folder, source_value, target);
                    self.mode = Mode::Source(folder, source);
                    self.rebuild(Some(Id(1)));
                }
                Mode::TraktPicker(folder, target) => {
                    let source_value = blank_trakt_source(self.trakt_media(), self.trakt_sort(), self.trakt_sort_how());
                    let source = self.push_folder_source(folder, source_value, target);
                    self.mode = Mode::Source(folder, source);
                    self.rebuild(Some(Id(1)));
                }
                _ => {}
            },
            Act::SearchTmdb => self.start_tmdb_lookup(None),
            Act::SearchTmdbFilter(field) => self.start_tmdb_lookup(Some(field)),
            Act::TraktLookup(mode) => self.start_trakt_lookup(mode),
            Act::ImportCommit => {
                let text = self.json.text().to_string();
                if let Some(seq) = control::import_json(text) {
                    self.pending_write = Some(seq);
                    self.error = None;
                } else {
                    self.error = Some(msg::nuvio_collections_import_failed().to_string());
                }
                self.rebuild(self.form.selected_id().cloned());
            }
            Act::Done => {
                self.reset_lookup();
                self.error = None;
                self.mode = Mode::Manager;
                self.rebuild(Some(Id(1)));
            }
        }
    }

    fn edit(&mut self, edit: TextEdit, fx: &mut Effects<'_, InnerHost>) {
        if self.editing {
            self.text.edit(&edit);
            self.apply_text_buffer();
            self.rebuild(Some(Id(1)));
            fx.invalidate(Provenance::Input);
        }
    }

    fn typing(
        &mut self,
        kind: &InputKind<u32>,
        cx: &Cx<'_, InnerHost>,
        fx: &mut Effects<'_, InnerHost>,
    ) -> Handled {
        match kind {
            InputKind::SystemKeyboard(up) => {
                if !up && self.editing {
                    self.keyboard(false, fx);
                    self.edit_target = None;
                    self.rebuild(self.form.selected_id().cloned());
                }
                Handled::Yes
            }
            InputKind::Text(edit) if self.editing || matches!(cx.owner, InputOwner::System(_)) => {
                self.edit(edit.clone(), fx);
                Handled::Yes
            }
            InputKind::Key { key, sym, edge, .. } if self.editing => {
                if *edge == Edge::Up {
                    return Handled::Yes;
                }
                let edit = match (*key, *sym) {
                    (Key::Left, _) => Some(TextEdit::Left),
                    (Key::Right, _) => Some(TextEdit::Right),
                    (_, plx_ui::consts::SDLK_BACKSPACE) => Some(TextEdit::Backspace),
                    (_, plx_ui::consts::SDLK_CLEAR) => Some(TextEdit::Clear),
                    _ => None,
                };
                match (edit, *key) {
                    (Some(edit), _) => self.edit(edit, fx),
                    (None, Key::Back) => {
                        self.keyboard(false, fx);
                        self.edit_target = None;
                        self.rebuild(self.form.selected_id().cloned());
                    }
                    (None, Key::Ok) => {
                        self.keyboard(false, fx);
                        self.edit_target = None;
                        self.rebuild(self.form.selected_id().cloned());
                    }
                    _ => {}
                }
                Handled::Yes
            }
            _ => Handled::No,
        }
    }

    fn header(&self) -> (&'static str, &'static str) {
        match self.mode {
            Mode::Manager => (msg::nuvio_collections_title(), msg::nuvio_collections_detail()),
            Mode::Collection => (msg::nuvio_collections_editor_title(), msg::nuvio_collections_editor_detail()),
            Mode::Folder(_) => (msg::nuvio_collections_folder_editor_title(), msg::nuvio_collections_folder_editor_detail()),
            Mode::Source(..) => (msg::nuvio_collections_source_editor_title(), msg::nuvio_collections_source_editor_detail()),
            Mode::AddonPicker(..) => (msg::nuvio_collections_addon_picker_title(), msg::nuvio_collections_picker_detail()),
            Mode::TmdbPicker(..) => (msg::nuvio_collections_tmdb_picker_title(), msg::nuvio_collections_picker_detail()),
            Mode::TraktPicker(..) => (msg::nuvio_collections_trakt_picker_title(), msg::nuvio_collections_picker_detail()),
            Mode::Import => (msg::nuvio_collections_import_title(), msg::nuvio_collections_import_help()),
            Mode::Export => (msg::nuvio_collections_export_title(), msg::nuvio_collections_export_help()),
        }
    }

    fn view(&self) -> TableScreen<'_> {
        let (title, detail) = self.header();
        TableScreen::new(
            Header::new(
                RouteLayout::screen(),
                Some(msg::settings_title()),
                title,
                detail,
            ),
            &self.form.table,
            GroupId(0),
            self.entry,
        )
        .keyed(&self.form)
    }
}

impl LogicalState for Page {
    fn write(&self, w: &mut Canon) {
        w.u32(self.sel.0);
        let mode = match self.mode {
            Mode::Manager => 0u8,
            Mode::Collection => 1,
            Mode::Folder(_) => 2,
            Mode::Source(..) => 3,
            Mode::AddonPicker(..) => 4,
            Mode::TmdbPicker(..) => 5,
            Mode::TraktPicker(..) => 6,
            Mode::Import => 7,
            Mode::Export => 8,
        };
        w.u8(mode);
        match self.mode {
            Mode::Folder(folder) => { w.u32(folder as u32); }
            Mode::Source(folder, source) => { w.u32(folder as u32); w.u32(source as u32); }
            Mode::AddonPicker(folder, target)
            | Mode::TmdbPicker(folder, target)
            | Mode::TraktPicker(folder, target) => {
                w.u32(folder as u32);
                w.u32(target.map(|t| t as u32 + 1).unwrap_or(0));
            }
            _ => {}
        }
        w.bool(self.editing);
        w.str(self.text.text());
        w.str(&self.search);
        w.str(self.json.text());
        w.bool(self.error.is_some());
        w.u32(self.delete_armed.map(|i| i as u32 + 1).unwrap_or(0));
        w.u32(self.tmdb_type_idx as u32);
        w.bool(self.tmdb_media_tv);
        w.u32(self.tmdb_sort_idx as u32);
        w.bool(self.trakt_media_tv);
        w.u32(self.trakt_sort_idx as u32);
        w.bool(self.trakt_sort_how_desc);
        w.str(self.picker_filter_field.unwrap_or(""));
    }
    fn probe(&self, out: &mut String) {
        out.push_str(&format!(
            "nuvio_collections mode={:?} sel={} editing={} search={:?}",
            self.mode, self.sel.0, self.editing, self.search
        ));
    }
}

impl Machine<InnerHost> for Page {
    type Ev = ScreenEvent<InnerHost>;

    fn step(
        &mut self,
        ev: &Self::Ev,
        cx: &Cx<'_, InnerHost>,
        fx: &mut Effects<'_, InnerHost>,
    ) -> Handled {
        match ev {
            ScreenEvent::Mount => {
                fx.push(Fx::Deliver(
                    MachineId::Instance(InstanceId(0)),
                    Delivery::Screen(ScreenEvent::Enter(Enter::Fresh {
                        focus: FocusTarget::Elem(FocusKey {
                            entry: self.entry,
                            elem: self.sel.0,
                        }),
                    })),
                ));
                Handled::Yes
            }
            ScreenEvent::Tick(t) => {
                if let Some(seq) = self.pending_write {
                    if let Some(outcome) = control::take_write_outcome_for(seq) {
                        self.pending_write = None;
                        self.last_write_seq = Some(seq);
                        match outcome.error {
                            Some(error) => {
                                self.error = Some(error);
                                let keep = self.form.selected_id().cloned();
                                self.rebuild(keep);
                            }
                            None => {
                                self.error = None;
                                match outcome.kind {
                                    control::WriteKind::Save => {
                                        control::discard_draft();
                                        self.mode = Mode::Manager;
                                        self.rebuild(Some(Id(1)));
                                    }
                                    control::WriteKind::Import => {
                                        self.json = empty_buffer();
                                        self.mode = Mode::Manager;
                                        self.rebuild(Some(Id(1)));
                                    }
                                    _ => {
                                        let keep = self.form.selected_id().cloned();
                                        self.rebuild(keep);
                                    }
                                }
                            }
                        }
                        fx.invalidate(Provenance::Input);
                    }
                }
                if matches!(self.mode, Mode::Manager) {
                    if let Some(outcome) = control::write_outcome() {
                        if self.last_write_seq != Some(outcome.seq) {
                            self.last_write_seq = Some(outcome.seq);
                            match outcome.error {
                                Some(error) => self.error = Some(error),
                                None => self.error = None,
                            }
                            let keep = self.form.selected_id().cloned();
                            self.rebuild(keep);
                            fx.invalidate(Provenance::Input);
                        }
                    }
                }
                let gen = control::generation();
                if gen != self.last_gen {
                    self.last_gen = gen;
                    if matches!(self.mode, Mode::Manager) {
                        let keep = self.form.selected_id().cloned();
                        self.rebuild(keep);
                    }
                    fx.invalidate(Provenance::Landing(MachineId::Session));
                }
                let lookup_gen = control::lookup_generation();
                if lookup_gen != self.last_lookup_gen {
                    self.last_lookup_gen = lookup_gen;
                    if matches!(
                        self.mode,
                        Mode::TmdbPicker(..) | Mode::TraktPicker(..) | Mode::Source(..)
                    ) {
                        let keep = self.form.selected_id().cloned();
                        self.rebuild(keep);
                    }
                    fx.invalidate(Provenance::Input);
                }
                self.form.table.update(t.dt(), RouteLayout::screen().sectioned_table().h);
                Handled::Yes
            }
            ScreenEvent::FocusMoved { to, .. } => {
                form_focus(&mut self.form, to.elem);
                if let Some(key) = self.form.key_at(self.form.table.sel.max(0) as usize) {
                    self.sel = key;
                }
                Handled::Yes
            }
            ScreenEvent::Activate(key) => {
                if self.editing {
                    return Handled::Yes;
                }
                if let Some(act) = form_activate(&self.form, *key, fx) {
                    self.activate(act, fx);
                    fx.invalidate(Provenance::Input);
                }
                Handled::Yes
            }
            ScreenEvent::Input(ev) => {
                if self.editing {
                    return self.typing(&ev.kind, cx, fx);
                }
                match &ev.kind {
                    InputKind::Key { key: Key::Back, edge: Edge::Down, .. } => {
                        match self.mode {
                            Mode::Manager => Handled::No,
                            _ => {
                                self.back();
                                fx.invalidate(Provenance::Input);
                                Handled::Yes
                            }
                        }
                    }
                    InputKind::Key { key: Key::Right, at_edge: true, .. } => {
                        if let Some(key) = cx
                            .focus
                            .current
                            .and_then(|k| form_right_target(&self.form, k.elem))
                        {
                            if let Some(act) = form_activate(&self.form, key, fx) {
                                self.activate(act, fx);
                                fx.invalidate(Provenance::Input);
                            }
                        }
                        Handled::Yes
                    }
                    _ => Handled::No,
                }
            }
            _ => Handled::No,
        }
    }
}

plx_ui::focusable_via_view!(Page, InnerHost, view);

impl Screen<InnerHost> for Page {
    fn name(&self) -> &'static str {
        word::NUVIO_COLLECTIONS
    }
    fn state(&self) -> &dyn LogicalState {
        self
    }
    fn crumb(&self, _cx: &Cx<'_, InnerHost>) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(msg::settings_title()))
    }
    fn prepare(&mut self, _b: &mut Budget, _cx: &Cx<'_, InnerHost>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, InnerHost>) {
        plx_ui::screen::Part::<InnerHost>::draw(&mut self.view(), f, Rect::FULL);
    }
    fn render(&self) -> RenderStrategy {
        RenderStrategy::Page
    }
    fn focus_source(&self) -> FocusSource {
        FocusSource::Engine
    }
    fn hit_source(&self) -> HitSource {
        HitSource::Engine
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_helpers_cycle_and_parse_editor_inputs() {
        assert_eq!(cycle_str(&["A", "B"], "a"), "B");
        assert_eq!(cycle_str(&["A", "B"], "B"), "A");
        assert_eq!(parse_tmdb_input("https://www.themoviedb.org/list/123?language=en"), Some(123));
        assert_eq!(parse_tmdb_input("tmdb:603"), None);
        assert_eq!(parse_tmdb_input("?id=44"), Some(44));
        assert_eq!(parse_trakt_input("https://trakt.tv/users/me/lists/weekend"), Some(0).filter(|_| false));
        assert_eq!(parse_trakt_input("https://trakt.tv/lists/77"), Some(77));
        assert_eq!(parse_trakt_input("88"), Some(88));
    }

    #[test]
    fn draft_mutations_keep_unknown_fields_and_build_valid_values() {
        let mut value = json!({
            "id": "c1", "title": "C", "future": {"keep": true},
            "folders": [blank_folder("f1".into(), "F".into())]
        });
        set_path(&mut value, "filters.withGenres", json!("18"));
        assert_eq!(value["filters"]["withGenres"], json!("18"));
        toggle_bool(&mut value, "pinToTop", false);
        assert_eq!(value["pinToTop"], json!(true));
        assert_eq!(value["future"]["keep"], json!(true));
        let folder = folder_array_mut(&mut value).unwrap().get_mut(0).unwrap();
        assert_eq!(folder["sources"], json!([]));
        let source_count = source_array_mut(&mut value, 0).unwrap().len();
        assert_eq!(source_count, 0);
    }

    #[test]
    fn collection_form_declares_expected_rows_without_touching_globals() {
        let mut build = FormBuild::new();
        let mut section = build.section("Test");
        section = build.item(
            section,
            RowKind::Button,
            Act::Save,
            Row::new(msg::nuvio_collections_save()),
        );
        build.push(section);
        let form = build.finish();
        assert_eq!(form.slots().len(), 1);
    }

    use plx_os::i18n::{language_on_this_thread_for_test, SHIPPED};

    fn fx() -> (Vec<plx_machine::machine::Stamped<InnerHost>>, plx_machine::present::Present) {
        (Vec::new(), plx_machine::present::Present::new())
    }

    fn catalog() -> control::CatalogChoice {
        control::CatalogChoice {
            addon_id: "aio-metadata".into(),
            addon_name: "AIOMetadata".into(),
            addon_base_url: "https://aio.example/manifest.json".into(),
            type_: "movie".into(),
            catalog_id: "tmdb.top".into(),
            catalog_name: "Top".into(),
            genres: vec!["Action".into(), "Drama".into()],
        }
    }

    fn fixture_collection() -> Value {
        json!({
            "id": "c1",
            "title": "Weekend",
            "viewMode": "TABBED_GRID",
            "showAllTab": true,
            "pinToTop": false,
            "focusGlowEnabled": true,
            "backdropImageUrl": null,
            "folders": [{
                "id": "f1",
                "title": "Folder",
                "tileShape": "SQUARE",
                "hideTitle": false,
                "coverImageUrl": null,
                "heroBackdropUrl": null,
                "titleLogoUrl": null,
                "coverEmoji": null,
                "focusGifUrl": null,
                "focusGifEnabled": true,
                "heroVideoUrl": null,
                "sources": [
                    {"provider": "addon", "addonId": "aio-metadata", "type": "movie", "catalogId": "tmdb.top", "title": "Top"},
                    {"provider": "tmdb", "tmdbSourceType": "DISCOVER", "title": "Discover", "mediaType": "MOVIE", "sortBy": "popularity.desc", "filters": {}},
                    {"provider": "trakt", "traktListId": 77, "title": "List 77", "mediaType": "MOVIE", "sortBy": "rank", "sortHow": "asc"}
                ]
            }]
        })
    }

    fn fixture_snapshot(collections: Vec<Value>) -> control::CollectionsSnapshot {
        control::CollectionsSnapshot {
            profile: 1,
            revision: 2,
            pending_push: false,
            pulled_at: None,
            collections,
            catalogs: vec![catalog()],
        }
    }

    fn restore(saved: control::CollectionsSnapshot) {
        control::publish_for_test(saved);
        control::discard_draft();
        control::clear_lookup();
    }

    fn form_actions(page: &Page) -> Vec<Act> {
        (0..page.form.table.n_rows() as usize)
            .filter_map(|index| match page.form.activate(index) {
                Some(plx_ui::form::Activation::Action(action)) => Some(action),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn manager_and_editor_forms_fit_every_shipped_language() {
        let _serial = plx_base::testlock::serial();
        let saved = control::snapshot();
        control::publish_for_test(fixture_snapshot(vec![fixture_collection()]));
        let mut out = Vec::new();
        for language in SHIPPED {
            let _guard = language_on_this_thread_for_test(language);
            let width = RouteLayout::screen().sectioned_table().w;
            let tag = language.tag();
            let mut page = Page::new(EntryId(1));
            out.extend(page.form.table.app_fit_failures(width, tag));
            page.mode = Mode::Collection;
            control::set_draft(fixture_collection());
            page.rebuild(None);
            out.extend(page.form.table.app_fit_failures(width, tag));
            for (mode, target) in [
                (Mode::Folder(0), 0usize),
                (Mode::Source(0, 0), 0usize),
                (Mode::Source(0, 1), 0usize),
                (Mode::Source(0, 2), 0usize),
            ] {
                page.mode = mode;
                control::set_draft(fixture_collection());
                page.rebuild(None);
                out.extend(page.form.table.app_fit_failures(width, tag));
                let _ = target;
            }
            page.mode = Mode::AddonPicker(0, None);
            page.rebuild(None);
            out.extend(page.form.table.app_fit_failures(width, tag));
            page.mode = Mode::TmdbPicker(0, None);
            page.rebuild(None);
            out.extend(page.form.table.app_fit_failures(width, tag));
            page.mode = Mode::TraktPicker(0, None);
            page.rebuild(None);
            out.extend(page.form.table.app_fit_failures(width, tag));
            page.mode = Mode::Import;
            page.rebuild(None);
            out.extend(page.form.table.app_fit_failures(width, tag));
            page.mode = Mode::Export;
            page.rebuild(None);
            out.extend(page.form.table.app_fit_failures(width, tag));
        }
        control::discard_draft();
        restore(saved);
        plx_ui::table::assert_no_fit_failures(&out);
    }

    #[test]
    fn opening_new_and_editing_keep_drafts_isolated_and_discard_on_back() {
        let _serial = plx_base::testlock::serial();
        let saved = control::snapshot();
        let mut snapshot = fixture_snapshot(vec![fixture_collection()]);
        snapshot.pending_push = true;
        control::publish_for_test(snapshot.clone());
        control::discard_draft();
        let mut page = Page::new(EntryId(1));
        assert_eq!(page.mode, Mode::Manager);
        assert!(form_actions(&page).contains(&Act::OpenNew));

        {
            let (mut out_open, mut present_open) = fx();
            let mut fx_open = Effects::new(&mut out_open, MachineId::Instance(InstanceId(0)), &mut present_open);
            page.activate(Act::OpenNew, &mut fx_open);
        }
        assert!(matches!(page.mode, Mode::Collection));
        let draft = control::draft().expect("new draft");
        assert_eq!(draft["id"].as_str().unwrap(), "collection-2");
        assert_eq!(draft["title"], "");

        {
            let (mut out_key, mut present_key) = fx();
            let mut fx_key = Effects::new(&mut out_key, MachineId::Instance(InstanceId(0)), &mut present_key);
            page.activate(Act::Edit(EditTarget::Collection("title")), &mut fx_key);
            assert!(page.editing);
            assert!(out_key.iter().any(|s| matches!(s.fx, Fx::Deliver(_, Delivery::Keyboard { up: true }))));
        }
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        page.edit(TextEdit::Commit("My List".into()), &mut fx);
        assert_eq!(control::draft().unwrap()["title"], "My List");
        page.keyboard(false, &mut fx);
        assert!(!page.editing);

        // Without a registered control the save is refused and the editor keeps the draft.
        page.activate(Act::Save, &mut fx);
        assert!(matches!(page.mode, Mode::Collection));
        assert!(page.error.is_some());
        assert_eq!(control::draft().unwrap()["title"], "My List");

        // A pull landing while the draft is open updates the manager snapshot, not the draft.
        control::publish_for_test(fixture_snapshot(vec![fixture_collection()]));
        assert_eq!(control::draft().unwrap()["title"], "My List");
        assert_eq!(page.mode, Mode::Collection);

        page.back();
        assert!(matches!(page.mode, Mode::Manager));
        assert!(!control::has_draft(), "BACK discards the draft");

        page.activate(Act::OpenEdit(0), &mut fx);
        assert_eq!(control::draft_index(), Some(0));
        assert_eq!(control::draft().unwrap()["title"], "Weekend");
        page.back();
        assert!(!control::has_draft());
        restore(saved);
    }

    #[test]
    fn folder_source_pickers_and_cycles_edit_the_draft_model() {
        let _serial = plx_base::testlock::serial();
        let saved = control::snapshot();
        control::publish_for_test(fixture_snapshot(vec![fixture_collection()]));
        let mut page = Page::new(EntryId(1));
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        page.activate(Act::OpenEdit(0), &mut fx);

        page.activate(Act::AddFolder, &mut fx);
        assert!(matches!(page.mode, Mode::Folder(1)));
        let folder = control::draft().unwrap()["folders"][1].clone();
        assert_eq!(folder["id"], "folder-2");
        assert_eq!(folder["tileShape"], "SQUARE");
        page.activate(Act::Toggle("hideTitle"), &mut fx);
        assert_eq!(control::draft().unwrap()["folders"][1]["hideTitle"], true);
        page.activate(Act::Toggle("hideTitle"), &mut fx);
        assert_eq!(control::draft().unwrap()["folders"][1]["hideTitle"], false);
        page.activate(Act::Cycle("tileShape"), &mut fx);
        assert_eq!(control::draft().unwrap()["folders"][1]["tileShape"], "POSTER");
        page.activate(Act::Edit(EditTarget::Folder("title")), &mut fx);
        page.edit(TextEdit::Clear, &mut fx);
        page.edit(TextEdit::Commit("New Folder".into()), &mut fx);
        assert_eq!(control::draft().unwrap()["folders"][1]["title"], "New Folder");
        page.keyboard(false, &mut fx);

        // Addon picker writes addonId/type/catalogId/names from the installed catalog inventory.
        page.mode = Mode::Folder(1);
        page.activate(Act::OpenAddonPicker(1, None), &mut fx);
        assert!(matches!(page.mode, Mode::AddonPicker(1, None)));
        page.activate(Act::PickAddon(0), &mut fx);
        assert!(matches!(page.mode, Mode::Source(1, 0)));
        let addon = control::draft().unwrap()["folders"][1]["sources"][0].clone();
        assert_eq!(addon["provider"], "addon");
        assert_eq!(addon["addonId"], "aio-metadata");
        assert_eq!(addon["addonBaseUrl"], "https://aio.example/manifest.json");
        assert_eq!(addon["type"], "movie");
        assert_eq!(addon["catalogId"], "tmdb.top");
        assert_eq!(addon["title"], "Top");

        // The addon genre row cycles through the catalog's declared genres.
        page.activate(Act::Cycle("genre"), &mut fx);
        assert_eq!(control::draft().unwrap()["folders"][1]["sources"][0]["genre"], "Action");
        page.activate(Act::Cycle("genre"), &mut fx);
        assert_eq!(control::draft().unwrap()["folders"][1]["sources"][0]["genre"], "Drama");

        // TMDB picker result fills tmdbId/title on a new source.
        page.mode = Mode::Folder(1);
        page.activate(Act::OpenTmdbPicker(1, None), &mut fx);
        control::publish_lookup_for_test(control::LookupView {
            kind: "tmdb:search:collection".into(),
            query: "matrix".into(),
            loading: false,
            rows: vec![control::LookupRow {
                id: "10".into(),
                title: "Matrix Collection".into(),
                subtitle: "TMDB collection".into(),
                image_url: String::new(),
            }],
            error: None,
        });
        page.last_lookup_gen = control::lookup_generation().wrapping_sub(1);
        page.activate(Act::PickLookup(0), &mut fx);
        assert!(matches!(page.mode, Mode::Source(1, 1)));
        let tmdb = control::draft().unwrap()["folders"][1]["sources"][1].clone();
        assert_eq!(tmdb["provider"], "tmdb");
        assert_eq!(tmdb["tmdbId"], 10);
        assert_eq!(tmdb["title"], "Matrix Collection");
        assert_eq!(tmdb["mediaType"], "MOVIE");
        page.activate(Act::Cycle("mediaType"), &mut fx);
        assert_eq!(control::draft().unwrap()["folders"][1]["sources"][1]["mediaType"], "TV");
        let filters = control::draft().unwrap()["folders"][1]["sources"][1]["filters"].clone();
        assert_eq!(filters["withGenres"], Value::Null);

        // Trakt picker result fills traktListId/title/media/sort fields.
        page.mode = Mode::Folder(1);
        page.activate(Act::OpenTraktPicker(1, None), &mut fx);
        page.trakt_media_tv = true;
        page.trakt_sort_idx = 1;
        page.trakt_sort_how_desc = true;
        control::publish_lookup_for_test(control::LookupView {
            kind: "trakt:trending".into(),
            query: String::new(),
            loading: false,
            rows: vec![control::LookupRow {
                id: "88".into(),
                title: "Weekend".into(),
                subtitle: "Trakt public list".into(),
                image_url: String::new(),
            }],
            error: None,
        });
        page.last_lookup_gen = control::lookup_generation().wrapping_sub(1);
        page.activate(Act::PickLookup(0), &mut fx);
        assert!(matches!(page.mode, Mode::Source(1, 2)));
        let trakt = control::draft().unwrap()["folders"][1]["sources"][2].clone();
        assert_eq!(trakt["provider"], "trakt");
        assert_eq!(trakt["traktListId"], 88);
        assert_eq!(trakt["title"], "Weekend");
        assert_eq!(trakt["mediaType"], "TV");
        assert_eq!(trakt["sortBy"], "added");
        assert_eq!(trakt["sortHow"], "desc");

        // Deleting the new folder returns to the collection editor.
        page.mode = Mode::Collection;
        page.activate(Act::DeleteFolder(1), &mut fx);
        assert_eq!(control::draft().unwrap()["folders"].as_array().unwrap().len(), 1);
        restore(saved);
    }

    #[test]
    fn lookup_and_import_refusals_keep_the_page_and_show_the_reason() {
        let _serial = plx_base::testlock::serial();
        let saved = control::snapshot();
        control::publish_for_test(fixture_snapshot(vec![fixture_collection()]));
        let mut page = Page::new(EntryId(1));
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);

        page.mode = Mode::TmdbPicker(0, None);
        page.tmdb_type_idx = TMDB_TYPES.iter().position(|t| *t == "DISCOVER").unwrap();
        page.activate(Act::SearchTmdb, &mut fx);
        assert_eq!(
            page.error.as_deref(),
            Some(msg::nuvio_collections_discover_no_lookup())
        );
        page.tmdb_type_idx = TMDB_TYPES.iter().position(|t| *t == "LIST").unwrap();
        page.search = "No numbers".into();
        page.activate(Act::SearchTmdb, &mut fx);
        assert_eq!(
            page.error.as_deref(),
            Some(msg::nuvio_collections_tmdb_id_required())
        );
        page.tmdb_type_idx = TMDB_TYPES.iter().position(|t| *t == "PERSON").unwrap();
        page.search = "nolan".into();
        page.activate(Act::SearchTmdb, &mut fx);
        assert_eq!(
            page.error.as_deref(),
            Some(msg::nuvio_collections_lookup_unavailable())
        );

        page.activate(Act::OpenImport, &mut fx);
        assert_eq!(page.mode, Mode::Import);
        let text = r#"[{"id":"bad"}]"#;
        let len = text.len();
        page.json = TextBuffer::new(text.to_string(), len);
        page.activate(Act::ImportCommit, &mut fx);
        assert_eq!(page.mode, Mode::Import);
        assert_eq!(page.error.as_deref(), Some(msg::nuvio_collections_import_failed()));
        assert_eq!(page.json.text(), text, "a refused import keeps the pasted JSON");

        page.activate(Act::OpenExport, &mut fx);
        page.mode = Mode::Manager;
        page.activate(Act::OpenExport, &mut fx);
        assert_eq!(page.mode, Mode::Export);
        assert!(form_actions(&page).contains(&Act::Done));
        page.activate(Act::Done, &mut fx);
        assert_eq!(page.mode, Mode::Manager);
        restore(saved);
    }

    #[test]
    fn leaving_a_source_or_picker_clears_its_lookup_results() {
        let _serial = plx_base::testlock::serial();
        let saved = control::snapshot();
        control::publish_for_test(fixture_snapshot(vec![fixture_collection()]));
        let mut page = Page::new(EntryId(1));
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        page.activate(Act::OpenEdit(0), &mut fx);
        page.activate(Act::OpenFolder(0), &mut fx);
        page.activate(Act::OpenSource(0), &mut fx);
        control::publish_lookup_for_test(control::LookupView {
            kind: "tmdb:search:keyword".into(),
            query: "space".into(),
            loading: false,
            rows: vec![control::LookupRow {
                id: "99".into(),
                title: "space".into(),
                subtitle: "TMDB keyword".into(),
                image_url: String::new(),
            }],
            error: None,
        });
        page.picker_filter_field = Some("filters.withKeywords");
        page.rebuild(None);
        assert!(form_actions(&page).contains(&Act::PickLookup(0)));
        page.back();
        assert!(control::lookup_state().1.rows.is_empty());
        assert!(page.picker_filter_field.is_none());
        page.activate(Act::OpenSource(1), &mut fx);
        assert!(!form_actions(&page).contains(&Act::PickLookup(0)));

        // A refused picker search also drops an older answer instead of showing stale rows.
        page.mode = Mode::TmdbPicker(0, None);
        control::publish_lookup_for_test(control::LookupView {
            kind: "tmdb:search:keyword".into(),
            query: "old".into(),
            loading: false,
            rows: vec![control::LookupRow {
                id: "1".into(),
                title: "old".into(),
                subtitle: "TMDB keyword".into(),
                image_url: String::new(),
            }],
            error: None,
        });
        page.tmdb_type_idx = TMDB_TYPES.iter().position(|t| *t == "DISCOVER").unwrap();
        page.activate(Act::SearchTmdb, &mut fx);
        assert!(control::lookup_state().1.rows.is_empty());
        restore(saved);
    }

    #[test]
    fn delete_arms_once_and_cycles_all_collection_fields() {
        let _serial = plx_base::testlock::serial();
        let saved = control::snapshot();
        control::publish_for_test(fixture_snapshot(vec![fixture_collection()]));
        let mut page = Page::new(EntryId(1));
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);

        page.activate(Act::DeleteCollection(0), &mut fx);
        assert_eq!(page.delete_armed, Some(0));
        assert!(page.error.is_none());
        page.activate(Act::DeleteCollection(0), &mut fx);
        assert_eq!(page.delete_armed, None);
        assert_eq!(
            page.error.as_deref(),
            Some(msg::nuvio_collections_write_failed())
        );

        page.activate(Act::OpenEdit(0), &mut fx);
        page.activate(Act::Cycle("viewMode"), &mut fx);
        assert_eq!(control::draft().unwrap()["viewMode"], "ROWS");
        page.activate(Act::Cycle("viewMode"), &mut fx);
        assert_eq!(control::draft().unwrap()["viewMode"], "FOLLOW_LAYOUT");
        page.activate(Act::Cycle("viewMode"), &mut fx);
        assert_eq!(control::draft().unwrap()["viewMode"], "TABBED_GRID");
        page.activate(Act::Toggle("showAllTab"), &mut fx);
        assert_eq!(control::draft().unwrap()["showAllTab"], false);
        page.activate(Act::Toggle("pinToTop"), &mut fx);
        assert_eq!(control::draft().unwrap()["pinToTop"], true);
        page.activate(Act::Toggle("focusGlowEnabled"), &mut fx);
        assert_eq!(control::draft().unwrap()["focusGlowEnabled"], false);
        restore(saved);
    }
}
