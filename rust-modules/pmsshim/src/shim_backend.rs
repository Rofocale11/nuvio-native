//! What the shim needs from a content source. [`AddonBackend`] is the real one (the user's Stremio
//! addons through `plx_stremio`); [`crate::shim_fake::FakeBackend`] serves a fixed library for host tests
//! and for running the simulator with no network.

use plx_stremio::model::{Meta, MetaPreview, Stream, Subtitle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

pub use plx_stremio::model::Fetch;

/// One catalog the shim shows as a Home shelf and/or a library listing.
// the shim persists each profile's installed catalog declarations in the one
// redb store, so this wire-facing row has to round-trip through JSON without losing a field.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CatalogInfo {
    /// Stable key (`addon-id/type/catalog-id`); the shim maps it to a small hub index.
    pub key: String,
    pub title: String,
    /// Stremio type: `"movie"` / `"series"` / anything else (skipped by the library sections).
    pub type_: String,
    /// Values the catalog's `genre` extra accepts (empty when it has none).
    pub genres: Vec<String>,
}

/// The providers behind each role of the addon set, in the set's own order.
///
/// One fingerprint for the whole set made a streams-only toggle (Torrentio) drop every title's
/// meta, and a catalog edit drop the TMDB enrichment — caches those roles cannot invalidate. The
/// roles let [`Shim::addons_changed`](crate::shim_pms::Shim::addons_changed) clear only what the
/// moved role actually owns.
///
/// Each entry is `(transport URL, enabled)`. The `meta` role always includes the two baked
/// providers (Cinemeta and Nuvio Catalog) because the shim answers a meta miss from them whether
/// or not they are installed — a row they filled stays valid when the installed copy is disabled.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddonRoles {
    pub meta: Vec<(String, bool)>,
    pub catalog: Vec<(String, bool)>,
    pub stream: Vec<(String, bool)>,
    pub subtitles: Vec<(String, bool)>,
}

impl AddonRoles {
    /// The transport URLs that can still answer a meta read: every enabled entry (baked providers
    /// included). Cache rows stamped with one of these are kept.
    pub fn reachable_meta(&self) -> std::collections::HashSet<String> {
        self.meta
            .iter()
            .filter(|(_, enabled)| *enabled)
            .map(|(url, _)| url.clone())
            .collect()
    }
}

/// The one place the baked metadata providers are named, so the role list and the fallback set
/// cannot drift.
pub(crate) fn baked_meta_providers() -> [&'static str; 2] {
    [plx_stremio::addons::CINEMETA_URL, plx_stremio::addons::NUVIO_CATALOG_URL]
}

/// The public PostersPlus instance every generated poster URL points at. It needs no key in
/// the URL (its `/server-caps` reports its own TMDB/MDBList keys set), so a URL is a pure
/// string build from the title's id — no network call and no credential on the wire. Every
/// render parameter below is pinned in the URL rather than left to that instance's operator
/// settings, so the look cannot drift when the instance is reconfigured.
pub(crate) const POSTERSPLUS_ORIGIN: &str = "https://postersplus.cc";

/// The portrait render's parameter set, owner-chosen: no sash pill, Clean display mode
/// (`rating_display_mode=2`, a regular-weight `Genre ★ score` line at the bottom), a
/// poster-tinted fade top and bottom, the logo low (`logo_bottom_ratio=0.13`) with a strong
/// shadow, and the weighted score — movies Letterboxd-heavy, TV Trakt/RT — rather than
/// Rotten Tomatoes alone. Textless art with the logo composited is the default, so
/// `textless` is not sent. The `landscape_*` parameters in the set are inert on a portrait
/// render and are kept only because they came in with the owner's configuration.
pub(crate) const POSTERSPLUS_PORTRAIT_PARAMS: &str = "primary_client=stremio_tv_nuvio&top_gradient=off&bottom_gradient=custom&bottom_gradient_height=0.30&bottom_gradient_opacity=0.75&top_vignette_sash_only=false&vignette_poster_color_top=true&vignette_poster_color_bottom=true&vignette_color_local=false&sash_mode=hidden&landscape_sash_mode=sash&badge_pos=top_left&fallback_to_imdb=true&rating_display_mode=2&numeric_score_y_offset=0.94&numeric_score_font_size_ratio=0.078&movie_weights=letterboxd:.99,trakt:.01&tv_weights=trakt:.8,tomatoes:.2&logo_priority=original_native&fallback_bg_style=photoreal&logo_bottom_ratio=0.13&logo_shadow=strong&landscape_sash_priority=default2,premiere@24,cancelled@25,ended@26,physical@27&badge_display_mode=0&vignette_color_style=muted&vignette_color_blur=0.10&vignette_color_lightness=0.95&vignette_color_saturation=1.4";

/// The landscape render's own parameters (the `shape=landscape` switch is added by
/// [`postersplus_landscape_url`]): the dedicated 16:9 backdrop layout, logo only — the
/// genre/year/rating line is hidden, the bottom band is the low custom band in the muted
/// style, and the score weights are Rotten-Tomatoes-only (`tomatoes:1`), unlike the
/// weighted portrait. `landscape_info_scale` is inert while the line is hidden.
pub(crate) const POSTERSPLUS_LANDSCAPE_PARAMS: &str = "movie_weights=tomatoes:1&tv_weights=tomatoes:1&landscape_sash_mode=hidden&landscape_info_scale=1.625&landscape_hide_genre=true&landscape_hide_year=true&landscape_hide_rating=true&landscape_bottom_gradient=custom&landscape_bottom_gradient_height=0.30&landscape_bottom_gradient_opacity=0.75&landscape_vignette_poster_color_bottom=true&landscape_vignette_color_blur=0.10&landscape_vignette_color_lightness=0.95&landscape_vignette_color_saturation=1.4&landscape_vignette_color_style=muted";

/// The portrait URL for an IMDb id. No `type` is sent: PostersPlus resolves the id through
/// TMDB's find and takes TMDB's type when the two disagree, so a series renders as a series
/// without the caller (the [`Backend::poster`] seam carries no type) having to know it.
pub(crate) fn postersplus_portrait_imdb_url(id: &str) -> String {
    format!("{POSTERSPLUS_ORIGIN}/poster?imdb_id={id}&{POSTERSPLUS_PORTRAIT_PARAMS}")
}

/// The portrait URL for a TMDB id. `type_word` is `movie` or `series`.
pub(crate) fn postersplus_portrait_tmdb_url(type_word: &str, tmdb_id: &str) -> String {
    format!("{POSTERSPLUS_ORIGIN}/poster?tmdb_id={tmdb_id}&type={type_word}&{POSTERSPLUS_PORTRAIT_PARAMS}")
}

/// The landscape URL for one title id, in whichever form the caller carries it: a `tmdb:<n>`
/// id selects by TMDB id, a literal `tt…` by IMDb id, and anything else (an anime-native or
/// addon-scheme id) goes as PostersPlus' `stremio_id`, which unwraps the namespace itself.
/// `type_word` is `movie` or `series`.
pub(crate) fn postersplus_landscape_url(type_word: &str, id: &str) -> String {
    // The TMDB form gets the same canonical-id guard as `poster_url` in shim_pms: a
    // degenerate `tmdb:` id (empty, `0`, leading zeros) would emit a bogus `tmdb_id=`
    // and fall through to the raw-id form below instead.
    let canonical_tmdb = |n: &str| matches!(n.parse::<u64>(), Ok(v) if v > 0 && v.to_string() == n);
    let identity = if let Some(n) = id.strip_prefix("tmdb:").filter(|n| canonical_tmdb(n)) {
        format!("tmdb_id={n}")
    } else if id.strip_prefix("tt").is_some_and(|d| d.len() >= 7 && d.bytes().all(|b| b.is_ascii_digit())) {
        format!("imdb_id={id}")
    } else {
        format!("stremio_id={}", postersplus_stremio_id(id))
    };
    format!("{POSTERSPLUS_ORIGIN}/poster?{identity}&type={type_word}&shape=landscape&{POSTERSPLUS_LANDSCAPE_PARAMS}")
}

/// Percent-encode the query-breaking characters in a raw Stremio id (`%` first), leaving
/// the namespace colon PostersPlus unwraps intact. An addon id carrying a raw `&`, `#`,
/// `?` or space would otherwise corrupt the query the URL is built into.
fn postersplus_stremio_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for c in id.chars() {
        match c {
            '%' => out.push_str("%25"),
            '&' => out.push_str("%26"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            ' ' => out.push_str("%20"),
            _ => out.push(c),
        }
    }
    out
}

/// One page of a collections addon source resolved against the installed set.
#[derive(Clone, Debug, Default)]
pub struct CollectionAddonPage {
    pub items: Vec<MetaPreview>,
    pub skip_step: u32,
    pub supports_skip: bool,
    pub addon_name: String,
    pub catalog_name: Option<String>,
}

/// One addon catalog offered by the collections editor's addon picker. Fork-owned shape; the app
/// serialises it into the `plx_plex` control DTO (the lower crates cannot depend on each other).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectionCatalogInfo {
    pub addon_id: String,
    pub addon_name: String,
    pub addon_base_url: String,
    pub type_: String,
    pub catalog_id: String,
    pub catalog_name: String,
    pub genres: Vec<String>,
}

pub trait Backend: Send + Sync {
    /// A fingerprint of the addon set, used only to decide whether a cache-clearing addon change
    /// actually happened. The concrete `AddonBackend` overrides this with the transport urls and
    /// `disabled` flags of every installed addon — catalog keys alone would miss a catalog-less
    /// addon (OpenSubtitles) and a transport swap that keeps the manifest id. Pseudo/test backends
    /// have no addon set, so their observable catalogs are the best available signal.
    /// this keeps the boot-time warm start from being wiped by a no-op re-apply.
    fn addons_fingerprint(&self) -> Vec<(String, bool)> {
        let mut fp: Vec<(String, bool)> = self.all_catalogs().into_iter().map(|c| (c.key, false)).collect();
        for c in self.catalogs() {
            match fp.iter_mut().find(|(key, _)| *key == c.key) {
                Some(entry) => entry.1 = true,
                None => fp.push((c.key, true)),
            }
        }
        fp.sort();
        fp
    }

    /// The provider sets behind each role (meta, catalog, stream, subtitles). The shim clears a
    /// cache only when the role that owns it moved. A pseudo/test backend has no addon set, so all
    /// four roles fall back to [`Backend::addons_fingerprint`], which keeps the old
    /// any-change-clears behaviour for them.
    fn addon_roles(&self) -> AddonRoles {
        let fp = self.addons_fingerprint();
        AddonRoles {
            meta: fp.clone(),
            catalog: fp.clone(),
            stream: fp.clone(),
            subtitles: fp,
        }
    }

    /// Settings > Addons persists its toggle in the account's `addonEnabled`
    /// prefs, not in the addon set loaded from the durable store. Every install of a set must
    /// apply those overrides or a disabled addon comes back on after a restart. Pseudo backends
    /// have no addon set and answer false.
    fn apply_enabled_overrides(&self, _overrides: &serde_json::Map<String, serde_json::Value>) -> bool {
        false
    }

    /// Home-shelf catalogs, in the user's addon order.
    fn catalogs(&self) -> Vec<CatalogInfo>;
    /// Every browseable catalog (Home shelves plus ones hidden from Home), for the Library
    /// section's catalog selector. Defaults to [`Backend::catalogs`] for test/pseudo backends.
    fn all_catalogs(&self) -> Vec<CatalogInfo> {
        self.catalogs()
    }
    /// One page of a catalog. `Err` is a failure (shown as an empty page, not cached).
    fn catalog_page(&self, key: &str, skip: u32, genre: Option<&str>) -> Fetch<MetaPreview>;
    /// Resolve and fetch one page of a collections addon source through the shared addon lookup
    /// chain. `page` is 1-based. `Err` carries the per-source error text; test/pseudo backends
    /// without addons answer "Addon not found".
    fn collection_addon_page(
        &self,
        _addon_id: &str,
        _addon_base_url: Option<&str>,
        _type_: &str,
        _catalog_id: &str,
        _genre: Option<&str>,
        _page: u32,
    ) -> std::result::Result<CollectionAddonPage, String> {
        Err("Addon not found".into())
    }
    /// Enabled installed addons' catalogs for the collections editor's addon picker. A
    /// test/pseudo backend with no addon set answers none.
    fn collection_addon_catalogs(&self) -> Vec<CollectionCatalogInfo> {
        Vec::new()
    }
    /// Search across every search-capable catalog.
    fn search(&self, query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)>;
    fn meta(&self, type_: &str, id: &str) -> Fetch<Meta>;
    /// The first meta answer that carries a **content rating**, when the first answer does not.
    /// A provider can be authoritative for a runtime and silent about the certificate (Cinemeta
    /// sends `runtime`, no `certification`); a poster's Age rating line needs the latter, so a
    /// caller that has a meta without a rating asks once more here. Fakes and stream-only
    /// backends answer none.
    fn meta_with_rating(&self, _type_: &str, _id_: &str) -> Option<Meta> {
        None
    }
    /// One pass for both answers the facts worker needs: the first meta answer and the first
    /// **rated** answer, in the same candidate order [`Self::meta`] /
    /// [`Self::meta_with_rating`] walk. The default preserves the two-call behaviour for
    /// fakes; [`AddonBackend`] overrides it with a single candidate walk, so an unrated first
    /// answer (Cinemeta carries no certificate) no longer re-downloads every meta a second
    /// time. When the first answer is itself rated the two are the same meta.
    fn meta_and_rated(&self, type_: &str, id: &str) -> (Option<Meta>, Option<Meta>) {
        let first = self.meta(type_, id).rows.into_iter().next();
        let rated = if first.as_ref().is_some_and(has_rating) {
            first.clone()
        } else {
            self.meta_with_rating(type_, id)
        };
        (first, rated)
    }
    /// Poster provider; fake/other backends retain their supplied artwork.
    fn poster(&self, _id: &str, original: Option<&str>) -> Option<String> { original.map(str::to_string) }
    /// Streams for a movie (`id`) or an episode (the video id), progressively through `on_batch`.
    fn streams(&self, type_: &str, id: &str, deadline: Duration, on_batch: &mut dyn FnMut(&[Stream])) -> Vec<Stream>;
    fn subtitles(&self, type_: &str, id: &str) -> Vec<Subtitle>;

    /// [`Self::streams`] with the provider-fault signal the cache needs. Backends with no network
    /// (test fakes) keep the old answer: no fault, no partial state. Real addons override it.
    fn streams_fetch(
        &self,
        type_: &str,
        id: &str,
        deadline: Duration,
        on_batch: &mut dyn FnMut(&[Stream]),
    ) -> Fetch<Stream> {
        let rows = self.streams(type_, id, deadline, on_batch);
        let answered = usize::from(!rows.is_empty());
        Fetch::ok(rows, answered, answered)
    }

    /// [`Self::subtitles`] with the provider-fault signal the cache needs.
    fn subtitles_fetch(&self, type_: &str, id: &str) -> Fetch<Subtitle> {
        let rows = self.subtitles(type_, id);
        let answered = usize::from(!rows.is_empty());
        Fetch::ok(rows, answered, answered)
    }
    /// The player's on-demand subtitle search (Subtitles → Search), all languages. `None` means
    /// the provider did not answer and is a fault; `Some(empty)` is its answer that it has none.
    /// Defaults to an empty answer so test/pseudo backends need no search provider.
    fn search_subtitles(&self, _type_: &str, _id: &str) -> Option<Vec<Subtitle>> {
        Some(Vec::new())
    }
}

/// apply the account's saved `addonEnabled` overrides to a set before it is
/// installed. Shared by the boot install (`shim_core::start_on`) and the account reload
/// (`shim_account::activate_loaded_profile`) so the two paths cannot drift. Returns whether a
/// flag actually changed, which is what tells the shim whether its warm caches are now stale.
pub fn apply_addon_overrides(
    set: &mut plx_stremio::addons::AddonSet,
    overrides: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    let mut changed = false;
    for addon in set.addons.iter_mut() {
        if let Some(enabled) = overrides.get(&addon.transport_url).and_then(serde_json::Value::as_bool) {
            if addon.disabled == enabled {
                addon.disabled = !enabled;
                changed = true;
            }
        }
    }
    changed
}

/// The user's addons. Swappable at run time ([`AddonBackend::replace`]) so Settings can install,
/// remove or re-import addons without restarting the shim.
pub struct AddonBackend {
    // Shared, not cloned per operation: a snapshot is an `Arc` pointer copy, and a
    // replace installs a whole new set (copy-on-write at the replace boundary — every
    // mutation path already built a fresh owned set and called `replace`).
    set: RwLock<Arc<plx_stremio::addons::AddonSet>>,
}

fn has_rating(meta: &Meta) -> bool {
    meta.certification.as_deref().is_some_and(|c| !c.trim().is_empty())
}

/// First answer and first rated answer from one lazy walk of candidate answers (`None` =
/// the candidate failed). Stops at the first rated answer: that is exactly the union of
/// `AddonSet::meta` (stops at the first answer) and the rated walk (stops at the first
/// rated one), without re-asking the candidates the first walk already downloaded.
fn first_and_rated_from(answers: impl IntoIterator<Item = Option<Meta>>) -> (Option<Meta>, Option<Meta>) {
    let mut first: Option<Meta> = None;
    for answer in answers {
        let Some(meta) = answer else { continue };
        if first.is_none() {
            if has_rating(&meta) {
                let rated = meta.clone();
                return (Some(meta), Some(rated));
            }
            first = Some(meta);
        } else if has_rating(&meta) {
            return (first, Some(meta));
        }
    }
    (first, None)
}

/// A provider's dedup identity: its manifest id and the canonical key of its transport URL.
/// Installed and baked copies of one provider present as the same provider under either half —
/// a reinstalled Cinemeta may carry the old `cinemeta-v3` host (which `url_key` canonicalizes
/// onto the baked URL) while keeping the manifest id, or keep the URL under a forked manifest
/// id — so a provider counts as tried when EITHER half matches a tried provider's.
fn provider_key(addon: &plx_stremio::model::Addon) -> (String, String) {
    (addon.manifest.id.clone(), plx_stremio::addons::url_key(&addon.transport_url))
}

fn provider_tried(seen: &[(String, String)], addon: &plx_stremio::model::Addon) -> bool {
    let (id, url) = provider_key(addon);
    seen.iter().any(|(seen_id, seen_url)| {
        (!id.is_empty() && *seen_id == id) || (!url.is_empty() && *seen_url == url)
    })
}

/// The meta candidates of `set` whose provider no earlier walk of this pass has tried,
/// marking each kept candidate's provider tried as it is kept. One pass asks a provider at
/// most once: the installed walk and the baked fallback walk share the `seen` set, so a
/// Cinemeta-only install asks Cinemeta (installed) and then Nuvio Catalog (baked) — never
/// Cinemeta twice. A set that repeats a provider (two entries for one addon) is deduped the
/// same way within its own walk. Distinct providers (different manifest id AND different
/// URL) are each kept.
fn dedup_candidates(
    set: &plx_stremio::addons::AddonSet,
    type_: &str,
    id: &str,
    seen: &mut Vec<(String, String)>,
) -> Vec<(usize, String)> {
    set.meta_candidates(type_, id)
        .into_iter()
        .filter(|(i, _)| {
            let Some(addon) = set.addons.get(*i) else { return true };
            if provider_tried(seen, addon) {
                return false;
            }
            seen.push(provider_key(addon));
            true
        })
        .collect()
}

fn first_and_rated_in(
    set: &plx_stremio::addons::AddonSet,
    type_: &str,
    id: &str,
    seen: &mut Vec<(String, String)>,
) -> (Option<Meta>, Option<Meta>) {
    first_and_rated_from(
        dedup_candidates(set, type_, id, seen)
            .into_iter()
            .map(|(i, t)| set.meta_from(i, &t, id).ok()),
    )
}

/// The last-resort metadata providers, tried only after **every installed addon** failed to answer
/// `GET /meta/{type}/{id}` for this id.
///
/// An install whose addons are catalog-only (Global Catalogs and friends serve no `meta` at all)
/// used to fail every detail page: the shim 404s and the page offers *Try again*. These two answer
/// that case, and also cover a configured meta provider that is down for one title.
///
/// They are deliberately NOT members of the user's set: Cinemeta's manifest declares catalogs, so
/// inserting it would put shelves on Home and an entry in Settings > Addons that nobody installed.
/// This is the same pattern [`plx_stremio::addons::opensubtitles_candidates`] uses for subtitle
/// search — a builtin provider used directly, outside the installed set.
///
/// The order is the routing: Cinemeta owns `tt…` and its baked manifest costs no fetch (and names
/// `moviedb_id`, so the TMDB id costs no `/find`); it answers no `tmdb:…` id, where Nuvio Catalog
/// serves both and normalizes to `tt`.
/// The first `meta` answer in `set` that names a content rating, asking the candidates in the same
/// order [`plx_stremio::addons::AddonSet::meta`] does. A provider that answers without one is
/// skipped rather than ending the search.
fn rated_meta(
    set: &plx_stremio::addons::AddonSet,
    type_: &str,
    id: &str,
    seen: &mut Vec<(String, String)>,
) -> Option<Meta> {
    first_and_rated_in(set, type_, id, seen).1
}

fn fallback_set() -> &'static plx_stremio::addons::AddonSet {
    static SET: OnceLock<plx_stremio::addons::AddonSet> = OnceLock::new();
    SET.get_or_init(|| {
        let mut set = plx_stremio::addons::AddonSet::default();
        set.addons.push(plx_stremio::addons::builtin_cinemeta());
        set.addons.push(plx_stremio::addons::builtin_nuvio_catalog());
        set
    })
}

/// One line the first time the fallback answers, so a TV log explains why a title loaded on an
/// install with no metadata addon. Ids only — never a title.
fn log_fallback_once(type_: &str, id: &str) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        plx_base::eventlog::log(&format!(
            "meta: no installed addon served {type_}/{id} — using the built-in fallback (Cinemeta for tt…, Nuvio Catalog for tmdb:…)"
        ));
    }
}

/// The same note for Search. The query is the viewer's own text, so it is not logged.
fn log_search_fallback_once() {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        plx_base::eventlog::log(
            "search: no installed catalog served this query — using the built-in fallback",
        );
    }
}

impl AddonBackend {
    pub fn new(set: plx_stremio::addons::AddonSet) -> AddonBackend {
        AddonBackend { set: RwLock::new(Arc::new(set)) }
    }
    pub fn replace(&self, set: plx_stremio::addons::AddonSet) {
        *self.set.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(set);
    }
    /// The live set, shared. Callers that need to mutate (install/remove/refresh) clone
    /// the pointee into an owned set, mutate that, and `replace` it — the copy-on-write
    /// boundary every mutation path already used — so a snapshot a reader holds is never
    /// mutated under it.
    pub fn snapshot(&self) -> Arc<plx_stremio::addons::AddonSet> {
        self.set.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Enabled installed addons' catalogs for the collections editor's addon picker.
    pub fn collection_addon_catalogs_in(&self) -> Vec<CollectionCatalogInfo> {
        let set = self.snapshot();
        let mut out = Vec::new();
        for addon in set.addons.iter().filter(|addon| !addon.disabled) {
            let addon_name = addon
                .display_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| addon.manifest.name.clone());
            for catalog in &addon.manifest.catalogs {
                out.push(CollectionCatalogInfo {
                    addon_id: addon.manifest.id.clone(),
                    addon_name: addon_name.clone(),
                    addon_base_url: addon.transport_url.clone(),
                    type_: catalog.type_.clone(),
                    catalog_id: catalog.id.clone(),
                    catalog_name: catalog
                        .name
                        .clone()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| catalog.id.clone()),
                    genres: catalog.genre_options(),
                });
            }
        }
        out
    }

    /// The Home-eligible catalogues as Settings > Home catalogues rows them:
    /// `(key, bare shelf title, addon display name)` in addon order. The title is
    /// [`info`]'s heading without its multi-addon `· {addon}` suffix — the page
    /// carries the addon as its own line, so the suffix would say it twice.
    pub fn home_catalog_view_rows(&self) -> Vec<(String, String, String)> {
        home_view_rows_of(&self.snapshot())
    }

    fn apply_overrides(&self, overrides: &serde_json::Map<String, serde_json::Value>) -> bool {
        let mut set = (*self.snapshot()).clone();
        if apply_addon_overrides(&mut set, overrides) {
            self.replace(set);
            true
        } else {
            false
        }
    }
}

/// A catalogue's bare shelf title: its own name (else its id), with the kind word
/// appended when the name does not already carry it — "Popular - Movies" is how
/// Stremio itself titles a shelf; Cinemeta's names are bare ("Popular").
fn bare_title(c: &plx_stremio::addons::CatalogRef) -> String {
    let base = c.decl.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| c.decl.id.clone());
    let kind = match c.decl.type_.as_str() {
        "movie" => "Movies",
        "series" => "Series",
        other => other,
    };
    if base.to_lowercase().contains(&kind.to_lowercase()) { base } else { format!("{base} {kind}") }
}

/// [`AddonBackend::home_catalog_view_rows`] over a caller-held set, so a view being
/// rebuilt for an incoming set (before it replaces the live one) rows the incoming
/// catalogues, never the outgoing backend's.
pub fn home_view_rows_of(set: &plx_stremio::addons::AddonSet) -> Vec<(String, String, String)> {
    set.home_catalogs()
        .iter()
        .map(|c| {
            let addon = &set.addons[c.addon];
            let name = addon.display_name.clone().unwrap_or_else(|| addon.manifest.name.clone());
            (c.key(set), bare_title(c), name)
        })
        .collect()
}

fn info(set: &plx_stremio::addons::AddonSet, c: &plx_stremio::addons::CatalogRef) -> CatalogInfo {
    let addon = &set.addons[c.addon].manifest;
    let genres = c.decl.extra.iter().find(|e| e.name == "genre").map(|e| e.options.clone()).unwrap_or_default();
    let title = bare_title(c);
    let title = if set.addons.len() > 1 && addon.id != "com.linvo.cinemeta" { format!("{title} · {}", addon.name) } else { title };
    CatalogInfo { key: c.key(set), title, type_: c.decl.type_.clone(), genres }
}

impl Backend for AddonBackend {
    /// the exact set the account sink re-applies at boot and Settings replaces at
    /// run time. A disabled addon, a removed addon or a transport swap all change this fingerprint,
    /// so the shim clears its caches on a real change and keeps the warm start on a no-op re-apply.
    fn addons_fingerprint(&self) -> Vec<(String, bool)> {
        let set = self.snapshot();
        let mut fp: Vec<(String, bool)> = set
            .addons
            .iter()
            .map(|a| (a.transport_url.clone(), !a.disabled))
            .collect();
        fp.sort();
        fp
    }

    /// Which addons serve each role, by transport URL. A `meta` row is stamped with the URL that
    /// answered it, so this list is what tells the cache which rows survive a set change. The two
    /// baked providers are always part of `meta` (they answer a meta miss whether installed or
    /// not); a disabled installed copy is therefore still "reachable" through its baked twin.
    fn addon_roles(&self) -> AddonRoles {
        let set = self.snapshot();
        let mut roles = AddonRoles::default();
        for a in &set.addons {
            let enabled = !a.disabled;
            let url = || a.transport_url.clone();
            if a.manifest.has_resource("meta") {
                roles.meta.push((url(), enabled));
            }
            if a.manifest.has_resource("catalog") || !a.manifest.catalogs.is_empty() {
                roles.catalog.push((url(), enabled));
            }
            if a.manifest.has_resource("stream") {
                roles.stream.push((url(), enabled));
            }
            if a.manifest.has_resource("subtitles") {
                roles.subtitles.push((url(), enabled));
            }
        }
        for url in baked_meta_providers() {
            roles.meta.push((url.to_string(), true));
        }
        for role in [&mut roles.meta, &mut roles.catalog, &mut roles.stream, &mut roles.subtitles] {
            role.sort();
            role.dedup();
        }
        roles
    }

    fn apply_enabled_overrides(&self, overrides: &serde_json::Map<String, serde_json::Value>) -> bool {
        self.apply_overrides(overrides)
    }

    fn catalogs(&self) -> Vec<CatalogInfo> {
        let set = self.snapshot();
        set.home_catalogs().iter().map(|c| info(&set, c)).collect()
    }
    fn all_catalogs(&self) -> Vec<CatalogInfo> {
        let set = self.snapshot();
        set.browse_catalogs().iter().map(|c| info(&set, c)).collect()
    }
    fn catalog_page(&self, key: &str, skip: u32, genre: Option<&str>) -> Fetch<MetaPreview> {
        let set = self.snapshot();
        let mut all = set.browse_catalogs();
        all.extend(set.search_catalogs());
        let Some(cat) = all.into_iter().find(|c| c.key(&set) == key) else {
            return Fetch::with_fault(Vec::new(), 0, 1);
        };
        match set.catalog(&cat, skip, genre) {
            Ok(rows) => Fetch::ok(rows, 1, 1),
            Err(_) => Fetch::with_fault(Vec::new(), 0, 1),
        }
    }
    fn collection_addon_catalogs(&self) -> Vec<CollectionCatalogInfo> {
        self.collection_addon_catalogs_in()
    }
    fn collection_addon_page(
        &self,
        addon_id: &str,
        addon_base_url: Option<&str>,
        type_: &str,
        catalog_id: &str,
        genre: Option<&str>,
        page: u32,
    ) -> std::result::Result<CollectionAddonPage, String> {
        let set = self.snapshot();
        let resolved = set
            .resolve_collection_catalog(addon_id, addon_base_url, type_, catalog_id)
            .map_err(|error| error.to_string())?;
        let catalog_name = resolved
            .catalog
            .decl
            .name
            .clone()
            .filter(|name| !name.trim().is_empty());
        let items = set
            .collection_catalog_page(&resolved, page, genre)
            .map_err(|_| "Could not load catalog".to_string())?;
        Ok(CollectionAddonPage {
            items,
            skip_step: resolved.skip_step,
            supports_skip: resolved.supports_skip,
            addon_name: resolved.addon_name,
            catalog_name,
        })
    }
    fn search(&self, query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
        let set = self.snapshot();
        let found: Vec<(CatalogInfo, Vec<MetaPreview>)> =
            set.search(query).into_iter().map(|(c, v)| (info(&set, &c), v)).collect();
        // `AddonSet::search` drops empty answers, so an empty list means no installed catalog
        // served this query — either it declares no `search` extra at all (Global Catalogs
        // declares none of its 56) or every one of them failed. The same last-resort provider that
        // answers a meta miss answers the query then.
        if found.iter().any(|(_, rows)| !rows.is_empty()) {
            return found;
        }
        let fallback = fallback_set();
        let rows: Vec<(CatalogInfo, Vec<MetaPreview>)> =
            fallback.search(query).into_iter().map(|(c, v)| (info(fallback, &c), v)).collect();
        if !rows.is_empty() {
            log_search_fallback_once();
        }
        rows
    }
    fn meta(&self, type_: &str, id: &str) -> Fetch<Meta> {
        if let Ok(meta) = self.snapshot().meta(type_, id) {
            return Fetch::ok(vec![meta], 1, 1);
        }
        // Neither builtin serves an id scheme it does not declare (`kitsu:…`, `tvdb:…`), so do not
        // pay two doomed requests on the way to the same miss. The installed walk already
        // faulted, so the miss is reported faulted: no provider answered this title.
        if !(id.starts_with("tt") || id.starts_with("tmdb:")) {
            return Fetch::with_fault(Vec::new(), 0, 1);
        }
        // Last resort only: an installed provider that answered has already returned above, so a
        // user with Cinemeta / Nuvio Catalog / any `meta` addon never reaches these.
        match fallback_set().meta(type_, id) {
            Ok(meta) => {
                log_fallback_once(type_, id);
                Fetch::ok(vec![meta], 1, 1)
            }
            Err(_) => Fetch::with_fault(Vec::new(), 0, 1),
        }
    }
    fn meta_with_rating(&self, type_: &str, id: &str) -> Option<Meta> {
        let set = self.snapshot();
        // One `seen` across both walks: a provider the installed walk already asked for its
        // rating is not asked again under its baked twin — only a provider not yet tried can
        // be the rated answer this call is looking for.
        let mut seen = Vec::new();
        rated_meta(&set, type_, id, &mut seen).or_else(|| {
            // The same last-resort set `meta` uses. Nuvio Catalog is the one builtin that sends
            // TMDB's `ageRating`, so an install without it still answers a rating here.
            (id.starts_with("tt") || id.starts_with("tmdb:"))
                .then(|| rated_meta(fallback_set(), type_, id, &mut seen))
                .flatten()
        })
    }
    fn meta_and_rated(&self, type_: &str, id: &str) -> (Option<Meta>, Option<Meta>) {
        let set = self.snapshot();
        // Providers already tried, shared by the installed walk and the fallback walk below:
        // the pass never pays twice for one provider's answer (a Cinemeta-only install used
        // to download Cinemeta's unrated meta, then the same meta again from the baked
        // Cinemeta, then Nuvio Catalog's — three sequential requests for one title).
        let mut seen = Vec::new();
        let (first, rated) = first_and_rated_in(&set, type_, id, &mut seen);
        if rated.is_some() {
            return (first, rated);
        }
        // No installed rated answer. The two old calls reached the baked providers from
        // here in two different shapes, and both are preserved in one fallback walk:
        // `meta` used it only when no installed addon answered at all (its first answer
        // becomes `first`), while `meta_with_rating` used it whenever the installed set
        // had no rated answer (its first rated answer becomes `rated`) — so an installed
        // unrated first answer keeps its place AND can still be upgraded by a builtin.
        if !(id.starts_with("tt") || id.starts_with("tmdb:")) {
            return (first, rated);
        }
        let (fallback_first, fallback_rated) = first_and_rated_in(fallback_set(), type_, id, &mut seen);
        match first {
            Some(first) => (Some(first), fallback_rated),
            None => {
                if fallback_first.is_some() {
                    log_fallback_once(type_, id);
                }
                (fallback_first, fallback_rated)
            }
        }
    }
    fn poster(&self, id: &str, original: Option<&str>) -> Option<String> {
        if id.strip_prefix("tt").is_some_and(|digits| digits.len() >= 7 && digits.bytes().all(|b| b.is_ascii_digit())) {
            Some(postersplus_portrait_imdb_url(id))
        } else { original.map(str::to_string) }
    }
    fn streams(&self, type_: &str, id: &str, deadline: Duration, on_batch: &mut dyn FnMut(&[Stream])) -> Vec<Stream> {
        self.snapshot().streams(type_, id, deadline, on_batch)
    }
    fn subtitles(&self, type_: &str, id: &str) -> Vec<Subtitle> {
        self.snapshot().subtitles(type_, id)
    }
    fn streams_fetch(
        &self,
        type_: &str,
        id: &str,
        deadline: Duration,
        on_batch: &mut dyn FnMut(&[Stream]),
    ) -> Fetch<Stream> {
        self.snapshot().streams_reported(type_, id, deadline, on_batch)
    }
    fn subtitles_fetch(&self, type_: &str, id: &str) -> Fetch<Subtitle> {
        self.snapshot().subtitles_reported(type_, id)
    }
    /// The **builtin** OpenSubtitles v3 addon, independent of the user's installed set: the
    /// automatic lane above already reads that set, so searching there again would only repeat it.
    fn search_subtitles(&self, type_: &str, id: &str) -> Option<Vec<Subtitle>> {
        plx_stremio::addons::opensubtitles_candidates(type_, id, Duration::from_secs(10))
    }
}

#[cfg(test)]
mod poster_tests {
    use super::*;
    #[test]
    fn postersplus_applies_to_titles_from_other_catalogs() {
        let backend = AddonBackend::new(plx_stremio::addons::AddonSet::defaults());
        let p = backend.poster("tt0133093", Some("https://example.invalid/original.jpg")).unwrap();
        assert_eq!(
            p,
            format!("https://postersplus.cc/poster?imdb_id=tt0133093&{POSTERSPLUS_PORTRAIT_PARAMS}"),
            "the IMDb form is a pure string build on the public instance's pinned parameters"
        );
        assert_eq!(backend.poster("tmdb:123", Some("original")), Some("original".into()));
        assert_eq!(backend.poster("tt123?credential", Some("original")), Some("original".into()));
    }

    /// The parameter sets themselves, pinned literally: the builder tests interpolate the
    /// consts, so a typo'd parameter name or drifted value would pass them unnoticed.
    #[test]
    fn the_parameter_sets_are_pinned_literally() {
        assert_eq!(
            POSTERSPLUS_PORTRAIT_PARAMS,
            "primary_client=stremio_tv_nuvio&top_gradient=off&bottom_gradient=custom&bottom_gradient_height=0.30&bottom_gradient_opacity=0.75&top_vignette_sash_only=false&vignette_poster_color_top=true&vignette_poster_color_bottom=true&vignette_color_local=false&sash_mode=hidden&landscape_sash_mode=sash&badge_pos=top_left&fallback_to_imdb=true&rating_display_mode=2&numeric_score_y_offset=0.94&numeric_score_font_size_ratio=0.078&movie_weights=letterboxd:.99,trakt:.01&tv_weights=trakt:.8,tomatoes:.2&logo_priority=original_native&fallback_bg_style=photoreal&logo_bottom_ratio=0.13&logo_shadow=strong&landscape_sash_priority=default2,premiere@24,cancelled@25,ended@26,physical@27&badge_display_mode=0&vignette_color_style=muted&vignette_color_blur=0.10&vignette_color_lightness=0.95&vignette_color_saturation=1.4"
        );
        assert_eq!(
            POSTERSPLUS_LANDSCAPE_PARAMS,
            "movie_weights=tomatoes:1&tv_weights=tomatoes:1&landscape_sash_mode=hidden&landscape_info_scale=1.625&landscape_hide_genre=true&landscape_hide_year=true&landscape_hide_rating=true&landscape_bottom_gradient=custom&landscape_bottom_gradient_height=0.30&landscape_bottom_gradient_opacity=0.75&landscape_vignette_poster_color_bottom=true&landscape_vignette_color_blur=0.10&landscape_vignette_color_lightness=0.95&landscape_vignette_color_saturation=1.4&landscape_vignette_color_style=muted"
        );
    }

    #[test]
    fn postersplus_url_builders_pin_both_shapes() {
        assert_eq!(
            postersplus_portrait_tmdb_url("movie", "603"),
            format!("https://postersplus.cc/poster?tmdb_id=603&type=movie&{POSTERSPLUS_PORTRAIT_PARAMS}")
        );
        assert_eq!(
            postersplus_landscape_url("movie", "tmdb:603"),
            format!("https://postersplus.cc/poster?tmdb_id=603&type=movie&shape=landscape&{POSTERSPLUS_LANDSCAPE_PARAMS}")
        );
        assert_eq!(
            postersplus_landscape_url("series", "tt0903747"),
            format!("https://postersplus.cc/poster?imdb_id=tt0903747&type=series&shape=landscape&{POSTERSPLUS_LANDSCAPE_PARAMS}")
        );
        assert_eq!(
            postersplus_landscape_url("series", "kitsu:7442"),
            format!("https://postersplus.cc/poster?stremio_id=kitsu:7442&type=series&shape=landscape&{POSTERSPLUS_LANDSCAPE_PARAMS}"),
            "an id in neither namespace rides as the raw Stremio id PostersPlus unwraps"
        );
    }
}

#[cfg(test)]
mod override_tests {
    use super::*;

    fn overrides(pairs: &[(&str, bool)]) -> serde_json::Map<String, serde_json::Value> {
        pairs.iter().map(|(k, v)| (k.to_string(), serde_json::Value::Bool(*v))).collect()
    }

    /// The durable set says enabled; the prefs saved by Settings say off. A boot must flip it,
    /// and a second install of the same override must report no change so warm caches survive.
    #[test]
    fn saved_disable_is_applied_once() {
        let mut set = plx_stremio::addons::AddonSet::defaults();
        let saved = overrides(&[(plx_stremio::addons::CINEMETA_URL, false)]);
        assert!(!set.addons[0].disabled);
        assert!(apply_addon_overrides(&mut set, &saved));
        assert!(set.addons[0].disabled);
        assert!(!apply_addon_overrides(&mut set, &saved));
    }

    /// Unknown keys and non-boolean values are never a reason to disable an addon or to drop a
    /// warm cache.
    #[test]
    fn unknown_and_malformed_overrides_are_ignored() {
        let mut set = plx_stremio::addons::AddonSet::defaults();
        let unknown = overrides(&[("https://unknown.example/manifest.json", false)]);
        let mut malformed = overrides(&[(plx_stremio::addons::OPENSUBTITLES_URL, true)]);
        malformed.insert(
            plx_stremio::addons::OPENSUBTITLES_URL.into(),
            serde_json::Value::String("false".into()),
        );
        assert!(!apply_addon_overrides(&mut set, &unknown));
        assert!(!apply_addon_overrides(&mut set, &malformed));
        assert!(set.addons.iter().all(|a| !a.disabled));
    }

    #[test]
    fn the_backend_installs_the_overridden_set() {
        let backend = AddonBackend::new(plx_stremio::addons::AddonSet::defaults());
        let saved = overrides(&[(plx_stremio::addons::OPENSUBTITLES_URL, false)]);
        assert!(backend.apply_enabled_overrides(&saved));
        assert!(backend.snapshot().addons[1].disabled);
        assert!(!backend.apply_enabled_overrides(&saved));
    }

    /// The fallback's whole routing rule, without a network call: a `tt…` id is asked of Cinemeta
    /// first (baked manifest, no `/find` needed), and a `tmdb:…` id never is — Cinemeta answers
    /// 404 there, so Nuvio Catalog is the first candidate.
    #[test]
    fn the_fallback_routes_tt_to_cinemeta_and_tmdb_ids_to_nuvio_catalog() {
        let set = fallback_set();
        let first = |type_: &str, id: &str| {
            set.meta_candidates(type_, id)
                .first()
                .map(|(index, _)| set.addons[*index].manifest.id.clone())
        };
        assert_eq!(first("movie", "tt0133093").as_deref(), Some("com.linvo.cinemeta"));
        assert_eq!(first("series", "tt0944947").as_deref(), Some("com.linvo.cinemeta"));
        assert_eq!(first("movie", "tmdb:603").as_deref(), Some("com.nuvio.tmdb.catalogs"));
        assert!(
            set.meta_candidates("movie", "tmdb:603")
                .iter()
                .all(|(index, _)| set.addons[*index].manifest.id != "com.linvo.cinemeta"),
            "Cinemeta declares `tt` only and must not be a `tmdb:` candidate"
        );
        // The fallback is a meta lookup, never a browse surface: an empty installed set still has
        // no Home shelves, because `catalogs()` reads only the set the account installed.
        let backend = AddonBackend::new(plx_stremio::addons::AddonSet::default());
        assert!(backend.all_catalogs().is_empty());
    }

    /// Search has the same hole as a detail read: an install whose catalogs declare no `search`
    /// extra (Global Catalogs declares none of its 56) would answer every query with nothing. The
    /// fallback is what makes Search work there, and it is Cinemeta's two `top` catalogs.
    #[test]
    fn an_install_without_a_search_catalog_still_has_the_fallback() {
        let installed = plx_stremio::addons::AddonSet::default();
        assert!(installed.search_catalogs().is_empty());
        let fallback = fallback_set();
        let cats = fallback.search_catalogs();
        assert!(
            cats.iter().any(|c| c.decl.type_ == "movie") && cats.iter().any(|c| c.decl.type_ == "series"),
            "the fallback searches both kinds: {:?}",
            cats.iter().map(|c| (c.decl.type_.clone(), c.decl.id.clone())).collect::<Vec<_>>()
        );
        assert!(
            cats.iter().all(|c| fallback.addons[c.addon].manifest.id == "com.linvo.cinemeta"),
            "Cinemeta's `top` catalogs are the search fallback"
        );
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    /// A snapshot is a pointer copy of the shared set: two snapshots are the same
    /// allocation until `replace` installs a new one, and a held snapshot keeps
    /// answering for the set it captured after a replace.
    #[test]
    fn snapshots_share_one_allocation_until_replaced() {
        let backend = AddonBackend::new(plx_stremio::addons::AddonSet::defaults());
        let one = backend.snapshot();
        let two = backend.snapshot();
        assert!(Arc::ptr_eq(&one, &two), "a snapshot must not deep-clone the set");
        let mut set = (*backend.snapshot()).clone();
        set.addons[0].disabled = true;
        backend.replace(set);
        let three = backend.snapshot();
        assert!(!Arc::ptr_eq(&one, &three), "replace installs a new allocation");
        assert!(Arc::ptr_eq(&three, &backend.snapshot()));
        assert!(!one.addons[0].disabled, "the held snapshot keeps the set it captured");
        assert!(three.addons[0].disabled, "install/remove/refresh is reflected after replace");
    }
}

#[cfg(test)]
mod rated_meta_tests {
    use super::*;

    /// **A Cinemeta-only install still has a rating source.** The installed set has no certificate
    /// for an `tt…` id, so the rating comes from the baked providers — Nuvio Catalog is the one
    /// that sends TMDB's `ageRating`. If this candidate list loses it, every Age rating line goes
    /// blank on a metadata-only install.
    #[test]
    fn the_fallback_set_offers_nuvio_catalog_for_a_tt_id() {
        let ids: Vec<&str> = fallback_set()
            .meta_candidates("movie", "tt0133093")
            .into_iter()
            .map(|(i, _)| fallback_set().addons[i].manifest.id.as_str())
            .collect();
        assert!(
            ids.contains(&"com.nuvio.tmdb.catalogs"),
            "the baked Nuvio Catalog is a meta candidate: {ids:?}"
        );
    }

    /// **One provider, one call per pass**: the installed walk and the baked fallback walk
    /// share the tried set, so an install that already has Cinemeta asks it once and then
    /// Nuvio Catalog — the old pass downloaded Cinemeta's unrated answer twice. The filtered
    /// candidate list is exactly the list `meta_from` is called on, in order, so counting
    /// the kept candidates' providers counts the pass's requests per provider. Distinct
    /// providers (different manifest id AND URL) are each still asked, and a provider
    /// repeated inside one set is asked once. The routing order (Cinemeta before Nuvio
    /// Catalog for a `tt…` id) is the pinned fallback test's, unchanged.
    #[test]
    fn a_provider_is_asked_once_across_the_installed_and_fallback_walks() {
        use plx_stremio::addons::AddonSet;
        let manifest_ids = |set: &AddonSet, cands: &[(usize, String)]| -> Vec<String> {
            cands.iter().map(|(i, _)| set.addons[*i].manifest.id.clone()).collect()
        };

        // Cinemeta installed, then the baked fallback would re-offer it: skipped there,
        // Nuvio Catalog kept — exactly one Cinemeta call in the whole pass.
        let installed = AddonSet { addons: vec![plx_stremio::addons::builtin_cinemeta()] };
        let mut seen = Vec::new();
        let cands = dedup_candidates(&installed, "movie", "tt0133093", &mut seen);
        assert_eq!(manifest_ids(&installed, &cands), ["com.linvo.cinemeta"]);
        let fb = dedup_candidates(fallback_set(), "movie", "tt0133093", &mut seen);
        assert_eq!(
            manifest_ids(fallback_set(), &fb),
            ["com.nuvio.tmdb.catalogs"],
            "the baked Cinemeta is not re-asked; Nuvio Catalog still is"
        );

        // A distinct second addon (different id and URL) is still asked, in the installed
        // walk and again as the baked Nuvio Catalog in the fallback walk.
        let mut other = plx_stremio::addons::builtin_nuvio_catalog();
        other.transport_url = "https://other.example".into();
        other.manifest.id = "com.example.other".into();
        let installed = AddonSet { addons: vec![plx_stremio::addons::builtin_cinemeta(), other] };
        let mut seen = Vec::new();
        let cands = dedup_candidates(&installed, "movie", "tt0133093", &mut seen);
        assert_eq!(manifest_ids(&installed, &cands), ["com.linvo.cinemeta", "com.example.other"]);
        let fb = dedup_candidates(fallback_set(), "movie", "tt0133093", &mut seen);
        assert_eq!(manifest_ids(fallback_set(), &fb), ["com.nuvio.tmdb.catalogs"]);

        // The same provider twice inside one set: asked once.
        let dup = AddonSet {
            addons: vec![plx_stremio::addons::builtin_cinemeta(), plx_stremio::addons::builtin_cinemeta()],
        };
        let mut seen = Vec::new();
        let cands = dedup_candidates(&dup, "movie", "tt0133093", &mut seen);
        assert_eq!(manifest_ids(&dup, &cands), ["com.linvo.cinemeta"]);

        // Duplicates present by manifest id alone (a mirror URL under the same id) and by
        // canonical URL alone (the old Cinemeta host, or a forked id on the same URL) are
        // both recognized as the baked Cinemeta and not re-asked.
        for twin in [
            {
                let mut a = plx_stremio::addons::builtin_cinemeta();
                a.transport_url = "https://mirror.example".into();
                a
            },
            {
                let mut a = plx_stremio::addons::builtin_cinemeta();
                a.transport_url = "https://cinemeta-v3.strem.io".into();
                a
            },
            {
                let mut a = plx_stremio::addons::builtin_cinemeta();
                a.manifest.id = "com.example.cinemeta-fork".into();
                a
            },
        ] {
            let installed = AddonSet { addons: vec![twin] };
            let mut seen = Vec::new();
            let _ = dedup_candidates(&installed, "movie", "tt0133093", &mut seen);
            let fb = dedup_candidates(fallback_set(), "movie", "tt0133093", &mut seen);
            assert_eq!(
                manifest_ids(fallback_set(), &fb),
                ["com.nuvio.tmdb.catalogs"],
                "the installed twin already counts as the baked Cinemeta"
            );
        }
    }

    fn rated_meta_of(runtime: Option<&str>, cert: Option<&str>, provider: &str) -> Meta {
        Meta {
            id: "tt1".into(),
            runtime: runtime.map(str::to_string),
            certification: cert.map(str::to_string),
            provider: Some(provider.into()),
            ..Default::default()
        }
    }

    /// **One pass, both answers**: an unrated first candidate and a rated later one are
    /// collected in a single walk that stops at the rated answer — the candidates after
    /// it are never asked (the old second walk re-downloaded the ones before it).
    #[test]
    fn one_walk_collects_the_first_and_the_first_rated_answer() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asked = AtomicUsize::new(0);
        let candidates = [
            None,
            Some(rated_meta_of(Some("136 min"), None, "cinemeta")),
            Some(rated_meta_of(Some("140 min"), Some("R"), "nuvio")),
            Some(rated_meta_of(Some("150 min"), Some("PG"), "never-asked")),
        ];
        let (first, rated) = first_and_rated_from(candidates.iter().cloned().map(|c| {
            asked.fetch_add(1, Ordering::SeqCst);
            c
        }));
        assert_eq!(first.unwrap().provider.as_deref(), Some("cinemeta"));
        assert_eq!(rated.unwrap().provider.as_deref(), Some("nuvio"));
        assert_eq!(asked.load(Ordering::SeqCst), 3, "the walk stops at the first rated answer");
    }

    /// A rated first answer is both answers, and nothing after it is asked; an all-unrated
    /// walk yields the first answer and no rated one (the unrated result is unchanged).
    #[test]
    fn a_rated_first_answer_ends_the_walk_and_unrated_stays_unrated() {
        let (first, rated) = first_and_rated_from([
            Some(rated_meta_of(None, Some("PG-13"), "first")),
            Some(rated_meta_of(None, Some("R"), "second")),
        ]);
        assert_eq!(first.as_ref().unwrap().provider.as_deref(), Some("first"));
        assert_eq!(rated.as_ref().unwrap().provider.as_deref(), Some("first"));

        let (first, rated) = first_and_rated_from([
            None,
            Some(rated_meta_of(Some("90 min"), None, "only")),
        ]);
        assert_eq!(first.unwrap().provider.as_deref(), Some("only"));
        assert!(rated.is_none());
    }

    /// Network check, run by hand (`PLX_LIVE_NETWORK=1 cargo test -p plx_pmsshim --lib rated_meta -- --ignored`),
    /// never in CI: the endpoint is public and needs no account. Without the env
    /// prerequisite it panics by name rather than passing silently (or failing
    /// obscurely offline), so an `--ignored` run is never vacuous evidence.
    #[test]
    #[ignore = "needs live network to the public fallback addons; set PLX_LIVE_NETWORK=1"]
    fn live_fallback_answers_a_rating() {
        assert_eq!(
            std::env::var("PLX_LIVE_NETWORK").as_deref(),
            Ok("1"),
            "missing prerequisite: PLX_LIVE_NETWORK=1 (live network access to the public Cinemeta/Nuvio Catalog fallback addons)"
        );
        let meta = rated_meta(fallback_set(), "movie", "tt0133093", &mut Vec::new())
            .expect("missing prerequisite: live network access to the public Cinemeta/Nuvio Catalog fallback addons returned no rated meta");
        assert!(meta.certification.as_deref().is_some_and(|c| !c.trim().is_empty()));
    }
}
