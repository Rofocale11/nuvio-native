use std::{fmt::Write, sync::Arc, time::Duration};

use futures::{StreamExt, stream};
use seedpipe_engine::{
    DEFAULT_PREBUFFER_SECS, Engine, Entry, Id20, StreamHealth, TorrentCategory, TorrentDetails,
    TorrentHandle,
};
use tokio::sync::{Semaphore, watch};

use super::icons::{self, MAGNET_ICON};

const SLOW_WARNING: &str = "Connection too slow for smooth playback";
const NO_PEERS_WARNING: &str =
    "No peers found yet, so nothing is downloading. Check the DHT and port settings.";
/// The same warning for the compact Now streaming rows.
const NO_PEERS_SHORT: &str = "No peers yet, so nothing downloads.";
/// How long a stream may go without peers or data before the console warns.
const NO_PEERS_AFTER: Duration = Duration::from_secs(15);

/// Whether a stream open for `age` has had no peers and no download: worth a
/// warning rather than a neutral 0%.
pub(super) fn no_peers(peers: usize, download_bps: u64, age: Duration) -> bool {
    peers == 0 && download_bps == 0 && age >= NO_PEERS_AFTER
}

/// [`no_peers`] for the prebuffer session warming `file` of a loaded torrent.
pub(super) fn prebuffer_without_peers(engine: &Engine, hash: &Id20, file: u32) -> bool {
    let Some(torrent) = engine.get(hash) else {
        return false;
    };
    let status = torrent.status();
    status.streams.iter().any(|stream| {
        stream.prebuffer
            && stream.file.0 == file
            && no_peers(status.peers, stream.download_bps, stream.age)
    })
}
const EMPTY_PLAYBACK: &str = r#"<div id="playback" data-streams-idle></div>"#;

pub(super) struct Snapshot {
    pub library: Arc<Library>,
    /// Bumped when a card's search text or category may have changed, so the
    /// page rechecks its filters.
    pub library_revision: u64,
    pub playback: String,
    /// The [`access_requests`].
    pub access: String,
}

impl Snapshot {
    pub fn initial(engine: &Engine) -> Self {
        Self {
            library: Arc::new(library(engine, &Adding::default())),
            library_revision: 0,
            playback: EMPTY_PLAYBACK.to_owned(),
            access: access_requests(None),
        }
    }
}

/// The library as it is now, rendered without the sampler's card cache.
pub(super) fn library(engine: &Engine, adding: &Adding) -> Library {
    Cards::default().render(engine, adding).0
}

/// Most magnet adds the console shows while their metadata is fetched.
const ADDING_SHOWN: usize = 16;
/// How long a magnet whose metadata never came stays on the page, saying so.
const ADD_FAILED_SHOWN: Duration = Duration::from_secs(60);

/// Magnets added from the console whose metadata is still being fetched, shown
/// as placeholder cards until the torrent registers. One the engine gave up on
/// says so for [`ADD_FAILED_SHOWN`], then goes.
#[derive(Default)]
pub(super) struct Adding(std::sync::Mutex<Vec<PendingAdd>>);

struct PendingAdd {
    hash: Id20,
    name: String,
    failed: Option<std::time::Instant>,
}

impl Adding {
    /// Show `hash` as being added (once), under the magnet's name if it has one.
    pub fn insert(&self, hash: Id20, name: Option<String>) {
        let mut pending = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.retain(|add| add.hash != hash);
        if pending.len() >= ADDING_SHOWN {
            pending.remove(0);
        }
        let name = name.unwrap_or_else(|| format!("Torrent {}…", &hash.as_string()[..8]));
        pending.push(PendingAdd {
            hash,
            name,
            failed: None,
        });
    }

    /// Placeholder cards, newest first. Adds that registered, and failures
    /// shown long enough, are forgotten.
    fn cards(&self, engine: &Engine) -> Vec<Item> {
        let mut pending = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.is_empty() {
            return Vec::new();
        }
        let now = std::time::Instant::now();
        pending.retain_mut(|add| {
            if engine.entry(&add.hash).is_some() {
                return false;
            }
            if add.failed.is_none() && !engine.is_resolving(&add.hash) {
                add.failed = Some(now);
            }
            add.failed
                .is_none_or(|at| now.duration_since(at) < ADD_FAILED_SHOWN)
        });
        pending
            .iter()
            .rev()
            .map(|add| Item {
                id: format!("adding-{}", add.hash.as_string()),
                html: adding_card(add.hash, &add.name, add.failed.is_some()),
                added: 0,
                name: String::new(),
                size: 0,
            })
            .collect()
    }
}

/// A placeholder card for a magnet being added (or that could not be).
fn adding_card(hash: Id20, name: &str, failed: bool) -> String {
    let (cover, state) = if failed {
        (
            format!(
                r#"<span class="text-error">{}</span>"#,
                icons::icon(icons::ALERT, 20, false)
            ),
            r#"<p role="alert" class="text-xs text-error">Could not get its details from peers. Add it again later, or upload the .torrent file.</p>"#,
        )
    } else {
        (
            r#"<span class="loading loading-spinner loading-sm"></span>"#.to_owned(),
            r#"<p role="status" class="text-xs text-base-content/75">Fetching details from peers…</p>"#,
        )
    };
    format!(
        r#"<li id="adding-{}" class="flex items-center gap-3 rounded-box border border-dashed border-base-content/25 bg-base-100 p-2 sm:flex-col sm:items-stretch sm:gap-2">
  <div class="flex aspect-[2/3] w-14 shrink-0 items-center justify-center rounded-field bg-base-200 sm:w-full sm:aspect-[4/3] sm:rounded-box" aria-hidden="true">{cover}</div>
  <div class="min-w-0 flex-1"><p class="truncate font-semibold" translate="no">{}</p>{state}</div>
</li>"#,
        hash.as_string(),
        escape(name)
    )
}

/// The library is sampled every this many playback samples (seconds): card
/// statuses (seeders, asleep) need not be as fresh as stream statistics.
const LIBRARY_EVERY: u32 = 2;

pub(super) async fn sample(
    engine: Engine,
    snapshots: watch::Sender<Arc<Snapshot>>,
    viewers: Arc<Semaphore>,
    sampling: Arc<std::sync::atomic::AtomicBool>,
    adding: Arc<Adding>,
    requests: Option<Arc<crate::AccessRequests>>,
) {
    use std::sync::atomic::Ordering;
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cards = Cards::default();
    let mut tick = 0_u32;
    loop {
        tokio::select! {
            () = snapshots.closed() => break,
            _ = interval.tick() => {}
        }
        if viewers.available_permits() == super::MAX_VIEWERS {
            // Nobody watches: render everything afresh for the next viewer.
            tick = 0;
            sampling.store(false, Ordering::Release);
            continue;
        }
        let library = tick
            .is_multiple_of(LIBRARY_EVERY)
            .then(|| cards.render(&engine, &adding));
        tick = tick.wrapping_add(1);
        let playback = playback(&engine).await;
        let access = access_requests(requests.as_deref());
        // A viewer that came while this idled waits for this sample (events in
        // mod.rs), changed or not. Set before it is sent: a viewer that sees
        // `sampling` takes the snapshot as it is and gets this one next.
        let woke = !sampling.swap(true, Ordering::AcqRel);
        snapshots.send_if_modified(|previous| {
            let library = library.filter(|(library, _)| *library != *previous.library);
            if library.is_none() && previous.playback == playback && previous.access == access {
                return woke;
            }
            let revision = previous.library_revision
                + u64::from(library.as_ref().is_some_and(|(_, rebuilt)| *rebuilt));
            let library = match library {
                Some((library, _)) => Arc::new(library),
                None => previous.library.clone(),
            };
            *previous = Arc::new(Snapshot {
                library,
                library_revision: revision,
                playback,
                access,
            });
            true
        });
    }
}

pub(super) fn add_form() -> String {
    include_str!("assets/add.html").replace("{{categories}}", &category_options(None))
}

fn category_options(selected: Option<TorrentCategory>) -> String {
    let mut options = String::new();
    for category in TorrentCategory::OPTIONS {
        let selected = if selected == Some(category) {
            " selected"
        } else {
            ""
        };
        let _ = write!(
            options,
            r#"<option value="{}"{selected}>{}</option>"#,
            category.as_str(),
            category.label()
        );
    }
    options
}

/// The library's category chips: radios bound to `$_category`, all visible,
/// with "All" first. Labels match the Add and Edit menus (singular).
fn category_filters() -> String {
    const CHIP: &str = "btn btn-sm border-base-300 bg-base-100 font-medium checked:border-neutral checked:bg-neutral checked:text-neutral-content dark:checked:border-base-content dark:checked:bg-base-content dark:checked:text-base-100 touch:h-11 touch:px-4";
    let mut chips = format!(
        r#"<input class="{CHIP}" type="radio" name="category-filter" value="" aria-label="All" data-bind="_category">"#
    );
    for category in TorrentCategory::OPTIONS
        .into_iter()
        .filter(|category| *category != TorrentCategory::None)
        .chain([TorrentCategory::None])
    {
        let _ = write!(
            chips,
            r#"<input class="{CHIP}" type="radio" name="category-filter" value="{}" aria-label="{}" data-bind="_category">"#,
            category.as_str(),
            category.label()
        );
    }
    chips
}

/// Why the last sign-in failed, for [`login`].
#[derive(Clone, Copy)]
pub(super) enum SignInError {
    Token,
    Code,
    Busy,
}

/// The sign-in page, with the pairing-code form when `pairing` is on.
pub(super) fn login(error: Option<SignInError>, pairing: bool) -> String {
    let error = match error {
        None => String::new(),
        Some(SignInError::Token) => message("The management token was rejected.", true),
        Some(SignInError::Code) => message(
            "The pairing code was rejected: it is wrong, used or expired. Run seedpipe pair for a new one.",
            true,
        ),
        Some(SignInError::Busy) => message(
            "Too many sign-in attempts from this device. Wait a moment and try again.",
            true,
        ),
    };
    let pairing = if pairing {
        include_str!("assets/pair-form.html")
    } else {
        ""
    };
    include_str!("assets/login.html")
        .replace("{{icon}}", &super::asset_url("seedpipe-icon.svg"))
        .replace("{{css}}", &super::asset_url("app.css"))
        .replace("{{login}}", &super::asset_url("login.js"))
        .replace("{{pairing}}", pairing)
        .replace("{{language}}", language_menu())
        .replace("{{error}}", &error)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Torrents,
    Settings,
}

impl Page {
    fn label(self) -> &'static str {
        match self {
            Self::Torrents => "Library",
            Self::Settings => "Settings",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Torrents => "/ui",
            Self::Settings => "/ui/settings",
        }
    }
}

/// Native names stay readable even if the current language is unfamiliar.
fn language_menu() -> &'static str {
    static MENU: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    MENU.get_or_init(|| {
        let mut menu = String::from(r#"<details class="dropdown dropdown-end" id="language-menu"><summary class="btn btn-sm btn-ghost list-none">Language</summary><ul class="menu dropdown-content sp-menu" translate="no">"#);
        for &lang in crate::Lang::ALL {
            let code = lang.code();
            let _ = write!(menu, r#"<li><a href="/ui/lang?lang={code}" lang="{code}">{}</a></li>"#, escape(lang.name()));
        }
        menu.push_str("</ul></details>");
        menu
    })
}

/// This build for the console's footer, HTML-escaped: "0.1.0 (3f2a9c1d0b7e 2027-01-15)".
fn build_line() -> &'static str {
    static LINE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LINE.get_or_init(|| escape(&seedpipe_types::build::describe()))
}

pub(super) fn layout(page: Page, show_logout: bool, body: &str) -> String {
    layout_with(page, show_logout, body, "")
}

/// [`layout`] with `script` (tags) before Datastar's, which may call it.
fn layout_with(page: Page, show_logout: bool, body: &str, script: &str) -> String {
    let logout = if show_logout {
        r#"<form action="/ui/sign-out" method="post"><button class="btn btn-sm btn-ghost" type="submit">Sign out</button></form>"#
    } else {
        ""
    };
    let mut navigation = String::new();
    for item in [Page::Torrents, Page::Settings] {
        let (class, current) = if item == page {
            (
                "menu-active dark:inset-ring dark:inset-ring-base-content/45",
                r#" aria-current="page""#,
            )
        } else {
            ("", "")
        };
        let _ = write!(
            navigation,
            r#"<li><a class="{class}" href="{}"{current}>{}</a></li>"#,
            item.path(),
            item.label()
        );
    }
    // The API docs page is its own (`/api/docs`, the `api-docs` feature).
    if cfg!(feature = "api-docs") {
        navigation.push_str(r#"<li><a href="/api/docs">API reference</a></li>"#);
    }
    let script = format!(
        r#"{script}<script type="module" src="{}"></script>"#,
        super::asset_url("datastar.js")
    );
    include_str!("assets/layout.html")
        .replace("{{icon}}", &super::asset_url("seedpipe-icon.svg"))
        .replace("{{css}}", &super::asset_url("app.css"))
        .replace("{{login}}", &super::asset_url("login.js"))
        .replace("{{title}}", page.label())
        .replace("{{script}}", &script)
        .replace("{{sprite}}", icons::sprite())
        .replace("{{navigation}}", &navigation)
        .replace("{{language}}", language_menu())
        .replace("{{logout}}", logout)
        .replace("{{version}}", build_line())
        .replace("{{body}}", body)
}

/// The library page, its list in `sort` order.
/// The library page. `notice` is the [`update_notice`], or empty; `access`
/// the [`access_requests`].
pub(super) fn page(
    show_logout: bool,
    library: &str,
    playback: &str,
    sort: Sort,
    notice: &str,
    access: &str,
) -> String {
    let body = include_str!("assets/index.html")
        .replace("{{access}}", access)
        .replace("{{update}}", notice)
        .replace("{{click}}", CLICK)
        .replace("{{sorts}}", &sort_options(sort))
        .replace("{{sort}}", sort.as_str())
        .replace("{{events}}", super::EVENTS)
        .replace("{{add-form}}", &add_form())
        .replace("{{categories}}", &category_filters())
        .replace("{{playback}}", playback)
        .replace("{{library}}", library);
    // Only the library page runs console.js; its Datastar expressions call it,
    // so it comes first.
    let script = format!(
        r#"<script src="{}" defer></script>{}"#,
        super::asset_url("console.js"),
        posters_script()
    );
    layout_with(Page::Torrents, show_logout, &body, &script)
}

/// Where the console keeps the version whose notice was dismissed.
const UPDATE_DISMISSED: &str = "seedpipe-update-dismissed";

/// The library page's notice of a newer release, or nothing. It starts
/// hidden and shows once the page's script finds it not dismissed, so a
/// dismissed notice never flashes; dismissed, it stays hidden in that browser
/// until a later release is out.
pub(super) fn update_notice(release: Option<&crate::update::Release>) -> String {
    let Some(release) = release else {
        return String::new();
    };
    let version = escape(&release.version);
    format!(
        r#"<div id="update-notice" role="status" class="alert alert-info alert-soft hidden" data-version="{version}" data-class:hidden="localStorage.getItem('{UPDATE_DISMISSED}') === el.dataset.version">
  <div><p><span>seedpipe <span class="font-mono" translate="no">{version}</span> is out.</span> <a class="link" href="{url}" target="_blank" rel="noopener noreferrer">What's new</a></p>
  <p class="text-sm">Update it the way you installed it; on the TV, Settings &gt; About &gt; Check for updates installs it or names the file to install.</p></div>
  <button class="btn btn-sm btn-ghost" type="button" data-on:click="const notice = el.closest('[data-version]'); localStorage.setItem('{UPDATE_DISMISSED}', notice.dataset.version); notice.remove()">Dismiss</button>
</div>"#,
        url = escape(&release.url),
    )
}

/// The apps asking for access, each with the number it shows and the two
/// answers; an empty element, for live updates to fill, when none asks. A
/// request names itself, so everything in it is escaped, and nothing in it
/// changes with time: the element is redrawn only when requests come or go.
pub(super) fn access_requests(access: Option<&crate::AccessRequests>) -> String {
    let mut out =
        r#"<div id="access-requests" class="flex flex-col gap-3 empty:hidden">"#.to_owned();
    for app in access.into_iter().flat_map(|access| access.waiting()) {
        let from: Vec<&str> = [app.address.as_deref(), app.origin.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        let network = if app.opens_network {
            r#"<p class="text-sm">This also turns on Control from network: any device on this network that has the token can then manage seedpipe. The token travels unencrypted, so allow it only on a network you trust.</p>"#
        } else {
            ""
        };
        let _ = write!(
            out,
            r#"<div id="access-{id}" role="alert" class="alert alert-warning alert-soft">
  <div class="min-w-0"><p class="font-semibold"><span translate="no">{name}</span> <span>asks for access.</span></p>
  <p class="text-sm break-all" translate="no">{from}</p>
  <p class="text-sm"><span>Allow it only if you asked for it and it shows the number</span> <strong class="font-mono text-lg" translate="no">{code}</strong></p>
  <p class="text-sm">It can then manage torrents and settings.</p>{network}</div>
  <div class="flex gap-2"><button class="btn btn-sm btn-ghost" type="button" data-on:click="@post('/ui/access/{id}/deny')">Don't allow</button>
  <button class="btn btn-sm btn-primary" type="button" data-on:click="@post('/ui/access/{id}/allow')">Allow</button></div>
</div>"#,
            id = escape(&app.id),
            name = escape(&app.name),
            from = escape(&from.join(" · ")),
            code = escape(&app.code),
        );
    }
    out.push_str("</div>");
    out
}

pub(super) fn message(text: &str, error: bool) -> String {
    let class = if error {
        "text-sm text-error empty:hidden"
    } else {
        "text-sm text-success empty:hidden"
    };
    format!(
        r#"<p id="message" role="status" class="{class}">{}</p>"#,
        escape(text)
    )
}

pub(super) fn add_error(error: &str) -> String {
    format!(
        r#"<p id="add-message" role="alert" class="text-sm text-error empty:hidden">{}</p>"#,
        escape(error)
    )
}

pub(super) fn dialog_content(title: &str, content: &str) -> String {
    dialog_titled(&escape(title), "", content)
}

/// A dialog headed by a torrent's name, which is not translated.
fn named_dialog(name: &str, content: &str) -> String {
    dialog_titled(&escape(name), r#" translate="no""#, content)
}

fn dialog_titled(title: &str, heading: &str, content: &str) -> String {
    format!(
        r#"
<div id="dialog-content" class="modal-box max-w-xl">
  <div class="flex items-start justify-between gap-3">
    <h2 id="dialog-heading" class="min-w-0 self-center text-lg font-semibold wrap-anywhere"{heading}>{title}</h2>
    <form method="dialog"><button class="btn btn-sm btn-circle btn-ghost touch:size-11" aria-label="Close dialog">✕</button></form>
  </div>
  <div class="mt-4">{content}</div>
</div>"#
    )
}

/// The page's one click handler, on the element that holds the library and
/// the dialogs (WEB-5): it runs what a `data-act` control asks for
/// (`seedpipe.act` in console.js), first opening the torrent dialog with its
/// loading shell when the answer goes there. If the request fails in transit,
/// the shell says so (`$_dialogFailed`) instead of loading forever. Every
/// console request sends nothing twice with `retryMaxCount: 0`, not
/// `retry: 'never'`: since Datastar 1.0.5 `'never'` fails a network error
/// without a `retries-failed` event, and index.html's `datastar-fetch`
/// handler needs that event to report it. A copy
/// that fails (no clipboard on a plain-HTTP LAN address) opens the dialog that
/// shows the text instead.
pub(super) const CLICK: &str = "const a = seedpipe.act(evt); \
    const go = (r) => (r.dialog &amp;&amp; ($_dialogLoading = true, $_dialogFailed = false, $_dialogOpen = true), \
    r.method === 'get' ? @get(r.url, {retryMaxCount: 0}) : r.method === 'delete' ? @delete(r.url, {retryMaxCount: 0}) : @post(r.url, {retryMaxCount: 0})); \
    a &amp;&amp; (a.copy ? a.copy.then((ok) => ok ? (a.inDialog ? ($_copyMessage = a.said) : ($_toast = a.said)) : go(a.fallback)) : go(a))";

/// Solid placeholder colours for torrents without a poster, picked by info hash.
const TINTS: [&str; 8] = [
    "bg-[#3a4a5c]",
    "bg-[#6b7f3a]",
    "bg-[#6e4a3a]",
    "bg-[#2f5a5a]",
    "bg-[#4b3d6b]",
    "bg-[#5d6b4a]",
    "bg-[#6b5a3a]",
    "bg-[#5a2f3e]",
];

/// The poster (`class` sizes it), or a tinted tile with a glyph for the
/// category when there is none (`placeholder` sizes that; the title is next to
/// it already).
fn poster(
    hash: Id20,
    url: Option<&str>,
    category: TorrentCategory,
    class: &str,
    placeholder: &str,
) -> String {
    match url {
        Some(url) => format!(
            r#"<img src="{}" alt="" loading="lazy" referrerpolicy="no-referrer" class="{class} bg-base-300 object-cover">"#,
            escape(url)
        ),
        None => {
            let tint = TINTS[usize::from(hash.as_string().as_bytes()[0]) % TINTS.len()];
            let glyph = match category {
                TorrentCategory::Movie | TorrentCategory::Series => "film",
                TorrentCategory::Music => "music",
                _ => "file",
            };
            format!(
                r#"<div class="{placeholder} {tint}" aria-hidden="true">{}</div>"#,
                icons::glyph_in_hidden(glyph, 32)
            )
        }
    }
}

/// A click handler (Datastar expression) that copies `text` (a JS expression)
/// with `seedpipe.copy` (console.js, which falls back to a hidden field where
/// the page has no clipboard API) and then runs `copied` or `failed`.
pub(super) fn copy_handler(text: &str, copied: &str, failed: &str) -> String {
    format!("seedpipe.copy({text}, el).then((ok) => ok ? ({copied}) : ({failed}))")
}

/// `1:02:03`, or `12:34` under an hour.
pub(super) fn clock(ms: u64) -> String {
    let secs = ms / 1000;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// How far before an estimated resume time playback starts: a byte offset runs
/// ahead of the picture by the player's buffer.
const ESTIMATE_REWIND_MS: u64 = 10_000;

/// Where playback of a file stopped, as the console shows it.
pub(super) struct Stopped {
    /// The resume time, when the player reported one or the duration is known.
    pub at: Option<u64>,
    /// Whether `at` is estimated from the byte offset (shown with `~`).
    pub estimated: bool,
    /// `Stopped at 30:04 of 45:12` (`~30:04` when estimated), or `Watched to
    /// about 40%` from the offset.
    pub text: String,
}

impl Stopped {
    /// Where Resume starts: `at`, a little earlier when it is an estimate.
    pub fn start_ms(&self) -> Option<u64> {
        let at = self.at?;
        Some(if self.estimated {
            at.saturating_sub(ESTIMATE_REWIND_MS)
        } else {
            at
        })
    }

    /// `at` as the console shows it.
    fn clock(&self) -> Option<String> {
        let at = clock(self.at?);
        Some(if self.estimated { format!("~{at}") } else { at })
    }
}

/// What a resume mark shows for a file of `len` bytes: `None` without a mark
/// or when it is not worth resuming ([`seedpipe_engine::Resume::in_progress`]:
/// only the headers or the first minute read), and `Watched` with nothing to
/// resume once it is finished, the same rules as Continue watching.
pub(super) fn stopped(mark: Option<seedpipe_engine::Resume>, len: u64) -> Option<Stopped> {
    let mark = mark?;
    if mark.is_finished(len) {
        return Some(Stopped {
            at: None,
            estimated: false,
            text: "Watched".to_owned(),
        });
    }
    if !mark.in_progress(len) {
        return None;
    }
    let at = mark.time_ms(len);
    let estimated = mark.time_is_estimated(len);
    let tilde = if estimated { "~" } else { "" };
    let text = match (at, mark.duration()) {
        (Some(at), Some(total)) => format!("Stopped at {tilde}{} of {}", clock(at), clock(total)),
        (Some(at), None) => format!("Stopped at {tilde}{}", clock(at)),
        (None, _) if len > 0 => match u128::from(mark.offset) * 100 / u128::from(len) {
            0 => return None,
            percent => format!("Watched to about {}%", percent.min(99)),
        },
        (None, _) => return None,
    };
    Some(Stopped {
        at,
        estimated,
        text,
    })
}

/// The file list, with Resume and Clear for files that stopped part-way (or
/// were watched), a video's subtitles as links (`subtitle_url` gives a
/// subtitle's URL), and `error` under it when the last action on it failed.
pub(super) fn files(
    entry: &Entry,
    record: Option<&seedpipe_engine::TorrentRecord>,
    subtitle_url: &dyn Fn(&crate::Subtitle) -> String,
    error: Option<&str>,
    hls: bool,
) -> String {
    let hash = entry.info_hash().as_string();
    let all = entry.files();
    let mut subtitles = crate::subtitles_of(&all);
    let play_all = play_all(&hash, &all, record, hls);
    // Media files first, in episode order; the rest (.nfo, covers, subtitles)
    // after them under their own heading.
    let mut listed: Vec<(usize, seedpipe_engine::StoredFile, String, bool)> = all
        .into_iter()
        .enumerate()
        .filter(|(_, file)| !file.padding)
        .map(|(index, file)| {
            let path = file.path.join("/");
            let media = file.path.last().is_some_and(|name| crate::is_media(name));
            (index, file, path, media)
        })
        .collect();
    listed.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| crate::natural_cmp(&a.2, &b.2)));
    let mut heading = listed.first().is_some_and(|first| first.3);
    const LIST_OPEN: &str =
        r#"<ul class="flex flex-col divide-y divide-base-300 rounded-box border border-base-300">"#;
    let play_all = if play_all.is_empty() {
        play_all
    } else {
        format!(r#"<p class="mb-3">{play_all}</p>"#)
    };
    let mut html = format!(r#"<div data-ih="{hash}">{play_all}{LIST_OPEN}"#);
    for (index, file, path, media) in listed {
        if heading && !media {
            heading = false;
            let _ = write!(
                html,
                r#"</ul><h3 class="mt-4 pb-2 text-xs font-semibold uppercase tracking-widest text-base-content/75">Other files</h3>{LIST_OPEN}"#
            );
        }
        let name = escape(&path);
        let size = bytes(file.len);
        let stopped = stopped(record.and_then(|r| r.resume_of(index as u32)), file.len);
        let at = stopped.as_ref().and_then(Stopped::start_ms);
        let shown = stopped.as_ref().and_then(Stopped::clock);
        // Watched sticks: shown beside a rewatch in progress, and Forget clears it.
        let watched = record.is_some_and(|r| r.watched_at(index as u32).is_some());
        let progress = match stopped.map(|s| s.text) {
            Some(text) if watched && text != "Watched" => Some(format!("{text} · Watched")),
            None if watched => Some("Watched".to_owned()),
            text => text,
        };
        let subs = std::mem::take(&mut subtitles[index])
            .into_iter()
            .map(|sub| {
                format!(
                    r#"<a class="link" href="{}" target="_blank" rel="noreferrer">{}</a>"#,
                    escape(&subtitle_url(&sub)),
                    escape(&sub.label)
                )
            })
            .collect::<Vec<_>>();
        let subs = if subs.is_empty() {
            String::new()
        } else {
            format!(
                r#"<p class="text-xs text-base-content/70">Subtitles: {}</p>"#,
                subs.join(" · ")
            )
        };
        // Each accessible name starts with the button's visible text (WCAG
        // 2.5.3) and names the file, so a list of episodes reads apart.
        let play = if at.is_some() {
            format!(
                r#"<button class="btn btn-sm btn-ghost" type="button" aria-label="Start over {name}" data-act="play" data-file="{index}">{}Start over</button>"#,
                icons::glyph("again", 16)
            )
        } else {
            format!(
                r#"<button class="btn btn-sm btn-primary" type="button" aria-label="Play {name}" data-act="play" data-file="{index}">{}Play</button>"#,
                icons::glyph("play", 20)
            )
        };
        let resume = at
            .zip(shown)
            .map(|(at, time)| {
                format!(
                    r#"<button class="btn btn-sm btn-primary" type="button" aria-label="Resume {time}, {name}" data-act="play" data-file="{index}" data-start="{at}">{}Resume {time}</button>"#,
                    icons::glyph("play", 20)
                )
            })
            .unwrap_or_default();
        let clear = if progress.is_some() {
            format!(
                r#"<button class="btn btn-sm btn-ghost btn-square" type="button" aria-label="Forget where {name} stopped" title="Forget where it stopped" data-act="forget" data-file="{index}">{}</button>"#,
                icons::glyph("x", 16)
            )
        } else {
            String::new()
        };
        let watch = if media && can_watch_in_browser(&path, hls) {
            let start = at
                .map(|at| format!("&amp;start_ms={at}"))
                .unwrap_or_default();
            format!(
                r#"<a class="btn btn-sm btn-ghost" href="/ui/torrents/{hash}/watch?file={index}{start}" aria-label="Watch in browser: {name}">Watch in browser</a>"#
            )
        } else {
            String::new()
        };
        let progress = progress
            .map(|text| format!(r#" · <span class="text-primary">{text}</span>"#))
            .unwrap_or_default();
        let _ = write!(
            html,
            r#"
<li class="flex flex-wrap items-center gap-x-3 gap-y-2 px-3 py-2">
  <div class="min-w-0 flex-[1_1_14rem]"><p class="wrap-anywhere text-sm font-medium" translate="no">{name}</p><p class="text-xs text-base-content/70">{size}{progress}</p>{subs}</div>
  <div class="flex flex-wrap items-center gap-1">{watch}{resume}{play}{clear}</div>
</li>"#
        );
    }
    html.push_str("</ul></div>");
    if let Some(error) = error {
        let _ = write!(
            html,
            r#"<p role="alert" class="mt-3 text-sm text-error">{}</p>"#,
            escape(error)
        );
    }
    named_dialog(entry.name(), &html)
}

/// The page a "Debug report" download leads to when there is no report.
pub(super) fn debug_unavailable(show_logout: bool, reason: &str) -> String {
    notice(show_logout, "No debug report", reason)
}

pub(super) fn can_watch_in_browser(name: &str, hls: bool) -> bool {
    browser_playable(name) || (hls && hls_candidate(name))
}

/// What "Play all" plays, in the order the file lists show it: the media
/// files the browser plays, in episode order, as `(index, path)`.
pub(super) fn watch_queue(files: &[seedpipe_engine::StoredFile], hls: bool) -> Vec<(u32, String)> {
    crate::media_files_of(files)
        .into_iter()
        .filter(|(_, path)| can_watch_in_browser(path, hls))
        .map(|(index, path)| (index.0, path))
        .collect()
}

/// The file "Play all" moves on to after `file`, if any: `(index, path)`.
pub(super) fn next_in_queue(
    files: &[seedpipe_engine::StoredFile],
    hls: bool,
    file: u32,
) -> Option<(u32, String)> {
    let mut queue = watch_queue(files, hls);
    let at = queue.iter().position(|(index, _)| *index == file)?;
    (at + 1 < queue.len()).then(|| queue.swap_remove(at + 1))
}

/// "Play all", where the browser plays two files or more, starting by the rule
/// of the TV app's main button, among those files: the file stopped part-way
/// most recently, else the one after the last file watched
/// ([`crate::next_up`]), else the first episode or the main feature
/// ([`crate::first_file`]).
fn play_all(
    hash: &str,
    files: &[seedpipe_engine::StoredFile],
    record: Option<&seedpipe_engine::TorrentRecord>,
    hls: bool,
) -> String {
    let queue = watch_queue(files, hls);
    if queue.len() < 2 {
        return String::new();
    }
    let len = |index: u32| files.get(index as usize).map_or(0, |file| file.len);
    let mark = |index: u32| record.and_then(|r| r.resume_of(index));
    let stopped = queue
        .iter()
        .filter_map(|&(i, _)| mark(i).filter(|m| m.in_progress(len(i))).map(|m| (m.at, i)))
        .max();
    let start = stopped.map_or_else(
        || {
            let ordered: Vec<crate::Playable<'_>> = queue
                .iter()
                .map(|(i, path)| crate::Playable {
                    path,
                    len: len(*i),
                    watched: record.is_some_and(|r| r.watched_at(*i).is_some())
                        || mark(*i).is_some_and(|m| m.is_finished(len(*i))),
                })
                .collect();
            let at = crate::next_up(&ordered).or_else(|| crate::first_file(&ordered));
            queue[at.unwrap_or(0)].0
        },
        |(_, i)| i,
    );
    format!(
        r#"<a class="btn btn-sm btn-primary" href="/ui/torrents/{hash}/watch?file={start}&amp;all=1">{}Play all</a>"#,
        icons::glyph("play", 20)
    )
}

pub(super) fn hls_candidate(name: &str) -> bool {
    crate::hls_candidate(name)
}

/// Containers and audio files admitted by the direct browser player.
pub(super) fn browser_playable(name: &str) -> bool {
    const PLAYABLE: [&str; 12] = [
        "mp4", "m4v", "webm", "ogv", "mp3", "m4a", "aac", "oga", "ogg", "opus", "flac", "wav",
    ];
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| PLAYABLE.iter().any(|known| ext.eq_ignore_ascii_case(known)))
}

/// Whether `name` is audio (the in-browser player is an `<audio>` then).
/// Not `.ogg`, which is often Theora video; a `<video>` plays Ogg audio too.
fn audio_only(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        ["mp3", "m4a", "aac", "oga", "opus", "flac", "wav"]
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
    })
}

/// A page with a heading and a sentence, and the way back to the library.
pub(super) fn notice(show_logout: bool, heading: &str, reason: &str) -> String {
    let body = format!(
        r#"<main id="main" class="mx-auto flex max-w-6xl flex-col gap-4 px-4 py-5 sm:px-6 sm:py-8">
  <h1 class="text-3xl font-bold tracking-tight">{}</h1>
  <p>{}</p>
  <p><a class="btn btn-primary" href="/ui">Back to the library</a></p>
</main>"#,
        escape(heading),
        escape(reason)
    );
    layout(Page::Torrents, show_logout, &body)
}

/// `YYYY-MM-DD` (UTC) of Unix seconds `secs`.
pub(super) fn date(secs: u64) -> String {
    // Howard Hinnant's days-to-civil.
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// What the detail page shows of a torrent.
pub(super) struct Detail<'a> {
    pub hls: bool,
    pub entry: &'a Entry,
    pub record: Option<&'a seedpipe_engine::TorrentRecord>,
    /// When it was added (Unix seconds).
    pub added: u64,
    /// A file's playback link (`None`: the playlist), absolute, signed.
    pub link: &'a dyn Fn(Option<u32>) -> Option<String>,
    pub subtitle_url: &'a dyn Fn(&crate::Subtitle) -> String,
}

/// A torrent's own page (WEB-12): what it is and is doing, its state
/// explained in words rather than a tooltip (WEB-18), and every file with
/// its stream link, subtitles and, where the browser can play it, a Watch
/// link (WEB-1). Plain links and text: it works without JavaScript.
pub(super) fn detail(show_logout: bool, page: &Detail) -> String {
    let entry = page.entry;
    let hash = entry.info_hash().as_string();
    let details = entry.details();
    let status = entry.status();
    let title = details.title.as_deref().unwrap_or_else(|| entry.name());
    let name = escape(title);
    let original = details
        .original_title
        .as_deref()
        .filter(|original| *original != title)
        .map(|value| {
            format!(
                r#"<p class="text-base-content/75" translate="no">{}</p>"#,
                escape(value)
            )
        })
        .unwrap_or_default();
    let kind = match details.category {
        TorrentCategory::None => String::new(),
        category => format!(
            r#"<p class="text-xs font-semibold uppercase tracking-widest text-base-content/75">{}</p>"#,
            category.label()
        ),
    };
    let (state, dot, explanation) = card_state(&status, entry);
    let (temporary, keep) = if entry.is_temporary() {
        (
            format!(
                r#"<p class="text-sm font-semibold text-warning">{TEMPORARY}</p><p class="text-sm text-base-content/75">{TEMPORARY_NOTE}</p>"#
            ),
            format!(
                r#"<form method="post" action="/ui/torrents/{hash}/keep"><button class="btn btn-sm btn-primary">Keep</button></form>"#
            ),
        )
    } else {
        (String::new(), String::new())
    };
    let peers = match entry {
        Entry::Active(_) => format!(
            "<dt>Peers</dt><dd>{} connected, {} seeding, {} known</dd>",
            status.peers,
            status.connected_seeders.min(status.peers),
            status.known_peers
        ),
        Entry::Stored(_) => String::new(),
    };
    let cover = poster(
        entry.info_hash(),
        details.poster_url.as_deref(),
        details.category,
        "h-48 w-32 shrink-0 rounded-box",
        "h-48 w-32 shrink-0 rounded-box flex items-center justify-center text-white/45",
    );
    let description = details
        .description_url
        .as_deref()
        .map(|url| {
            format!(
                r#"<a class="btn btn-sm" href="{}" target="_blank" rel="noopener noreferrer">Description page</a>"#,
                escape(url)
            )
        })
        .unwrap_or_default();
    let playlist = (page.link)(None)
        .map(|url| {
            format!(
                r#"<a class="btn btn-sm" href="{}">Playlist (.m3u)</a>"#,
                escape(&url)
            )
        })
        .unwrap_or_default();

    let all = entry.files();
    let play_all = play_all(&hash, &all, page.record, page.hls);
    let mut subtitles = crate::subtitles_of(&all);
    let mut listed: Vec<(usize, &seedpipe_engine::StoredFile, String, bool)> = all
        .iter()
        .enumerate()
        .filter(|(_, file)| !file.padding)
        .map(|(index, file)| {
            let path = file.path.join("/");
            let media = file.path.last().is_some_and(|leaf| crate::is_media(leaf));
            (index, file, path, media)
        })
        .collect();
    listed.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| crate::natural_cmp(&a.2, &b.2)));
    let mut rows = String::new();
    for (index, file, path, media) in listed {
        let file_name = escape(&path);
        let stopped = stopped(
            page.record.and_then(|r| r.resume_of(index as u32)),
            file.len,
        )
        .map(|stopped| format!(r#" · <span class="text-primary">{}</span>"#, stopped.text))
        .unwrap_or_default();
        let subs = std::mem::take(&mut subtitles[index])
            .into_iter()
            .map(|sub| {
                format!(
                    r#"<a class="underline" href="{}">{}</a>"#,
                    escape(&(page.subtitle_url)(&sub)),
                    escape(&sub.label)
                )
            })
            .collect::<Vec<_>>();
        let subs = if subs.is_empty() {
            String::new()
        } else {
            format!(
                r#"<p class="text-xs text-base-content/70">Subtitles: {}</p>"#,
                subs.join(" · ")
            )
        };
        let watch = if media && can_watch_in_browser(&path, page.hls) {
            format!(
                r#"<a class="btn btn-sm btn-primary" href="/ui/torrents/{hash}/watch?file={index}" aria-label="Watch in browser: {file_name}">Watch in browser</a>"#
            )
        } else {
            String::new()
        };
        let stream = (page.link)(Some(index as u32))
            .map(|url| {
                format!(
                    r#"<a class="btn btn-sm btn-ghost" href="{}" aria-label="Stream link: {file_name}">Stream link</a>"#,
                    escape(&url)
                )
            })
            .unwrap_or_default();
        let _ = write!(
            rows,
            r#"
<li class="flex flex-wrap items-center gap-x-3 gap-y-2 px-3 py-2"><div class="min-w-0 flex-[1_1_14rem]"><p class="wrap-anywhere text-sm font-medium" translate="no">{file_name}</p><p class="text-xs text-base-content/70">{}{stopped}</p>{subs}</div><div class="flex flex-wrap items-center gap-2">{watch}{stream}</div></li>"#,
            bytes(file.len)
        );
    }
    let body = format!(
        r#"<main id="main" class="mx-auto flex max-w-6xl flex-col gap-6 px-4 py-5 sm:px-6 sm:py-8">
  <p><a class="underline" href="/ui">Library</a></p>
  <section class="flex flex-wrap items-start gap-5" aria-labelledby="torrent-heading">
    {cover}
    <div class="flex min-w-0 flex-1 flex-col gap-2">
      {kind}
      <h1 id="torrent-heading" class="text-3xl font-bold tracking-tight wrap-anywhere" translate="no">{name}</h1>
      {original}
      <p class="flex items-center gap-2 font-semibold"><span class="status {dot}" aria-hidden="true"></span>{state}</p>
      <p class="text-sm text-base-content/75">{explanation}</p>
      {temporary}
      <dl class="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-sm [&_dt]:text-base-content/70">
        <dt>Size</dt><dd>{size} in {count} file{plural}</dd>
        {peers}
        <dt>Added</dt><dd>{added}</dd>
        <dt>Info hash</dt><dd><code class="break-all">{hash}</code></dd>
      </dl>
      <div class="flex flex-wrap gap-2">{keep}{play_all}{playlist}{description}<a class="btn btn-sm" href="/ui/torrents/{hash}/debug">Debug report</a></div>
    </div>
  </section>
  <section class="flex flex-col gap-3" aria-labelledby="files-heading">
    <h2 id="files-heading" class="text-xl font-semibold">Files</h2>
    <ul class="flex flex-col divide-y divide-base-300 rounded-box border border-base-300 bg-base-100">{rows}
    </ul>
  </section>
  <section class="flex flex-col gap-2" aria-labelledby="magnet-heading">
    <h2 id="magnet-heading" class="text-xl font-semibold">Magnet link</h2>
    <textarea class="textarea h-24 w-full font-mono text-xs" readonly aria-labelledby="magnet-heading">{magnet}</textarea>
  </section>
</main>"#,
        size = bytes(entry.total_len()),
        count = all.iter().filter(|file| !file.padding).count(),
        plural = if all.iter().filter(|file| !file.padding).count() == 1 {
            ""
        } else {
            "s"
        },
        added = date(page.added),
        magnet = escape(&crate::api::magnet_uri(entry)),
    );
    let page = layout_with(Page::Torrents, show_logout, &body, &posters_script());
    titled(page, &name)
}

/// posters.js, for the pages that show posters: a mirror where TMDB is blocked.
fn posters_script() -> String {
    format!(
        r#"<script src="{}" defer></script>"#,
        super::asset_url("posters.js")
    )
}

/// A library page under its own `<title>` (`escaped`) rather than "Library".
fn titled(page: String, escaped: &str) -> String {
    page.replacen(
        &format!("<title>{} · seedpipe</title>", Page::Torrents.label()),
        &format!("<title>{escaped} · seedpipe</title>"),
        1,
    )
}

/// What the in-browser player plays.
pub(super) struct Watch<'a> {
    pub hls: bool,
    pub entry: &'a Entry,
    pub file: u32,
    /// The stream, root-relative (same origin: the page's `media-src 'self'`).
    pub src: &'a str,
    /// The same stream at the playback address, for an app.
    pub link: &'a str,
    /// WebVTT subtitles: (root-relative URL, language, label).
    pub tracks: &'a [(String, Option<&'static str>, String)],
    /// Where to start (a resume mark), in milliseconds.
    pub start_ms: Option<u64>,
    /// Under "Play all": it starts playing on arrival.
    pub play_all: bool,
    /// Under "Play all", the file that plays after this one: `(index, path)`.
    pub next: Option<(u32, String)>,
}

/// The in-browser player (WEB-1): an HTML5 `<video>` (or `<audio>`) of the
/// stream with the file's subtitles as WebVTT tracks, and the stream link for
/// when the browser cannot decode it.
pub(super) fn watch(show_logout: bool, page: &Watch) -> String {
    let hash = page.entry.info_hash().as_string();
    let path = page
        .entry
        .file(page.file)
        .map(|file| file.path.join("/"))
        .unwrap_or_default();
    let title = page
        .entry
        .details()
        .title
        .unwrap_or_else(|| page.entry.name().to_owned());
    let mut tracks = String::new();
    for (src, lang, label) in page.tracks {
        let lang = lang
            .map(|lang| format!(r#" srclang="{lang}""#))
            .unwrap_or_default();
        let _ = write!(
            tracks,
            r#"<track kind="subtitles" src="{}"{lang} label="{}" data-sidecar>"#,
            escape(src),
            escape(label)
        );
    }
    let (element, class) = if audio_only(&path) {
        ("audio", "w-full rounded-box")
    } else {
        ("video", "w-full max-h-[75vh] rounded-box bg-black")
    };
    let start = page.start_ms.unwrap_or_default();
    let container = escape(
        &path
            .rsplit_once('.')
            .map_or_else(String::new, |(_, ext)| ext.to_ascii_uppercase()),
    );
    let player_route = format!("/ui/player/{hash}/{}", page.file);
    let source = if page.hls {
        format!(r#" data-hls-start="/ui/torrents/{hash}/hls""#)
    } else {
        format!(r#" data-direct="{player_route}/media""#)
    };
    let fallback_source = if page.hls {
        String::new()
    } else {
        let fragment = page
            .start_ms
            .map(|ms| format!("#t={}", ms / 1000))
            .unwrap_or_default();
        format!(r#" src="{}{fragment}""#, escape(page.src))
    };
    let hls_script = if page.hls {
        format!(
            r#"<script defer src="{}"></script>"#,
            super::asset_url("hls.min.js")
        )
    } else {
        String::new()
    };
    let (next_attr, next_link) = page
        .next
        .as_ref()
        .map(|(file, path)| {
            let url = format!("/ui/torrents/{hash}/watch?file={file}&amp;all=1");
            (
                format!(r#" data-next="{url}""#),
                format!(
                    r#"<p>Next: <a class="underline" href="{url}" translate="no">{}</a></p>"#,
                    escape(path)
                ),
            )
        })
        .unwrap_or_default();
    let play_all = if page.play_all { " data-play-all" } else { "" };
    let body = format!(
        r#"<main id="main" class="mx-auto flex max-w-6xl flex-col gap-4 px-4 py-5 sm:px-6 sm:py-8"
  data-movie-player data-player-route="{player_route}" data-file="{}" data-start-ms="{start}" data-container="{container}"{source}{play_all}{next_attr}>
  <p><a class="underline" href="/ui/torrents/{hash}" translate="no">{}</a></p>
  <h1 class="text-xl font-semibold wrap-anywhere" translate="no">{}</h1>
  <section class="movie-player" data-stage tabindex="0" aria-label="Media player">
    <{element} class="{class}" controls preload="none"{fallback_source} playsinline>{tracks}</{element}>
    {}{}
    <p class="movie-loading" role="status" data-player-status></p>
  </section>
  {}
  {next_link}<p><a class="underline" href="{}">Open the original stream in an app</a></p>
  {hls_script}<script defer src="{}"></script>
</main>"#,
        page.file,
        escape(&title),
        escape(&path),
        icons::player_sprite(),
        include_str!("assets/player-controls.html"),
        include_str!("assets/player-info.html"),
        escape(page.link),
        super::asset_url("player.js"),
    );
    let stylesheet = format!(
        r#"<link rel="stylesheet" href="{}"></head>"#,
        super::asset_url("player.css")
    );
    titled(
        layout(Page::Torrents, show_logout, &body).replacen("</head>", &stylesheet, 1),
        &escape(&path),
    )
}

/// The Edit details form; `name` (the torrent's own) is the title placeholder.
pub(super) fn edit_form(
    ih: Id20,
    name: &str,
    details: &TorrentDetails,
    error: Option<&str>,
) -> String {
    let error = error
        .map(|text| {
            format!(
                r#"<p class="text-sm text-error" role="alert">{}</p>"#,
                escape(text)
            )
        })
        .unwrap_or_default();
    let field = |value: &Option<String>| escape(value.as_deref().unwrap_or_default());
    let content = include_str!("assets/edit.html")
        .replace("{{ih}}", &ih.as_string())
        .replace("{{categories}}", &category_options(Some(details.category)))
        .replace("{{title}}", &field(&details.title))
        .replace("{{original_title}}", &field(&details.original_title))
        .replace(
            "{{poster_preview}}",
            &details.poster_url.as_deref().map_or_else(
                || "hidden".to_owned(),
                |url| format!(r#"src="{}""#, escape(url)),
            ),
        )
        .replace("{{name}}", &escape(name))
        .replace("{{poster_url}}", &field(&details.poster_url))
        .replace("{{description_url}}", &field(&details.description_url))
        .replace("{{error}}", &error);
    dialog_content("Edit torrent details", &content)
}

pub(super) fn confirm_remove(entry: &Entry) -> String {
    let hash = entry.info_hash().as_string();
    let name = escape(entry.name());
    let content = format!(
        r#"
<p>Remove <strong class="wrap-anywhere" translate="no">{name}</strong>? Any open streams for this torrent will stop.</p>
<div class="modal-action">
  <button class="btn btn-ghost" type="button" data-init="el.closest('dialog').open &amp;&amp; el.focus()" data-on:click="$_dialogOpen = false">Cancel</button>
  <button class="btn btn-error" type="button" data-indicator:_removing data-attr:disabled="$_removing"
          data-on:click="@delete('/ui/torrents/{hash}', {{retryMaxCount: 0}})">Remove torrent</button>
</div>"#
    );
    dialog_content("Remove torrent", &content)
}

/// The question before removing the `count` torrents the page keeps in
/// `$_removeHashes`.
pub(super) fn confirm_remove_all(count: u32) -> String {
    let title = if count == 1 {
        "Remove 1 torrent?".to_owned()
    } else {
        format!("Remove {count} torrents?")
    };
    dialog_content(
        &title,
        r#"
<p>Any open streams for these torrents will stop.</p>
<div class="modal-action">
  <button class="btn btn-ghost" type="button" data-init="el.closest('dialog').open &amp;&amp; el.focus()" data-on:click="$_dialogOpen = false">Cancel</button>
  <button class="btn btn-error" type="button" data-indicator:_removing-all data-attr:disabled="$_removingAll"
          data-on:click="@post('/ui/library/remove', {payload: {torrents: $_removeHashes}, retryMaxCount: 0})">Remove all</button>
</div>"#,
    )
}

/// The magnet link, selected for copying by hand.
pub(super) fn magnet(entry: &Entry, uri: &str) -> String {
    let trackers = match entry.trackers().len() {
        0 => "no trackers".to_owned(),
        1 => "1 tracker".to_owned(),
        n => format!("{n} trackers"),
    };
    let content = format!(
        r#"
<p class="text-sm text-base-content/75"><span class="wrap-anywhere" translate="no">{name}</span> · {trackers}</p>
<textarea id="magnet-link" class="textarea mt-3 h-28 w-full font-mono text-xs" readonly aria-label="Magnet link"
          data-init="el.closest('dialog').open &amp;&amp; (el.focus(), el.select())">{uri}</textarea>
<div role="status" class="alert alert-soft alert-warning mt-3 text-sm">
  <span>This browser could not copy automatically. The link is selected: press <kbd class="kbd kbd-xs" data-text="/Mac|iPhone|iPad/.test(navigator.platform) ? '⌘C' : 'Ctrl+C'">Ctrl+C</kbd>, or long-press it on a phone.</span>
</div>
<div class="modal-action">
  <button type="button" class="btn btn-primary" data-on:click="{copy_again}">Copy again</button>
</div>
<p role="status" class="text-sm text-success" data-text="$_copyMessage"></p>"#,
        name = escape(entry.name()),
        uri = escape(uri),
        copy_again = copy_handler(
            "document.getElementById('magnet-link').value",
            "$_copyMessage = 'Magnet link copied.'",
            "(document.getElementById('magnet-link').select(), $_copyMessage = 'Selected. Copy it with your keyboard.')",
        ),
    );
    dialog_content("Magnet link", &content)
}

/// What the playback dialog shows.
pub(super) struct PlaybackDialog<'a> {
    pub url: &'a str,
    pub hash: Id20,
    pub entry: &'a Entry,
    /// The file for a stream link; `None` for the torrent's M3U playlist.
    pub file: Option<u32>,
    pub expires_in: Option<u64>,
    pub loopback: bool,
    pub prebuffer: Option<&'a str>,
    /// Resume here: the link carries a media fragment, and the dialog says where.
    pub start_ms: Option<u64>,
}

pub(super) fn playback_link(dialog: &PlaybackDialog) -> String {
    let url = escape(dialog.url);
    // The canonical hex form only (never the request's spelling): it lands in a JS
    // string inside an attribute, where HTML escaping is decoded before the JS runs.
    let hash = dialog.hash.as_string();
    let details = dialog.entry.details();
    let title = details
        .title
        .as_deref()
        .unwrap_or_else(|| dialog.entry.name());
    let name = escape(title);
    let kind = match details.category {
        TorrentCategory::None => String::new(),
        category => format!(
            r#"<p class="text-xs font-semibold uppercase tracking-widest text-base-content/75">{}</p>"#,
            category.label()
        ),
    };
    let (subtitle, label) = match dialog.file.and_then(|file| dialog.entry.file(file)) {
        Some(file) => (
            // The file name only when it adds something to the title above.
            match file.path.last().map(String::as_str) {
                Some(leaf) if leaf != title => {
                    format!(
                        r#"<span translate="no">{}</span> · {}"#,
                        escape(leaf),
                        bytes(file.len)
                    )
                }
                _ => bytes(file.len),
            },
            "Stream URL for your player",
        ),
        None => (
            format!("M3U playlist · {}", bytes(dialog.entry.total_len())),
            "Playlist URL for your player",
        ),
    };
    let thumb = poster(
        dialog.hash,
        details.poster_url.as_deref(),
        details.category,
        "h-24 w-16 shrink-0 rounded-field",
        "h-24 w-16 shrink-0 rounded-field flex items-center justify-center text-white/45",
    );
    let device_hint = if dialog.loopback {
        r#"<p class="text-xs text-base-content/75">This link works on this device. For another device, set a reachable playback address in <a class="underline" href="/ui/settings">Settings</a>.</p>"#
    } else {
        ""
    };
    let expiry = dialog
        .expires_in
        .map(|seconds| {
            let (quantity, unit) = if seconds % 3600 == 0 {
                (seconds / 3600, "hour")
            } else if seconds % 60 == 0 {
                (seconds / 60, "minute")
            } else {
                (seconds, "second")
            };
            let plural = if quantity == 1 { "" } else { "s" };
            format!(r#"<p class="text-xs text-base-content/75">Expires in {quantity} {unit}{plural}.</p>"#)
        })
        .unwrap_or_default();
    let prebuffer = dialog.prebuffer.unwrap_or_default();
    let start = dialog
        .start_ms
        .map(|ms| {
            format!(
                r#"<p class="text-xs text-base-content/75">Resumes at <strong>{0}</strong>. If your player starts at the beginning, jump to {0}.</p>"#,
                clock(ms)
            )
        })
        .unwrap_or_default();
    // Every file link leads back to the list: a single file's holds Resume,
    // Start over and Forget, which a dialog opened by Start over has lost.
    let files_button = if dialog.file.is_some() {
        r#"<button class="btn btn-sm btn-ghost" type="button" data-act="files">Back to files</button>"#
    } else {
        ""
    };
    // Copied in place (console.js reports inside the dialog, which covers the
    // page's toast), or the magnet dialog when the browser refuses.
    let magnet = format!(
        r#"<button type="button" class="btn btn-sm btn-ghost" data-act="magnet" data-magnet="{}">{MAGNET_ICON}Copy magnet link</button>"#,
        escape(&magnet_tail(dialog.entry))
    );
    // Touch devices: hand the link to another app. Share only where the
    // browser has it (secure contexts); VLC registers `vlc://` on Android and iOS.
    let handoff = format!(
        r#"<div class="hidden flex-wrap gap-2 touch:flex">
      <button type="button" class="btn btn-soft" data-show="!!navigator.share"
          data-on:click="navigator.share({{title: document.getElementById('dialog-heading').textContent.trim(), url: document.getElementById('playback-link').value}}).catch(() => {{}})">{share}Share…</button>
      <a class="btn btn-soft" href="vlc://{url}">{external}Open in VLC</a>
    </div>"#,
        share = icons::icon(icons::SHARE, 18, false),
        external = icons::icon(icons::EXTERNAL, 18, false),
    );
    format!(
        r#"
<div id="dialog-content" class="modal-box max-w-xl p-0" data-ih="{hash}">
  <div class="flex gap-4 border-b border-base-300 p-5">
    {thumb}
    <div class="flex min-w-0 flex-1 flex-col gap-1">
      {kind}
      <h2 id="dialog-heading" class="text-xl font-bold wrap-anywhere" translate="no">{name}</h2>
      <p class="text-sm text-base-content/75 wrap-anywhere">{subtitle}</p>
    </div>
    <form method="dialog"><button class="btn btn-sm btn-circle btn-ghost touch:size-11" aria-label="Close dialog">✕</button></form>
  </div>
  {prebuffer}
  <div class="flex flex-col gap-2 p-5">
    <label for="playback-link" class="text-sm font-semibold">{label}</label>
    <div class="join w-full">
      <input id="playback-link" class="input join-item w-full min-w-0 font-mono text-xs" readonly value="{url}"
          data-on:focus="el.select()" data-on:click="el.select()">
      <button id="copy-playback-link" type="button" class="btn btn-primary join-item min-w-28" autofocus
          data-init="el.closest('dialog').open &amp;&amp; el.focus()"
          data-on:click="{copy_link}" data-text="$_copyMessage === 'Link copied.' ? 'Copied ✓' : 'Copy link'">Copy link</button>
    </div>
    <p class="text-xs text-base-content/75">Paste it into your media player’s network stream field.</p>
    {handoff}
    {start}
    {device_hint}
    {expiry}
    <p role="status" class="min-h-5 text-sm text-success" data-text="$_copyMessage"
       data-effect="$_copyMessage === 'Link copied.' &amp;&amp; setTimeout(() => $_copyMessage === 'Link copied.' &amp;&amp; ($_copyMessage = ''), 2500)"></p>
    <div class="divider my-1"></div>
    <div class="flex flex-wrap gap-2">
      {magnet}
      {files_button}
    </div>
  </div>
</div>"#,
        copy_link = copy_handler(
            "document.getElementById('playback-link').value",
            "$_copyMessage = 'Link copied.'",
            "(document.getElementById('playback-link').select(), $_copyMessage = 'Selected. Copy it with your keyboard.')",
        ),
    )
}

/// The wrapper of the playback dialog's buffering area.
const PREBUFFER_CLASS: &str = "flex flex-col gap-2 border-b border-base-300 bg-base-200/60 p-5";

/// Placeholder for the dialog's buffering progress until the session starts.
pub(super) const PREBUFFER_STARTING: &str = r#"<div id="prebuffer-progress" class="flex flex-col gap-2 border-b border-base-300 bg-base-200/60 p-5"><p class="flex items-center gap-2 text-sm font-medium"><span class="loading loading-spinner loading-sm" aria-hidden="true"></span>Starting to buffer…</p></div>"#;

/// The playback dialog's buffering progress. While the session is warming, the
/// fragment polls its own update once a second (only while the dialog is open);
/// once ready or gone it renders without the poll, which stops it. `no_peers`
/// says the torrent has found no peers for a while (see [`no_peers`]).
pub(super) fn prebuffer_progress(
    hash: Id20,
    file: u32,
    progress: Option<&crate::api::Prebuffer>,
    no_peers: bool,
) -> String {
    let Some(p) = progress else {
        return format!(
            r#"<div id="prebuffer-progress" class="{PREBUFFER_CLASS}"><p class="text-sm text-base-content/75">Buffering ended.</p></div>"#
        );
    };
    // The canonical hex hash (40 [0-9a-f]) is safe inside the JS string literal;
    // HTML escaping would not be, since the attribute value is decoded first.
    let poll = if p.ready {
        String::new()
    } else {
        format!(
            r#" data-on-interval__duration.1s="el.closest('dialog')?.open &amp;&amp; !$_dialogLoading &amp;&amp; @get('/ui/torrents/{}/prebuffer?file={file}', {{retryMaxCount: 0}})""#,
            hash.as_string()
        )
    };
    let headline = if p.ready {
        format!(
            r#"<p role="status" class="font-semibold text-success">Buffered {} · ready to play.</p>"#,
            bytes(p.target_bytes)
        )
    } else {
        let eta = p
            .eta_ms
            .map(|ms| format!(" · about {} s left", ms.div_ceil(1000)))
            .unwrap_or_default();
        let auto = auto_choice(p.auto, p.seconds)
            .map(|choice| format!(" · {choice}"))
            .unwrap_or_default();
        format!(
            r#"<p class="font-semibold">Buffering {}% · {} of {}{auto}{eta}</p>"#,
            p.percent,
            bytes(p.ready_bytes),
            bytes(p.target_bytes)
        )
    };
    let warning = if no_peers && !p.ready {
        format!(
            r#"<div role="alert" class="alert alert-soft alert-warning py-2 text-sm"><span>{NO_PEERS_WARNING} <a class="underline" href="/ui/settings">Open Settings</a></span></div>"#
        )
    } else if p.health == StreamHealth::TooSlow.as_str() {
        format!(
            r#"<div role="alert" class="alert alert-soft alert-warning py-2 text-sm"><span>{SLOW_WARNING}</span></div>"#
        )
    } else {
        String::new()
    };
    let hint = if p.ready || no_peers {
        ""
    } else {
        r#"<p class="text-xs text-base-content/75">Wait for buffering to finish for smooth start.</p>"#
    };
    let memory = memory_note(p);
    format!(
        r#"<div id="prebuffer-progress" class="{PREBUFFER_CLASS}"{poll}>{headline}<progress class="progress progress-primary w-full" max="100" value="{percent}" aria-label="Buffering progress">{percent}%</progress><p class="text-sm text-base-content/75">{rates}</p>{memory}{warning}{hint}</div>"#,
        percent = p.percent,
        rates = rates(p.download_bytes_per_sec, p.needed_bytes_per_sec),
    )
}

/// What an Auto session holds: "Auto: N s", or "Auto: measuring" while it
/// waits for the media rate. None for a fixed length, which the user chose.
fn auto_choice(auto: bool, seconds: Option<f64>) -> Option<String> {
    auto.then(|| match seconds {
        Some(secs) => format!("Auto: {} s", secs.round() as u64),
        None => "Auto: measuring".to_owned(),
    })
}

/// When the cache cannot hold all the seconds asked: how many it holds, in
/// whole seconds at the media rate. Empty otherwise, or while the rate is
/// unknown.
fn memory_note(p: &crate::api::Prebuffer) -> String {
    let Some(rate) = p
        .needed_bytes_per_sec
        .filter(|&r| r > 0 && p.memory_limited)
    else {
        return String::new();
    };
    let held = p.target_bytes / rate;
    let asked = p.asked_bytes.div_ceil(rate);
    format!(
        r#"<p class="text-xs text-base-content/75">Memory holds {held} s of the {asked} s asked. A larger Memory cache in Settings holds more.</p>"#
    )
}

/// The dialog's buffering area when the session cannot start; `message` is
/// user-facing text, not an API problem detail.
pub(super) fn prebuffer_failed(message: &str) -> String {
    format!(
        r#"<div id="prebuffer-progress" class="{PREBUFFER_CLASS}"><p class="text-sm text-base-content/75">{}</p></div>"#,
        escape(message)
    )
}

/// The dialog's buffering area while the torrent is still loading: it asks to
/// start buffering again every two seconds while the dialog stays open.
pub(super) fn prebuffer_retrying(hash: Id20, file: u32, start_ms: Option<u64>) -> String {
    let start = start_ms
        .map(|ms| format!("&amp;start_ms={ms}"))
        .unwrap_or_default();
    format!(
        r#"<div id="prebuffer-progress" class="{PREBUFFER_CLASS}" data-on-interval__duration.2s="el.closest('dialog')?.open &amp;&amp; !$_dialogLoading &amp;&amp; @post('/ui/torrents/{}/prebuffer?file={file}{start}', {{retryMaxCount: 0}})"><p role="status" class="flex items-center gap-2 text-sm"><span class="loading loading-spinner loading-sm" aria-hidden="true"></span>Still loading the torrent…</p></div>"#,
        hash.as_string()
    )
}

/// "Download X/s · needs Y/s", or the download alone while the media rate is unknown.
fn rates(download: u64, needed: Option<u64>) -> String {
    match needed {
        Some(needed) => format!("Download {}/s · needs {}/s", bytes(download), bytes(needed)),
        None => format!("Download {}/s · media rate not known yet", bytes(download)),
    }
}

fn health_badge(health: StreamHealth) -> &'static str {
    match health {
        StreamHealth::TooSlow => {
            r#"<span class="badge badge-sm badge-warning">Slow connection</span>"#
        }
        StreamHealth::Marginal => {
            r#"<span class="badge badge-sm badge-warning badge-soft">Marginal speed</span>"#
        }
        StreamHealth::Ok | StreamHealth::Unknown => "",
    }
}

/// About what a prebuffer session warms: the engine's target rule for
/// [`DEFAULT_PREBUFFER_SECS`] (`seconds` × media rate, 1 MB/s while unknown,
/// at least 1 MiB, at most the protected readahead and the rest of the file).
/// Only a fallback for the panel when [`TorrentHandle::prebuffer_peek`] finds
/// no session (it just ended), so neither its fixed length nor Auto's last
/// choice can be read: 10 s is what Auto targets while it measures and holds
/// when the probe fails, inside Auto's range, and the next sample replaces it.
fn default_prebuffer_target(needed: Option<u64>, window: u64, remaining: u64) -> u64 {
    let rate = needed.unwrap_or(1_000_000) as f64;
    let want = (DEFAULT_PREBUFFER_SECS * rate).min(u64::MAX as f64 / 2.0) as u64;
    want.max(1 << 20).min(window).min(remaining)
}

/// The file a card plays at once: the only media file, or the only file when
/// none is media. `files` gives each file's padding flag and name.
fn single_file_index<'a>(files: impl Iterator<Item = (bool, Option<&'a String>)>) -> Option<usize> {
    let (mut only, mut only_media, mut count, mut media) = (None, None, 0, 0);
    for (index, (padding, name)) in files.enumerate() {
        if padding {
            continue;
        }
        count += 1;
        only = Some(index);
        if name.is_some_and(|name| crate::is_media(name)) {
            media += 1;
            only_media = Some(index);
        }
    }
    match (media, count) {
        (1, _) => only_media,
        (0, 1) => only,
        _ => None,
    }
}

/// The rendered library: a summary line and one item per torrent (a card) or
/// magnet being added (a placeholder). Items keep their element ids, so a
/// viewer is sent only the items that changed, came or went, in its own
/// [`Sort`] order.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Library {
    summary: String,
    /// Placeholder cards for magnets still being added, newest first, ahead
    /// of `cards` in every order.
    adding: Vec<Item>,
    /// Torrent cards, in info-hash order.
    cards: Vec<Item>,
    /// The "Continue watching" strip (an empty, hidden `#continue-watching`
    /// when nothing stopped part-way), patched by its id like the cards.
    resume: String,
}

/// One element of the library list.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Item {
    /// Its element id: `torrent-{hash}` or `adding-{hash}`.
    id: String,
    html: String,
    /// What a [`Sort`] orders cards by: when it was added (Unix seconds),
    /// its display title folded, and its size.
    added: u64,
    name: String,
    size: u64,
}

/// How a viewer orders the library (WEB-4): `?sort=` on `/ui` and its
/// update stream.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) enum Sort {
    /// Most recently added first.
    #[default]
    Newest,
    /// By display title, in natural order.
    Name,
    /// Largest first.
    Size,
}

impl Sort {
    pub const ALL: [Self; 3] = [Self::Newest, Self::Name, Self::Size];

    /// `sort=` as sent; anything else is the default.
    pub fn parse(value: Option<&str>) -> Self {
        Self::ALL
            .into_iter()
            .find(|sort| Some(sort.as_str()) == value)
            .unwrap_or_default()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Newest => "newest",
            Self::Name => "name",
            Self::Size => "size",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Newest => "Newest first",
            Self::Name => "Name",
            Self::Size => "Largest first",
        }
    }

    fn order(self, a: &Item, b: &Item) -> std::cmp::Ordering {
        match self {
            Self::Newest => b.added.cmp(&a.added),
            Self::Name => crate::natural_cmp(&a.name, &b.name),
            Self::Size => b.size.cmp(&a.size),
        }
        .then_with(|| a.id.cmp(&b.id))
    }
}

/// The sort menu's options, `sort` selected.
fn sort_options(sort: Sort) -> String {
    let mut options = String::new();
    for option in Sort::ALL {
        let selected = if option == sort { " selected" } else { "" };
        let _ = write!(
            options,
            r#"<option value="{}"{selected}>{}</option>"#,
            option.as_str(),
            option.label()
        );
    }
    options
}

/// One change to the library on a viewer's page.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Patch {
    /// Elements that replace (morph) those with their ids.
    Morph(String),
    /// Remove what the selector matches.
    Remove(String),
    /// Insert after the element the selector names.
    After(String, String),
    /// Insert at the top of the list.
    Prepend(String),
}

/// How every item's markup starts, before its attributes.
const ITEM_TAG: &str = "<li ";

/// `html` (an item) marked new, which the stylesheet highlights for a moment.
fn marked_new(html: &str) -> String {
    html.replacen(ITEM_TAG, "<li data-new ", 1)
}

/// How many files the console's "Continue watching" strip shows.
const CONTINUE_WATCHING: usize = 12;
const NOTHING_TO_CONTINUE: &str = r#"<section id="continue-watching" hidden></section>"#;

/// The "Continue watching" strip lists unfinished files, newest first. Each
/// entry opens its torrent's file picker. The small button forgets the mark in
/// place (WEB-14). The visible text names the episode of a pack (CDX-14).
fn continue_watching(items: &[seedpipe_engine::ResumeItem]) -> String {
    let mut rows = String::new();
    for item in items {
        let Some(stopped) = stopped(Some(item.mark), item.len) else {
            continue;
        };
        let hash = item.info_hash.as_string();
        let index = item.file;
        let title = escape(item.title());
        let leaf = (item.files > 1)
            .then(|| item.path.last())
            .flatten()
            .map(|leaf| escape(leaf));
        let file = leaf
            .as_ref()
            .map(|leaf| format!(r#"<span class="block truncate text-xs text-base-content/70" translate="no">{leaf}</span>"#))
            .unwrap_or_default();
        let state = stopped.text;
        let percent = item.mark.percent(item.len).unwrap_or(0);
        let cover = poster(
            item.info_hash,
            item.details.poster_url.as_deref(),
            item.details.category,
            "h-16 w-11 shrink-0 rounded-field",
            "h-16 w-11 shrink-0 rounded-field flex items-center justify-center text-white/45 [&>svg]:size-5",
        );
        let named = match &leaf {
            Some(leaf) => format!("{title}, {leaf}"),
            None => title.clone(),
        };
        let _ = write!(
            rows,
            r#"
<li class="card card-border border-base-300 w-72 max-w-[85vw] shrink-0 snap-start flex-row items-center gap-1 bg-base-100 p-2" data-ih="{hash}">
  <button type="button" class="flex min-w-0 flex-1 cursor-pointer items-center gap-3 rounded-field text-left focus-visible:outline-3 focus-visible:outline-offset-2 focus-visible:outline-primary" data-act="files">
    {cover}
    <span class="min-w-0 flex-1">
      <span class="block truncate text-sm font-semibold" translate="no">{title}</span>
      {file}
      <span class="flex items-center gap-1 text-xs text-primary [&>svg]:size-3.5 [&>svg]:shrink-0">{files}<span class="truncate">{state}</span></span>
      <progress class="progress progress-primary mt-1 h-1 w-full" value="{percent}" max="100" aria-hidden="true"></progress>
    </span>
  </button>
  <button type="button" class="btn btn-ghost btn-sm btn-square shrink-0 touch:size-11" aria-label="Forget where {named} stopped" title="Forget where it stopped" data-act="dismiss" data-file="{index}">{x}</button>
</li>"#,
            files = icons::glyph("file", 20),
            x = icons::glyph("x", 16),
        );
    }
    if rows.is_empty() {
        return NOTHING_TO_CONTINUE.to_owned();
    }
    format!(
        r#"<section id="continue-watching" class="flex flex-col gap-2" aria-labelledby="continue-heading">
  <h2 id="continue-heading" class="text-xs font-semibold uppercase tracking-widest text-base-content/75">Continue watching</h2>
  <ul class="-mx-1 flex snap-x gap-3 overflow-x-auto px-1 pb-2">{rows}
  </ul>
</section>"#
    )
}

/// The strip as it is now, for an answer that changed it.
pub(super) fn continue_watching_now(engine: &Engine) -> String {
    continue_watching(&engine.continue_watching(CONTINUE_WATCHING))
}

const LIBRARY_OPEN: &str = r#"<div id="library" class="group/library flex flex-col gap-3">"#;

impl Library {
    /// The items in `sort` order: placeholders first.
    fn ordered(&self, sort: Sort) -> Vec<&Item> {
        let mut cards: Vec<&Item> = self.cards.iter().collect();
        cards.sort_by(|a, b| sort.order(a, b));
        self.adding.iter().chain(cards).collect()
    }

    /// The whole `#library` element, its list in `sort` order.
    pub fn html(&self, sort: Sort) -> String {
        if self.cards.is_empty() && self.adding.is_empty() {
            return format!(
                r#"{LIBRARY_OPEN}<div data-library-empty class="flex flex-col items-center gap-2 rounded-box border border-dashed border-base-content/25 bg-base-100 px-4 py-12 text-center"><p class="text-lg font-semibold">No torrents yet</p><p class="text-sm text-base-content/75">Add a magnet link, info hash or .torrent file to get started.</p></div></div>"#
            );
        }
        let items = self.ordered(sort);
        let mut html =
            String::with_capacity(1024 + items.iter().map(|item| item.html.len()).sum::<usize>());
        html.push_str(LIBRARY_OPEN);
        html.push_str(&self.resume);
        html.push_str(&self.summary);
        html.push_str(r#"<ul id="library-list" class="grid grid-cols-1 gap-2 sm:grid-cols-[repeat(auto-fill,minmax(10.5rem,1fr))] sm:gap-x-5 sm:gap-y-6">"#);
        for item in items {
            html.push_str(&item.html);
        }
        html.push_str(r#"</ul><div data-filter-empty class="flex flex-col items-start gap-2 py-4 group-has-[li[id^=torrent-]:not([hidden])]/library:hidden"><p role="status" class="text-base-content/75">No torrents match your filters.</p><button type="button" class="btn btn-sm btn-outline" data-on:click="$_search = ''; $_category = ''; document.getElementById('library-search')?.focus()">Clear filters</button></div></div>"#);
        html
    }

    /// What changed since `old` on a page in `sort` order (WEB-5): the items
    /// that changed, removals of those that went, and insertions (marked new)
    /// of those that came, at their place. `None` when the page needs the
    /// whole element: the library became or stopped being empty, or items that
    /// stayed changed their order.
    pub fn changes_since(&self, old: &Self, sort: Sort) -> Option<Vec<Patch>> {
        let (new_items, old_items) = (self.ordered(sort), old.ordered(sort));
        if new_items.is_empty() || old_items.is_empty() {
            return None;
        }
        let ids = |items: &[&Item]| -> std::collections::HashMap<String, usize> {
            items
                .iter()
                .enumerate()
                .map(|(at, item)| (item.id.clone(), at))
                .collect()
        };
        let (new_ids, old_ids) = (ids(&new_items), ids(&old_items));
        let kept_new = new_items
            .iter()
            .filter(|item| old_ids.contains_key(&item.id));
        let kept_old = old_items
            .iter()
            .filter(|item| new_ids.contains_key(&item.id));
        if !kept_new
            .map(|item| &item.id)
            .eq(kept_old.map(|item| &item.id))
        {
            return None;
        }
        let mut patches = Vec::new();
        let mut morph = String::new();
        if self.resume != old.resume {
            morph.push_str(&self.resume);
        }
        if self.summary != old.summary {
            morph.push_str(&self.summary);
        }
        let gone: Vec<String> = old_items
            .iter()
            .filter(|item| !new_ids.contains_key(&item.id))
            .map(|item| format!("#{}", item.id))
            .collect();
        if !gone.is_empty() {
            patches.push(Patch::Remove(gone.join(",")));
        }
        for (at, item) in new_items.iter().enumerate() {
            match old_ids.get(&item.id) {
                Some(&was) if old_items[was].html == item.html => {}
                Some(_) => morph.push_str(&item.html),
                None if at == 0 => patches.push(Patch::Prepend(marked_new(&item.html))),
                None => patches.push(Patch::After(
                    format!("#{}", new_items[at - 1].id),
                    marked_new(&item.html),
                )),
            }
        }
        if !morph.is_empty() {
            patches.insert(0, Patch::Morph(morph));
        }
        Some(patches)
    }
}

/// A card's static HTML, split around its live status so a status change does
/// not re-render (and re-escape) the title, poster, menu and magnet link.
struct Card {
    /// Fingerprint of everything the static parts are built from.
    key: u64,
    parts: [String; 3],
    /// The display title, folded, for [`Sort::Name`].
    name: String,
}

/// How long a torrent's card says it is new.
const NEW_FOR_SECS: u64 = 24 * 3600;

/// The library sampler's card cache, keyed by info hash.
#[derive(Default)]
pub(super) struct Cards(std::collections::HashMap<Id20, Card>);

impl Cards {
    /// Render the library, reusing each card's static parts while its inputs
    /// are unchanged. Also says whether any card was (re)built or dropped,
    /// which may change what the filters match.
    pub fn render(&mut self, engine: &Engine, adding: &Adding) -> (Library, bool) {
        let mut entries = engine.entries();
        entries.sort_unstable_by_key(Entry::info_hash);
        let mut rebuilt = entries.len() != self.0.len();
        let mut kept = std::collections::HashMap::with_capacity(entries.len());
        // Magnets still being added lead the list.
        let adding = adding.cards(engine);
        let mut cards = Vec::with_capacity(entries.len());
        let mut total = 0;
        let now = crate::auth::unix_seconds().unwrap_or_default();
        for entry in &entries {
            let size = entry.total_len();
            total += size;
            let hash = entry.info_hash();
            let details = entry.details();
            let file = single_file(engine, entry);
            let added = engine.added_at(entry);
            let new = now.saturating_sub(added) < NEW_FOR_SECS;
            let key = card_key(entry, &details, file.as_ref(), new);
            let card = match self.0.remove(&hash) {
                Some(card) if card.key == key => card,
                _ => {
                    rebuilt = true;
                    Card {
                        key,
                        parts: card_parts(entry, &details, file.as_ref(), new),
                        name: crate::api::fold(
                            details.title.as_deref().unwrap_or_else(|| entry.name()),
                        ),
                    }
                }
            };
            cards.push(Item {
                id: format!("torrent-{}", hash.as_string()),
                html: card_html(&card.parts, &entry.status(), entry),
                added,
                name: card.name.clone(),
                size,
            });
            kept.insert(hash, card);
        }
        self.0 = kept;
        let summary = summary(entries.len(), total);
        let resume = continue_watching(&engine.continue_watching(CONTINUE_WATCHING));
        (
            Library {
                summary,
                adding,
                cards,
                resume,
            },
            rebuilt,
        )
    }
}

/// "2 torrents · 1.0 GiB"; while a filter is on, console.js says "1 of 2
/// torrents" instead and restores this (`data-all`) after.
fn summary(count: usize, total: u64) -> String {
    let plural = if count == 1 { "" } else { "s" };
    let text = format!("{count} torrent{plural} · {}", bytes(total));
    format!(
        r#"<p id="library-summary" class="text-sm text-base-content/75" data-all="{text}">{text}</p>"#
    )
}

/// A single-file torrent's file: its index, where playback stopped in it, and
/// whether it was watched (which outlives the mark).
struct SingleFile {
    index: usize,
    stopped: Option<Stopped>,
    watched: bool,
}

fn single_file(engine: &Engine, entry: &Entry) -> Option<SingleFile> {
    let (index, len, mark, watched) = match entry {
        Entry::Active(torrent) => {
            let files = &torrent.meta().files;
            let index =
                single_file_index(files.iter().map(|file| (file.padding, file.path.last())))?;
            // A running torrent's marks live in its record (cloned: one file).
            let record = engine.record(&entry.info_hash());
            let mark = record
                .as_ref()
                .and_then(|record| record.resume_of(index as u32));
            let watched = record.is_some_and(|record| record.watched_at(index as u32).is_some());
            (index, files[index].len, mark, watched)
        }
        Entry::Stored(record) => {
            let index = single_file_index(
                record
                    .files
                    .iter()
                    .map(|file| (file.padding, file.path.last())),
            )?;
            (
                index,
                record.files[index].len,
                record.resume_of(index as u32),
                record.watched_at(index as u32).is_some(),
            )
        }
    };
    Some(SingleFile {
        index,
        stopped: stopped(mark, len),
        watched,
    })
}

/// Everything [`card_parts`] reads, hashed.
fn card_key(entry: &Entry, details: &TorrentDetails, file: Option<&SingleFile>, new: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    new.hash(&mut hasher);
    entry.is_temporary().hash(&mut hasher);
    entry.name().hash(&mut hasher);
    details.category.as_str().hash(&mut hasher);
    details.title.hash(&mut hasher);
    details.original_title.hash(&mut hasher);
    details.poster_url.hash(&mut hasher);
    details.description_url.hash(&mut hasher);
    entry.total_len().hash(&mut hasher);
    entry.trackers().hash(&mut hasher);
    file.map(|file| {
        let stopped = file.stopped.as_ref().map(|s| (s.at, &s.text));
        (file.index, stopped, file.watched)
    })
    .hash(&mut hasher);
    hasher.finish()
}

/// The marker of a temporary torrent (added from Lampa with "Keep torrents in
/// Seedpipe" off), in the same words as the TV app's.
pub(super) const TEMPORARY: &str = "Temporary · removed when idle";
/// What the marker means, and what Keep does about it.
const TEMPORARY_NOTE: &str = "Not saved in the library and saves no positions: removed 5 minutes after nothing plays from it. Keep saves it.";

/// What a card says the torrent is doing, in the viewer's terms, the dot's
/// colour, and a tooltip that explains it.
fn card_state(
    status: &seedpipe_engine::TorrentStatus,
    entry: &Entry,
) -> (&'static str, &'static str, &'static str) {
    match entry {
        Entry::Active(_) if status.streams.iter().any(|stream| !stream.prebuffer) => (
            "Playing",
            "status-primary",
            "A player is streaming from this torrent.",
        ),
        Entry::Active(_) if !status.streams.is_empty() => (
            "Buffering",
            "status-primary",
            "Getting the start of a file ready to play.",
        ),
        Entry::Active(_) if status.health == StreamHealth::TooSlow => (
            "Slow",
            "status-warning",
            "The download is slower than the video needs.",
        ),
        Entry::Active(_) if status.asleep => (
            "Idle",
            "bg-base-content/40",
            "Resting to save resources. It wakes when you press play.",
        ),
        Entry::Active(_) if status.peers == 0 => (
            "Looking for peers",
            "status-warning",
            "Loaded, but no peers are connected yet, so nothing can download.",
        ),
        Entry::Active(_) => (
            "Ready to play",
            "status-success",
            "Loaded and connected to the swarm.",
        ),
        Entry::Stored(_) => (
            "Not started",
            "bg-base-content/40",
            "Saved in the library. It starts when you press play.",
        ),
    }
}

/// A card's live part: what it is doing now, its seeders and stream health.
fn card_html(
    parts: &[String; 3],
    status: &seedpipe_engine::TorrentStatus,
    entry: &Entry,
) -> String {
    let (state, dot, tooltip) = card_state(status, entry);
    // A torrent that is not loaded has no peers to count.
    let seeders = match entry {
        Entry::Active(_) => {
            let seeders = status.connected_seeders.min(status.peers);
            let plural = if seeders == 1 { "" } else { "s" };
            format!(" · {seeders} seeder{plural}")
        }
        Entry::Stored(_) => String::new(),
    };
    let health = health_badge(status.health);
    let mut html = String::with_capacity(parts.iter().map(String::len).sum::<usize>() + 512);
    let _ = write!(
        html,
        r#"{}<span class="sp-state" title="{tooltip}"><span class="status {dot}" aria-hidden="true"></span>{state}</span>{}</p>{health}{}"#,
        parts[0],
        // Inside the size span, so a wrapped line never starts with a lone dot.
        parts[1].strip_suffix("</span>").map_or_else(
            || format!("{}{seeders}", parts[1]),
            |open| format!("{open}{seeders}</span>")
        ),
        parts[2]
    );
    html
}

/// A card's static parts, around the live status, seeders and health. Its
/// controls carry `data-act` for the page's one click handler ([`CLICK`])
/// and its layout is a few `sp-` classes (app.css), which keeps a card about
/// 1.5 KB where inline handlers and utility lists made it about 8 KB (WEB-5).
fn card_parts(
    entry: &Entry,
    details: &TorrentDetails,
    file: Option<&SingleFile>,
    new: bool,
) -> [String; 3] {
    let info_hash = entry.info_hash();
    let hash = info_hash.as_string();
    let category = details.category.as_str();
    let category_label = match details.category {
        TorrentCategory::None => String::new(),
        category => format!("{} · ", category.label()),
    };
    let search = escape(&crate::api::search_names(entry, details));
    let title = details.title.as_deref().unwrap_or_else(|| entry.name());
    let name = escape(title);
    let original = details
        .original_title
        .as_deref()
        .filter(|original| *original != title)
        .map(|value| format!(r#"<p class="sp-sub" translate="no">{}</p>"#, escape(value)))
        .unwrap_or_default();
    // The menu is filled from the page's #card-menu when opened (console.js);
    // the card carries only what differs.
    let description = details
        .description_url
        .as_deref()
        .map(|url| format!(r#" data-description="{}""#, escape(url)))
        .unwrap_or_default();
    let size = bytes(entry.total_len());
    // Watched sticks (as in the file list): beside a rewatch, or alone.
    let mark = |text: &str| format!(r#"<p class="sp-sub text-primary">{text}</p>"#);
    let choose = || format!("Choose a file to play from {name}");
    let (action_label, stopped) = match file {
        Some(SingleFile {
            stopped: Some(stopped),
            watched,
            ..
        }) => (
            format!("Resume or start over {name}"),
            if *watched && stopped.text != "Watched" {
                mark(&format!("{} · Watched", stopped.text))
            } else {
                mark(&stopped.text)
            },
        ),
        Some(SingleFile { watched: true, .. }) => (choose(), mark("Watched")),
        _ => (choose(), String::new()),
    };
    let cover = poster(
        info_hash,
        details.poster_url.as_deref(),
        details.category,
        "aspect-[2/3] w-full",
        "sp-ph",
    );
    // The quick action is the main task: a link for the player. A single file
    // gets its stream link, a multi-file torrent its playlist.
    let (link_label, link_file) = match file {
        Some(file) => (
            "Copy stream link",
            format!(r#" data-file="{}""#, file.index),
        ),
        None => ("Copy playlist link", String::new()),
    };
    // The magnet link is on the card once; the menu's copy button reads it there.
    let magnet = escape(&magnet_tail(entry));
    let new = if new {
        r#" <span class="badge badge-xs badge-info badge-soft">New</span>"#
    } else {
        ""
    };
    // A temporary torrent says so, and its menu offers Keep (console.js).
    let (temporary, marked) = if entry.is_temporary() {
        (
            " data-temporary",
            format!(r#"<p class="sp-sub text-warning" title="{TEMPORARY_NOTE}">{TEMPORARY}</p>"#),
        )
    } else {
        ("", String::new())
    };
    [
        format!(
            r#"<li id="torrent-{hash}" class="sp-card" data-category="{category}" data-search="{search}" data-magnet="{magnet}"{description}{temporary} data-preserve-attr="hidden data-new"><button type="button" class="sp-cover" aria-label="{action_label}" data-act="files">{cover}<span class="sp-veil" aria-hidden="true"><span class="btn btn-circle btn-primary btn-sm pointer-events-none sm:btn-lg">{files}</span></span></button><div class="sp-body"><div class="sp-text"><p class="sp-title"><a href="/ui/torrents/{hash}" translate="no">{name}</a>{new}</p>{original}{marked}<p class="sp-meta">"#,
            files = icons::glyph_in_hidden("file", 20),
        ),
        // The status has its own line, so no separator dot is needed after it.
        format!(r#"<span>{category_label}{size}</span>"#),
        format!(
            r#"{stopped}</div><button type="button" class="btn btn-ghost btn-sm btn-square touch:size-11" title="{link_label}" aria-label="{link_label} for {name}" data-act="link"{link_file}>{link}</button><details class="dropdown dropdown-end noscript:hidden" data-preserve-attr="open"><summary class="btn btn-ghost btn-sm btn-square list-none touch:size-11" aria-label="More actions for {name}">{more}</summary><ul class="menu dropdown-content sp-menu" data-ignore-morph></ul></details></div></li>"#,
            // The controls' aria-labels name them; their icons add nothing.
            link = icons::glyph_in_hidden("link", 16),
            more = icons::glyph_in_hidden("more", 18),
        ),
    ]
}

/// The "Now streaming" panel as it is now.
pub(super) async fn playback(engine: &Engine) -> String {
    let mut torrents = engine.list();
    torrents.retain(|torrent| !torrent.stream_statuses().is_empty());
    if torrents.is_empty() {
        return EMPTY_PLAYBACK.to_owned();
    }
    torrents.sort_unstable_by_key(TorrentHandle::info_hash);
    let mut samples = stream::iter(torrents.into_iter().map(|torrent| async move {
        let status = torrent.telemetry().await;
        (torrent, status)
    }))
    .buffered(8);
    let mut html = String::from(r#"<div id="playback" class="flex flex-col gap-4">"#);
    let threshold = Duration::from_micros(engine.config().sched.stall_ladder[2]);
    while let Some((torrent, status)) = samples.next().await {
        let hash = torrent.info_hash().as_string();
        let details = lock_free_details(&torrent);
        let name = escape(details.as_deref().unwrap_or(&torrent.meta().name));
        // A single file repeats the heading: its row offers a button instead.
        let single = single_file_index(
            torrent
                .meta()
                .files
                .iter()
                .map(|file| (file.padding, file.path.last())),
        )
        .is_some();
        // Only buffering sessions and no player: one slim row per file.
        let slim = status
            .as_ref()
            .is_ok_and(|status| status.streams.iter().all(|stream| stream.reader.prebuffer));
        let _ = write!(
            html,
            r#"<article id="playing-{hash}" class="flex flex-col gap-2" data-ih="{hash}"><div class="flex flex-wrap items-baseline justify-between gap-x-4 gap-y-1"><h3 class="{} font-semibold break-all" translate="no">{name}</h3>"#,
            if slim { "text-base" } else { "text-lg" }
        );
        if let Ok(status) = status {
            // The slim bar keeps just the file rows.
            if slim {
                html.push_str(r#"</div><ul class="flex flex-col gap-2">"#);
            } else {
                let _ = write!(
                    html,
                    r#"<p class="text-xs text-neutral-content/80">{} peers · ↓ {}/s torrent download</p></div><ul class="flex flex-col gap-2">"#,
                    status.connected,
                    bytes(status.download_bytes_per_sec)
                );
            }
            let min_window = engine.config().sched.min_window;
            for stream in status.streams {
                let reader = &stream.reader;
                let file = torrent.meta().file(reader.file).map_or_else(
                    || format!("File {}", reader.file.0),
                    |file| escape(&file.path.join("/")),
                );
                let state = if reader.prebuffer {
                    // The session's own figures; peeking does not extend its lease.
                    let (ready, ready_bytes, target, auto) =
                        torrent.prebuffer_peek(reader.file).map_or_else(
                            || {
                                let target = default_prebuffer_target(
                                    reader.needed_bps,
                                    stream.target_window_bytes.unwrap_or(min_window),
                                    reader.end.saturating_sub(reader.start),
                                );
                                (
                                    stream.buffer_ready_bytes >= target,
                                    stream.buffer_ready_bytes,
                                    target,
                                    None,
                                )
                            },
                            |p| {
                                (
                                    p.ready,
                                    p.ready_bytes,
                                    p.target_bytes,
                                    auto_choice(p.auto, p.seconds),
                                )
                            },
                        );
                    if ready {
                        "Ready to play".to_owned()
                    } else {
                        let auto = auto
                            .map(|choice| format!(" · {choice}"))
                            .unwrap_or_default();
                        format!(
                            "Buffering {}%{auto}",
                            crate::api::percent(ready, ready_bytes, target)
                        )
                    }
                } else {
                    match (reader.paused, reader.waiting) {
                        (true, _) => "Reader paused".to_owned(),
                        (_, Some(wait)) if wait >= threshold => {
                            format!("Stalled · {:.1}s", wait.as_secs_f32())
                        }
                        (_, Some(wait)) => format!("Waiting · {:.1}s", wait.as_secs_f32()),
                        _ => "Serving".to_owned(),
                    }
                };
                let at_least = if stream.buffer_scan_limited {
                    "≥ "
                } else {
                    ""
                };
                let ready = bytes(stream.buffer_ready_bytes);
                let target = stream
                    .target_window_bytes
                    .map(|target| format!(" / {} target", bytes(target)))
                    .unwrap_or_default();
                let meter = stream
                    .target_window_bytes
                    .filter(|target| *target > 0)
                    .map(|target| {
                        let percent = (stream.buffer_ready_bytes.min(target) * 100 / target).min(100);
                        format!(r#"<progress class="progress progress-primary w-full" max="100" value="{percent}" aria-label="Server buffer {percent} percent of target">{percent}%</progress>"#)
                    })
                    .unwrap_or_default();
                let seconds =
                    crate::telemetry::buffer_seconds(stream.buffer_ready_bytes, reader.needed_bps)
                        .map(|seconds| format!(" ({at_least}{seconds:.1} s)"))
                        .unwrap_or_default();
                let verdict = match reader.health {
                    StreamHealth::Ok => {
                        r#"<span class="badge badge-sm badge-success badge-soft">Speed OK</span>"#
                    }
                    health => health_badge(health),
                };
                let warning = if no_peers(status.connected, reader.download_bps, reader.age) {
                    format!(
                        r#"<p role="status" class="flex w-full items-start gap-1.5 font-medium text-[#ffbf5e]"><span class="mt-0.5 shrink-0">{}</span><span>{NO_PEERS_SHORT} <a class="underline" href="/ui/settings">Check settings</a></span></p>"#,
                        icons::icon(icons::ALERT, 16, false)
                    )
                } else if reader.health == StreamHealth::TooSlow {
                    format!(r#"<p class="font-medium text-[#ffbf5e]">{SLOW_WARNING}</p>"#)
                } else {
                    String::new()
                };
                let index = reader.file.0;
                let actions = stream_actions(index, reader.prebuffer, &file);
                // The file name reopens its playback dialog, where it already is.
                let title = if single {
                    format!(
                        r#"<button type="button" class="btn btn-sm btn-ghost px-2 text-neutral-content touch:h-11" aria-label="Playback link for {file}" data-act="reopen" data-file="{index}">{}Playback link</button>"#,
                        icons::glyph("play", 20)
                    )
                } else {
                    format!(
                        r#"<button type="button" class="inline-flex min-w-0 cursor-pointer items-center text-left font-medium break-all underline underline-offset-2 decoration-neutral-content/40 hover:decoration-neutral-content touch:min-h-11" title="Show the playback link" data-act="reopen" data-file="{index}"><span translate="no">{file}</span></button>"#
                    )
                };
                if slim {
                    let _ = write!(
                        html,
                        r#"<li class="flex flex-wrap items-center gap-x-3 gap-y-2 rounded-box bg-black/20 px-3 py-2 text-sm">{title}<span class="badge badge-sm badge-ghost">{state}</span><span class="flex-1"></span>{actions}{warning}</li>"#
                    );
                } else {
                    let _ = write!(
                        html,
                        r#"<li class="flex flex-col gap-2 rounded-box bg-black/20 p-3 text-sm"><div class="flex flex-wrap items-center gap-2">{title}<span class="badge badge-sm badge-ghost">{state}</span>{verdict}<span class="flex-1"></span>{actions}</div>{meter}<p class="text-xs text-neutral-content/80">{rates} · server buffer {at_least}{ready}{seconds}{target} · {} served</p>{warning}</li>"#,
                        bytes(reader.served),
                        rates = rates(reader.download_bps, reader.needed_bps),
                    );
                }
            }
            html.push_str("</ul>");
        } else {
            html.push_str(r#"</div><p class="text-sm text-neutral-content/80">Stream statistics temporarily unavailable.</p>"#);
        }
        html.push_str("</article>");
    }
    html.push_str("</div>");
    html
}

/// A panel row's buttons: Copy link, and Stop for a buffering session (a
/// player's stream ends when the player stops reading). `file` is the
/// escaped file name; the torrent is the row's article (`data-ih`).
fn stream_actions(index: u32, prebuffer: bool, file: &str) -> String {
    const BUTTON: &str = "btn btn-sm btn-outline border-neutral-content/40 text-neutral-content hover:border-neutral-content hover:bg-neutral-content/10 hover:text-neutral-content touch:h-11";
    let stop = if prebuffer {
        format!(
            r#"<button type="button" class="{BUTTON}" aria-label="Stop buffering {file}" title="Stop buffering" data-act="stop" data-file="{index}">{}Stop</button>"#,
            icons::icon(icons::SQUARE, 14, true)
        )
    } else {
        String::new()
    };
    format!(
        r#"<div class="flex gap-2"><button type="button" class="{BUTTON}" aria-label="Copy link for {file}" title="Copy stream link" data-act="link" data-file="{index}">{}Copy link</button>{stop}</div>"#,
        icons::glyph("link", 16)
    )
}

/// The magnet link of `entry` after its `xt` (the info hash), for a
/// `data-magnet`: console.js puts the hash back from the card's id or
/// `data-ih`, so the 40 digits are not on every card twice.
fn magnet_tail(entry: &Entry) -> String {
    let uri = crate::api::magnet_uri(entry);
    let head = format!("magnet:?xt=urn:btih:{}", entry.info_hash().as_string());
    uri.strip_prefix(&head)
        .map_or_else(|| uri.clone(), str::to_owned)
}

/// The display title of a running torrent, if one was set.
fn lock_free_details(torrent: &TorrentHandle) -> Option<String> {
    Entry::Active(torrent.clone()).details().title
}

pub(super) fn bytes(value: u64) -> String {
    match value {
        n if n >= 1 << 30 => format!("{:.1} GiB", n as f64 / (1_u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} MiB", n as f64 / (1_u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{:.1} KiB", n as f64 / (1_u64 << 10) as f64),
        n => format!("{n} B"),
    }
}

pub(super) fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
        .replace('{', "&#123;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Prebuffer;

    fn progress(ready: bool, health: StreamHealth, needed: Option<u64>) -> Prebuffer {
        Prebuffer {
            session_id: 1,
            shared: true,
            file_index: 2,
            start_bytes: 0,
            ready_bytes: if ready { 8 << 20 } else { 2 << 20 },
            target_bytes: 8 << 20,
            asked_bytes: 8 << 20,
            memory_limited: false,
            percent: if ready { 100 } else { 25 },
            ready,
            health: health.as_str(),
            needed_bytes_per_sec: needed,
            download_bytes_per_sec: 1 << 20,
            eta_ms: (!ready).then_some(5_500),
            auto: false,
            seconds: Some(4.0),
        }
    }

    /// An Auto session shows the seconds it chose while buffering, or that it
    /// is still measuring; a fixed length shows neither, and both read in
    /// Russian.
    #[test]
    fn auto_buffering_shows_its_choice() {
        let id = Id20::new([0xab; 20]);
        let chose = Prebuffer {
            auto: true,
            seconds: Some(11.6),
            ..progress(false, StreamHealth::Ok, Some(2 << 20))
        };
        let chose = prebuffer_progress(id, 2, Some(&chose), false);
        assert!(
            chose.contains("Buffering 25% · 2.0 MiB of 8.0 MiB · Auto: 12 s · about 6 s left"),
            "{chose}"
        );
        assert!(
            crate::i18n::russian_html(&chose).contains("Авто: 12 с"),
            "{chose}"
        );
        let measuring = Prebuffer {
            auto: true,
            seconds: None,
            ..progress(false, StreamHealth::Ok, None)
        };
        let measuring = prebuffer_progress(id, 2, Some(&measuring), false);
        assert!(measuring.contains(" · Auto: measuring · "), "{measuring}");
        assert!(
            crate::i18n::russian_html(&measuring).contains("Авто: измерение"),
            "{measuring}"
        );
        let fixed = prebuffer_progress(
            id,
            2,
            Some(&progress(false, StreamHealth::Ok, Some(2 << 20))),
            false,
        );
        assert!(!fixed.contains("Auto"), "{fixed}");
        let ready = Prebuffer {
            auto: true,
            ..progress(true, StreamHealth::Ok, Some(2 << 20))
        };
        assert!(!prebuffer_progress(id, 2, Some(&ready), false).contains("Auto"));
    }

    #[test]
    fn buffering_progress_polls_until_ready() {
        let id = Id20::new([0xab; 20]);
        let hash = id.as_string();
        let warming = prebuffer_progress(
            id,
            2,
            Some(&progress(false, StreamHealth::TooSlow, Some(2 << 20))),
            false,
        );
        assert!(warming.starts_with(r#"<div id="prebuffer-progress""#));
        assert!(warming.contains(&format!("@get('/ui/torrents/{hash}/prebuffer?file=2'")));
        assert!(warming.contains("data-on-interval__duration.1s"));
        assert!(warming.contains("Buffering 25% · 2.0 MiB of 8.0 MiB · about 6 s left"));
        assert!(warming.contains(r#"value="25""#));
        assert!(warming.contains("Download 1.0 MiB/s · needs 2.0 MiB/s"));
        assert!(warming.contains(SLOW_WARNING));
        assert!(warming.contains("Wait for buffering to finish for smooth start."));
        assert!(!warming.contains(NO_PEERS_WARNING));

        // No peers for a while: a warning instead of a neutral wait.
        let stalled = prebuffer_progress(
            id,
            2,
            Some(&progress(false, StreamHealth::Unknown, None)),
            true,
        );
        assert!(stalled.contains(NO_PEERS_WARNING) && stalled.contains(r#"href="/ui/settings""#));
        assert!(!stalled.contains("Wait for buffering"));
        assert!(stalled.contains("data-on-interval__duration.1s"));

        let ready = prebuffer_progress(id, 2, Some(&progress(true, StreamHealth::Ok, None)), true);
        assert!(!ready.contains("data-on-interval"));
        assert!(ready.contains("ready to play"));
        assert!(ready.contains("media rate not known yet"));
        assert!(!ready.contains(SLOW_WARNING));
        assert!(!ready.contains(NO_PEERS_WARNING));
        assert!(!ready.contains("Wait for buffering"));

        assert!(!warming.contains("Memory holds"));
        // The cache cannot hold all that was asked: say how much it holds.
        let limited = Prebuffer {
            asked_bytes: 20 << 20,
            memory_limited: true,
            ..progress(false, StreamHealth::Ok, Some(2 << 20))
        };
        let limited = prebuffer_progress(id, 2, Some(&limited), false);
        assert!(
            limited.contains("Memory holds 4 s of the 10 s asked."),
            "{limited}"
        );
        // Unknown rate: no seconds to give.
        let unknown = Prebuffer {
            memory_limited: true,
            ..progress(false, StreamHealth::Ok, None)
        };
        assert!(!prebuffer_progress(id, 2, Some(&unknown), false).contains("Memory holds"));

        let gone = prebuffer_progress(id, 2, None, false);
        assert!(gone.starts_with(r#"<div id="prebuffer-progress""#));
        assert!(!gone.contains("data-on-interval"));
    }

    #[test]
    fn js_in_attributes_embeds_only_the_canonical_hash() {
        // The hash is typed (the caller resolves the request's spelling to the
        // entry), so only its lowercase hex form can reach the JS string.
        let id = Id20::new([0xAB; 20]);
        let canonical = "ab".repeat(20);
        let poll = prebuffer_progress(
            id,
            0,
            Some(&progress(false, StreamHealth::Unknown, None)),
            false,
        );
        assert!(poll.contains(&format!("@get('/ui/torrents/{canonical}/prebuffer?file=0'")));
        let retry = prebuffer_retrying(id, 3, None);
        assert!(retry.contains(&format!(
            "@post('/ui/torrents/{canonical}/prebuffer?file=3'"
        )));
        assert!(retry.contains("Still loading the torrent…"));
        let entry = stored(
            id,
            &["a.mkv", "b.mkv"],
            vec!["udp://t.example:1337/announce?k=a&b=c".into()],
        );
        let link = playback_link(&PlaybackDialog {
            url: "http://x/stream/a",
            hash: id,
            entry: &entry,
            file: Some(0),
            expires_in: None,
            loopback: false,
            prebuffer: None,
            start_ms: None,
        });
        // The dialog's controls find the torrent in its data-ih (console.js
        // builds the URLs and accepts only 40 hex digits there).
        assert!(link.contains(&format!(r#"data-ih="{canonical}""#)));
        assert!(
            link.contains(r#"data-act="files">Back to files<"#)
                && link.contains(r#"data-act="magnet""#)
        );
        assert!(link.contains(r#"readonly value="http://x/stream/a""#));
        let library_magnet = magnet(&entry, &crate::api::magnet_uri(&entry));
        // Every quoted JS argument that names a torrent is exactly the hex form.
        for html in [&poll, &retry, &link, &library_magnet] {
            for part in html.split("/ui/torrents/").skip(1) {
                assert!(part.starts_with(&canonical), "{part}");
            }
        }
        assert!(prebuffer_failed("<b>").contains("&lt;b&gt;"));
    }

    fn stored(id: Id20, files: &[&str], trackers: Vec<String>) -> Entry {
        Entry::Stored(seedpipe_engine::TorrentRecord {
            info_hash: id,
            name: "Name & <More>".into(),
            details: TorrentDetails::default(),
            added_at: 0,
            trackers,
            piece_len: 1 << 18,
            pieces: 1,
            files: files
                .iter()
                .map(|name| seedpipe_engine::StoredFile {
                    path: vec![(*name).into()],
                    len: 1 << 20,
                    padding: false,
                })
                .collect(),
            resume: Vec::new(),
            watched: Vec::new(),
        })
    }

    #[test]
    fn magnet_links_encode_values_and_render_inert() {
        let id = Id20::new([0x01; 20]);
        let entry = stored(
            id,
            &["a.mkv"],
            vec![
                "udp://t.example:1337/announce?k=a&b=c".into(),
                "https://u.example/a".into(),
            ],
        );
        let uri = crate::api::magnet_uri(&entry);
        assert_eq!(
            uri,
            format!(
                "magnet:?xt=urn:btih:{}&dn=Name%20%26%20%3CMore%3E&tr=udp%3A%2F%2Ft.example%3A1337%2Fannounce%3Fk%3Da%26b%3Dc&tr=https%3A%2F%2Fu.example%2Fa",
                "01".repeat(20)
            )
        );
        let bare = stored(id, &["a.mkv"], Vec::new());
        assert_eq!(
            crate::api::magnet_uri(&bare),
            format!(
                "magnet:?xt=urn:btih:{}&dn=Name%20%26%20%3CMore%3E",
                "01".repeat(20)
            )
        );
        let dialog = magnet(&entry, &uri);
        assert!(dialog.contains("2 trackers"));
        assert!(dialog.contains("Name &amp; &lt;More&gt;"));
        assert!(dialog.contains("&amp;tr=udp"));
        // Even a single file's dialog leads back to its list (Start over, Forget).
        let link = playback_link(&PlaybackDialog {
            url: "http://x/stream/a",
            hash: id,
            entry: &entry,
            file: Some(0),
            expires_in: Some(7200),
            loopback: true,
            prebuffer: Some(PREBUFFER_STARTING),
            start_ms: None,
        });
        assert!(link.contains("Back to files"));
        assert!(link.contains("Expires in 2 hours."));
        assert!(link.contains("Starting to buffer"));
        assert!(
            link.contains(r#"data-magnet="&amp;dn=Name%20%26%20%3CMore%3E&amp;tr="#),
            "{link}"
        );
        // The magnet reaches the page only as an escaped attribute value.
        assert!(link.contains("&amp;dn=Name%20%26%20%3CMore%3E"));
        assert!(!link.contains("&dn="));
    }

    /// A slow magnet shows as a placeholder card while it resolves, then says
    /// it failed when the engine gives up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn magnets_being_added_show_as_placeholders() {
        // A tracker that accepts and never answers: no peer ever arrives.
        let tracker = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let tracker_addr = tracker.local_addr().expect("address");
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = tracker.accept().await {
                held.push(socket);
            }
        });
        let engine = Engine::start(seedpipe_engine::EngineConfig {
            dht: false,
            upnp: false,
            listen: "127.0.0.1:0".parse().ok(),
            metadata_timeout: Duration::from_millis(500),
            ..Default::default()
        })
        .await;
        let hash = Id20::new([0x0c; 20]);
        let link = seedpipe_engine::Link::parse(&format!(
            "magnet:?xt=urn:btih:{}&tr=http%3A%2F%2F{tracker_addr}%2Fannounce",
            hash.as_string()
        ))
        .expect("magnet");
        let adder = engine.clone();
        let add = tokio::spawn(async move {
            adder
                .add_link(&link, seedpipe_engine::AddOptions::default())
                .await
                .is_ok()
        });
        while !engine.is_resolving(&hash) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let adding = Adding::default();
        assert!(adding.cards(&engine).is_empty());
        adding.insert(hash, Some("Show <S01>".into()));
        let cards = adding.cards(&engine);
        assert_eq!(cards.len(), 1);
        assert!(
            cards[0].html.contains("Show &lt;S01&gt;")
                && cards[0].html.contains("Fetching details"),
            "{}",
            cards[0].html
        );
        assert_eq!(cards[0].id, format!("adding-{}", hash.as_string()));
        let library = library(&engine, &adding);
        assert!(library.html(Sort::Newest).contains("Fetching details"));
        assert!(!add.await.unwrap_or(true), "no metadata, no torrent");
        let cards = adding.cards(&engine);
        assert!(
            cards[0].html.contains("Could not get its details"),
            "{}",
            cards[0].html
        );
        engine.shutdown().await;
    }

    #[test]
    fn desktop_hls_adds_only_matroska_to_browser_playback() {
        assert!(!can_watch_in_browser("movie.mkv", false));
        assert!(can_watch_in_browser("movie.MKV", true));
        assert!(can_watch_in_browser("movie.mp4", false));
        assert!(!can_watch_in_browser("movie.avi", true));
    }

    #[test]
    fn files_list_media_first_in_episode_order() {
        let id = Id20::new([0x05; 20]);
        let files_of = |names: &[&str]| {
            files(
                &stored(id, names, Vec::new()),
                None,
                &no_subtitles,
                None,
                false,
            )
        };
        let list = files_of(&[
            "readme.nfo",
            "Show.S01E10.mkv",
            "Show.S01E2.mkv",
            "cover.jpg",
        ]);
        let at = |needle: &str| {
            list.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {list}"))
        };
        assert!(at("Show.S01E2.mkv") < at("Show.S01E10.mkv"));
        assert!(at("Show.S01E10.mkv") < at("Other files"));
        assert!(at("Other files") < at("cover.jpg"));
        assert!(at("cover.jpg") < at("readme.nfo"));
        // The heading separates only media from the rest.
        assert!(!files_of(&["b.mkv", "a.mkv"]).contains("Other files"));
        assert!(!files_of(&["b.txt", "a.nfo"]).contains("Other files"));
    }

    /// Play all shows for two files the browser plays, and starts where the
    /// TV app's main button does.
    #[test]
    fn play_all_starts_where_the_viewer_left_off() {
        let id = Id20::new([0x06; 20]);
        let hash = id.as_string();
        let names = ["E10.mp4", "notes.txt", "E2.mp4", "E1.mp4", "extra.mkv"];
        let Entry::Stored(mut record) = stored(id, &names, Vec::new()) else {
            unreachable!()
        };
        let start = |record: &seedpipe_engine::TorrentRecord| {
            let html = play_all(&hash, &record.files, Some(record), false);
            let at = html
                .find("watch?file=")
                .unwrap_or_else(|| panic!("no Play all: {html}"));
            assert!(html.contains("&amp;all=1\">"), "{html}");
            html[at + 11..]
                .split('&')
                .next()
                .unwrap_or_default()
                .to_owned()
        };
        // Nothing watched: the first episode (E1, file 3). MKV only with HLS.
        assert_eq!(start(&record), "3");
        let html = files(
            &Entry::Stored(record.clone()),
            None,
            &no_subtitles,
            None,
            false,
        );
        assert!(html.contains(">Play all</a></p>"), "{html}");
        let mark = |file, position_ms, at| seedpipe_engine::Resume {
            file,
            offset: 0,
            at,
            position_ms: Some(position_ms),
            duration_ms: Some(1_000_000),
            container_duration_ms: None,
        };
        // E1 finished: E2 next.
        record.resume = vec![mark(3, 990_000, 10)];
        assert_eq!(start(&record), "2");
        // E2 watched later (no mark left): E10 next.
        record.watched = vec![seedpipe_engine::Watched { file: 2, at: 20 }];
        assert_eq!(start(&record), "0");
        // A file stopped part-way wins: the latest one.
        record
            .resume
            .extend([mark(2, 300_000, 30), mark(0, 100_000, 25)]);
        assert_eq!(start(&record), "2");
        // The last episode watched: from the first again.
        record.resume.clear();
        record.watched = vec![seedpipe_engine::Watched { file: 0, at: 40 }];
        assert_eq!(start(&record), "3");
        // E1 and E2 watched, E1 again since: on with E10, in episode order.
        record.watched = vec![seedpipe_engine::Watched { file: 2, at: 20 }];
        record.resume = vec![mark(3, 990_000, 50)];
        assert_eq!(start(&record), "0");
        // The queue follows the lists; the last file has no next.
        assert_eq!(
            next_in_queue(&record.files, false, 2),
            Some((0, "E10.mp4".to_owned()))
        );
        assert_eq!(next_in_queue(&record.files, false, 0), None);
        assert_eq!(
            next_in_queue(&record.files, true, 0),
            Some((4, "extra.mkv".to_owned()))
        );
        // One file the browser plays: no Play all.
        let one = stored(id, &["a.mp4", "b.mkv", "a.txt"], Vec::new());
        assert!(play_all(&hash, &one.files(), None, false).is_empty());
        assert!(!files(&one, None, &no_subtitles, None, false).contains("Play all"));
    }

    #[test]
    fn single_file_detection_ignores_padding_and_sidecars() {
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let single = |files: &[String], padding: &[bool]| {
            single_file_index(
                files
                    .iter()
                    .zip(padding)
                    .map(|(name, &pad)| (pad, Some(name))),
            )
        };
        let movie = names(&["Movie.nfo", "Movie.mkv", "cover.jpg"]);
        assert_eq!(single(&movie, &[false; 3]), Some(1));
        let pack = names(&["a.mkv", "b.mkv"]);
        assert_eq!(single(&pack, &[false; 2]), None);
        assert_eq!(single(&pack, &[false, true]), Some(0));
        let text = names(&["notes.txt"]);
        assert_eq!(single(&text, &[false]), Some(0));
        assert_eq!(single(&names(&["a.txt", "b.txt"]), &[false; 2]), None);
    }

    fn card(entry: &Entry, file: Option<&SingleFile>) -> String {
        card_html(
            &card_parts(entry, &entry.details(), file, false),
            &entry.status(),
            entry,
        )
    }

    fn no_subtitles(_: &crate::Subtitle) -> String {
        unreachable!("no subtitles")
    }

    #[test]
    fn file_rows_mark_watched_files_and_link_subtitles() {
        let id = Id20::new([0x03; 20]);
        let entry = stored(
            id,
            &["E01.mkv", "E01.ru.srt", "E02.mkv", "E02.Movie & <x>.srt"],
            Vec::new(),
        );
        let Entry::Stored(mut record) = entry.clone() else {
            unreachable!()
        };
        record.set_watched(0, 5);
        record.set_watched(2, 6);
        // A rewatch of E02 part-way: still watched, and resumable.
        record.resume = vec![seedpipe_engine::Resume {
            file: 2,
            offset: 1 << 19,
            position_ms: Some(60_000),
            ..seedpipe_engine::Resume::default()
        }];
        let url = |sub: &crate::Subtitle| {
            format!("http://tv:7373/stream/x/{}.vtt?playback=a&b", sub.file)
        };
        let html = files(&entry, Some(&record), &url, None, false);
        let row = |name: &str| {
            html.split("<li")
                .find(|row| row.contains(name))
                .unwrap()
                .to_owned()
        };
        let first = row(">E01.mkv<");
        assert!(
            first.contains(r#"<span class="text-primary">Watched</span>"#),
            "{first}"
        );
        assert!(first.contains("Forget where"));
        assert!(first.contains(r#"<a class="link" href="http://tv:7373/stream/x/1.vtt?playback=a&amp;b" target="_blank" rel="noreferrer">Russian</a>"#), "{first}");
        let second = row(">E02.mkv<");
        assert!(
            second.contains("Stopped at 1:00 · Watched") && second.contains("Resume 1:00"),
            "{second}"
        );
        assert!(second.contains(">Movie &amp; &lt;x&gt;</a>"), "{second}");
        // Subtitle files are listed as files too, without links of their own.
        assert!(!row(">E01.ru.srt<").contains("Subtitles"));
    }

    #[test]
    fn single_file_cards_offer_resume_and_carry_the_magnet_once() {
        let id = Id20::new([0x02; 20]);
        let hash = id.as_string();
        let mut entry = stored(id, &["movie.mkv"], vec!["udp://t.example:1/a".into(); 3]);
        let Entry::Stored(record) = &mut entry else {
            unreachable!()
        };
        let mark = |offset, position_ms: Option<u64>| seedpipe_engine::Resume {
            file: 0,
            offset,
            at: 0,
            position_ms,
            duration_ms: position_ms.map(|_| 5_400_000),
            container_duration_ms: None,
        };
        // Under 1% without a time: the card opens the picker without a resume action.
        record.resume = vec![mark(1000, None)];
        let plain = SingleFile {
            index: 0,
            stopped: stopped(record.resume_of(0), 1 << 20),
            watched: false,
        };
        assert!(plain.stopped.is_none());
        let html = card(&entry, Some(&plain));
        assert!(html.starts_with(&format!(r#"<li id="torrent-{hash}" class="sp-card" data-category="none" data-search="name more" "#)), "{html}");
        assert!(html.contains(r#"aria-label="Choose a file to play from Name &amp; &lt;More&gt;" data-act="files">"#), "{html}");
        // About 1.5 KB a card, where inline handlers made it about 7.7 KB
        // (with the title's translate="no", which keeps it from translation).
        let bare = card(&stored(id, &["movie.mkv"], Vec::new()), Some(&plain));
        assert!(bare.len() < 1640, "{} bytes: {bare}", bare.len());
        assert_eq!(html.matches("data-magnet=").count(), 1);
        assert_eq!(html.matches("udp%3A%2F%2Ft.example").count(), 3);
        // Controls name their action for the page's one click handler: no
        // per-card scripts.
        // The menu is filled from the page's #card-menu when it opens, and
        // updates to the card leave it open and its items alone, but rename
        // its button (a title edit). Without scripting it is hidden
        // (Tailwind's noscript: variant).
        assert!(html.contains(r#"<details class="dropdown dropdown-end noscript:hidden" data-preserve-attr="open"><summary "#));
        assert!(
            html.contains(r#"aria-label="More actions for Name &amp; &lt;More&gt;">"#),
            "{html}"
        );
        assert!(html.contains(
            r#"<ul class="menu dropdown-content sp-menu" data-ignore-morph></ul></details>"#
        ));
        assert!(!html.contains(
            "<details class=\"dropdown dropdown-end noscript:hidden\" data-ignore-morph"
        ));
        assert!(
            include_str!("assets/app.css")
                .contains("@media (scripting:none){.noscript\\:hidden{display:none}}")
        );
        assert!(!html.contains("data-on:") && !html.contains("@post") && !html.contains("@get"));
        // A stored torrent has not started: no seeder count to show.
        assert!(html.contains(r#"title="Saved in the library. It starts when you press play."><span class="status bg-base-content/40" aria-hidden="true"></span>Not started</span><span>1.0 MiB</span></p>"#));
        assert!(!html.contains("seeder"));
        // The quick action copies the stream link; the magnet is in the menu only.
        assert!(html.contains(r#"title="Copy stream link" aria-label="Copy stream link for Name &amp; &lt;More&gt;" data-act="link" data-file="0">"#));
        assert!(!html.contains("Copy magnet link") && !html.contains("data-description"));
        // No poster: a placeholder with a glyph, not the title again.
        assert!(html.contains(r#"<div class="sp-ph bg-[#"#));
        assert!(html.contains(r##"<use href="#i-file"/>"##) && !html.contains("line-clamp-4"));

        // A reported time: the card opens the file list (Resume, Start over, Forget).
        let resumed = SingleFile {
            index: 0,
            stopped: stopped(Some(mark(0, Some(2_470_000))), 1 << 20),
            watched: false,
        };
        let html = card(&entry, Some(&resumed));
        assert!(html.contains("Stopped at 41:10 of 1:30:00"));
        assert!(html.contains(
            r#"aria-label="Resume or start over Name &amp; &lt;More&gt;" data-act="files">"#
        ));

        // Watched, its mark cleared: the card still opens the file list.
        let watched = SingleFile {
            index: 0,
            stopped: None,
            watched: true,
        };
        let html = card(&entry, Some(&watched));
        assert!(
            html.contains(r#"<p class="sp-sub text-primary">Watched</p>"#),
            "{html}"
        );
        assert!(html.contains(r#"data-act="files">"#) && !html.contains(r#"data-act="play""#));
        let details = entry.details();
        assert_ne!(
            card_key(&entry, &details, Some(&plain), false),
            card_key(&entry, &details, Some(&watched), false)
        );
        assert_ne!(
            card_key(&entry, &details, Some(&plain), false),
            card_key(&entry, &details, Some(&plain), true)
        );
        let rewatch = SingleFile {
            watched: true,
            ..resumed
        };
        let html = card(&entry, Some(&rewatch));
        assert!(
            html.contains("Stopped at 41:10 of 1:30:00 · Watched"),
            "{html}"
        );

        // Several files: the quick action copies the playlist link.
        let several = stored(id, &["a.mkv", "b.mkv"], Vec::new());
        let html = card(&several, None);
        assert!(html.contains(r#"title="Copy playlist link" aria-label="Copy playlist link for Name &amp; &lt;More&gt;" data-act="link">"#));
        let list = files(
            &entry,
            Some(&seedpipe_engine::TorrentRecord {
                resume: vec![mark(0, Some(2_470_000))],
                ..match &entry {
                    Entry::Stored(r) => r.clone(),
                    Entry::Active(_) => unreachable!(),
                }
            }),
            &no_subtitles,
            None,
            false,
        );
        assert!(
            list.contains("Resume 41:10")
                && list.contains("Start over")
                && list.contains("Forget where")
        );
        assert!(
            list.contains(r#"data-act="play" data-file="0" data-start="2470000">"#),
            "{list}"
        );
        // Names start with the visible text (WCAG 2.5.3) and name the file.
        assert!(
            list.contains(r#"aria-label="Resume 41:10, movie.mkv""#)
                && list.contains(r#"aria-label="Start over movie.mkv""#),
            "{list}"
        );
        assert!(
            list.starts_with(
                r#"
<div id="dialog-content""#
            ) && list.contains(&format!(r#"<div data-ih="{hash}">"#))
        );
        // VLC reports nothing: the offset and the container's duration give an
        // estimate, shown with ~, and Resume starts 10 s before it.
        let vlc = seedpipe_engine::Resume {
            offset: 1 << 19,
            container_duration_ms: Some(5_400_000),
            ..mark(1 << 19, None)
        };
        let stopped_vlc = stopped(Some(vlc), 1 << 20).unwrap();
        assert_eq!(stopped_vlc.text, "Stopped at ~45:00 of 1:30:00");
        assert_eq!(
            (stopped_vlc.at, stopped_vlc.start_ms()),
            (Some(2_700_000), Some(2_690_000))
        );
        let list = files(
            &entry,
            Some(&seedpipe_engine::TorrentRecord {
                resume: vec![vlc],
                ..match &entry {
                    Entry::Stored(r) => r.clone(),
                    Entry::Active(_) => unreachable!(),
                }
            }),
            &no_subtitles,
            None,
            false,
        );
        assert!(
            list.contains("Resume ~45:00") && list.contains(r#"data-start="2690000""#),
            "{list}"
        );
        assert!(!list.contains("role=\"alert\""));
        let failed = files(
            &entry,
            None,
            &no_subtitles,
            Some("Could not forget <where>"),
            false,
        );
        assert!(
            failed.contains(r#"role="alert""#) && failed.contains("Could not forget &lt;where&gt;")
        );
        assert!(!html.contains("/debug"));

        // Resuming a single file leads back to that list.
        let link = playback_link(&PlaybackDialog {
            url: "http://x/stream/a#t=2470",
            hash: id,
            entry: &entry,
            file: Some(0),
            expires_in: None,
            loopback: false,
            prebuffer: None,
            start_ms: Some(2_470_000),
        });
        assert!(link.contains("Back to files"));
    }

    #[test]
    fn continue_watching_opens_the_file_picker_and_forgets() {
        use seedpipe_engine::{Resume, ResumeItem};
        assert_eq!(continue_watching(&[]), NOTHING_TO_CONTINUE);
        let id = Id20::new([0x04; 20]);
        let hash = id.as_string();
        let item = |file: u32, files: usize, mark: Resume| ResumeItem {
            info_hash: id,
            name: "Pack & <Co>".into(),
            details: TorrentDetails {
                title: Some("Show <1>".into()),
                ..TorrentDetails::default()
            },
            files,
            file,
            path: vec!["Show".into(), format!("E0{file}.mkv")],
            len: 1000 << 20,
            mark: Resume { file, ..mark },
        };
        let vlc = item(
            3,
            8,
            Resume {
                offset: 500 << 20,
                container_duration_ms: Some(3_600_000),
                ..Resume::default()
            },
        );
        let player = item(
            0,
            1,
            Resume {
                offset: 10,
                position_ms: Some(4_141_000),
                duration_ms: Some(6_000_000),
                ..Resume::default()
            },
        );
        let bytes = item(
            5,
            8,
            Resume {
                offset: 400 << 20,
                ..Resume::default()
            },
        );
        // Under 1% and no time: nothing to show.
        let nothing = item(
            6,
            8,
            Resume {
                offset: 1 << 20,
                ..Resume::default()
            },
        );
        let html = continue_watching(&[vlc, player, bytes, nothing]);
        assert!(
            html.starts_with(r#"<section id="continue-watching" class="#),
            "{html}"
        );
        assert!(
            html.contains(r#"aria-labelledby="continue-heading""#)
                && html.contains(">Continue watching</h2>")
        );
        assert_eq!(html.matches("<li ").count(), 3);
        assert_eq!(html.matches(&format!(r#" data-ih="{hash}">"#)).count(), 3);
        assert_eq!(html.matches(r#"data-act="files">"#).count(), 3);
        assert!(!html.contains(r#"data-act="play""#) && !html.contains("data-start"));
        assert!(html.contains(">Stopped at ~30:00 of 1:00:00<") && html.contains(">E03.mkv<"));
        assert!(html.contains(">Stopped at 1:09:01 of 1:40:00<") && !html.contains(">E00.mkv<"));
        assert!(html.contains(">Watched to about 40%<") && html.contains(r#"value="40""#));
        // The picker buttons are named by what they show, episode included.
        assert_eq!(html.matches("aria-label=").count(), 3);
        // Dismissing forgets the mark in place: no dialog opens (WEB-14).
        assert!(html.contains(r#"data-act="dismiss" data-file="3">"#));
        assert!(!html.contains("dialog"));
        assert!(html.contains(r#"aria-label="Forget where Show &lt;1&gt;, E03.mkv stopped""#));
        assert!(html.contains(r#"aria-label="Forget where Show &lt;1&gt; stopped""#));
        assert!(!html.contains("<Co>") && !html.contains("Show <1>"));
    }

    #[test]
    fn playback_dialog_offers_handoff_and_says_the_size_once() {
        let id = Id20::new([0x03; 20]);
        let entry = stored(id, &["a.mkv"], Vec::new());
        let link = playback_link(&PlaybackDialog {
            url: "http://x/stream/a?t=1&s=2",
            hash: id,
            entry: &entry,
            file: Some(0),
            expires_in: None,
            loopback: false,
            prebuffer: None,
            start_ms: None,
        });
        assert_eq!(link.matches("1.0 MiB").count(), 1, "{link}");
        assert!(link.contains(r#"href="vlc://http://x/stream/a?t=1&amp;s=2""#));
        assert!(link.contains("data-show=\"!!navigator.share\""));
        assert!(link.contains(r#"data-on:focus="el.select()""#));
        // Copy feedback has a reserved line, so the dialog does not grow.
        assert!(link.contains(r#"class="min-h-5 text-sm text-success""#));
    }

    #[test]
    fn no_peers_warns_only_after_a_while() {
        assert!(!no_peers(0, 0, Duration::from_secs(5)));
        assert!(no_peers(0, 0, NO_PEERS_AFTER));
        assert!(!no_peers(1, 0, Duration::from_secs(60)));
        assert!(!no_peers(0, 1, Duration::from_secs(60)));
    }

    #[test]
    fn filters_show_every_category_and_count_matches() {
        let chips = category_filters();
        assert!(chips.contains(r#"value="" aria-label="All""#));
        assert!(chips.contains(r#"aria-label="Movie""#) && !chips.contains("Movies"));
        assert_eq!(
            chips.matches("type=\"radio\"").count(),
            TorrentCategory::OPTIONS.len() + 1
        );
        let summary = summary(2, 3 << 20);
        assert!(summary.ends_with(r#" data-all="2 torrents · 3.0 MiB">2 torrents · 3.0 MiB</p>"#));
    }

    fn item(id: &str, html: &str, added: u64, name: &str, size: u64) -> Item {
        Item {
            id: id.to_owned(),
            html: format!(r#"<li id="{id}">{html}</li>"#),
            added,
            name: name.to_owned(),
            size,
        }
    }

    #[test]
    fn library_updates_send_only_changed_cards() {
        let card = |n: u64, text: &str| item(&format!("torrent-{n}"), text, n, &format!("n{n}"), n);
        let summary = |n| format!(r#"<p id="library-summary">{n}</p>"#);
        let resume = NOTHING_TO_CONTINUE.to_owned();
        let library = |count, adding: Vec<Item>, cards: Vec<Item>| Library {
            summary: summary(count),
            adding,
            cards,
            resume: resume.clone(),
        };
        let old = library(2, Vec::new(), vec![card(1, "a"), card(2, "b")]);
        let sort = Sort::Newest;
        assert_eq!(old.clone().changes_since(&old, sort), Some(Vec::new()));
        let one = library(2, Vec::new(), vec![card(1, "a"), card(2, "B")]);
        assert_eq!(
            one.changes_since(&old, sort),
            Some(vec![Patch::Morph(r#"<li id="torrent-2">B</li>"#.into())])
        );
        // A new card is inserted at its place and marked new; the summary changes.
        let added = library(
            3,
            Vec::new(),
            vec![card(1, "a"), card(2, "b"), card(3, "c")],
        );
        assert_eq!(
            added.changes_since(&old, sort),
            Some(vec![
                Patch::Morph(summary(3)),
                Patch::Prepend(r#"<li data-new id="torrent-3">c</li>"#.into()),
            ])
        );
        assert_eq!(
            added.changes_since(&old, Sort::Size),
            added.changes_since(&old, Sort::Newest),
        );
        assert_eq!(
            added.changes_since(&old, Sort::Name),
            Some(vec![
                Patch::Morph(summary(3)),
                Patch::After(
                    "#torrent-2".into(),
                    r#"<li data-new id="torrent-3">c</li>"#.into()
                ),
            ])
        );
        // One went and another came: a removal and an insertion.
        let swapped = library(2, Vec::new(), vec![card(1, "a"), card(3, "c")]);
        assert_eq!(
            swapped.changes_since(&old, sort),
            Some(vec![
                Patch::Remove("#torrent-2".into()),
                Patch::Prepend(r#"<li data-new id="torrent-3">c</li>"#.into()),
            ])
        );
        let both = library(0, Vec::new(), vec![card(5, "e")]);
        let none = library(0, Vec::new(), vec![card(6, "f")]);
        assert_eq!(
            none.changes_since(&old, sort),
            Some(vec![
                Patch::Morph(summary(0)),
                Patch::Remove("#torrent-2,#torrent-1".into()),
                Patch::Prepend(r#"<li data-new id="torrent-6">f</li>"#.into()),
            ])
        );
        assert!(both.changes_since(&none, sort).is_some());
        // Kept items that change order (a renamed title under Name) need the
        // whole list.
        let renamed = library(
            2,
            Vec::new(),
            vec![item("torrent-1", "a", 1, "z", 1), card(2, "b")],
        );
        assert_eq!(renamed.changes_since(&old, Sort::Name), None);
        assert!(renamed.changes_since(&old, Sort::Newest).is_some());
        let strip = Library {
            resume: "<section id=\"continue-watching\">x</section>".into(),
            ..old.clone()
        };
        assert_eq!(
            strip.changes_since(&old, sort),
            Some(vec![Patch::Morph(
                "<section id=\"continue-watching\">x</section>".into()
            )])
        );
        // A placeholder that registers becomes a card with another element id:
        // the placeholder goes and the card comes.
        let placeholder = |text: &str| item("adding-0", text, 0, "", 0);
        let fetching = library(2, vec![placeholder("…")], old.cards.clone());
        let registered = library(
            3,
            Vec::new(),
            vec![card(0, "x"), card(1, "a"), card(2, "b")],
        );
        assert_eq!(
            registered.changes_since(&fetching, Sort::Name),
            Some(vec![
                Patch::Morph(summary(3)),
                Patch::Remove("#adding-0".into()),
                Patch::Prepend(r#"<li data-new id="torrent-0">x</li>"#.into()),
            ])
        );
        let failed = Library {
            adding: vec![placeholder("failed")],
            ..fetching.clone()
        };
        assert_eq!(
            failed.changes_since(&fetching, sort),
            Some(vec![Patch::Morph(
                r#"<li id="adding-0">failed</li>"#.into()
            )])
        );
        let alone = library(0, vec![placeholder("…")], Vec::new());
        assert!(alone.html(sort).contains(r#"<li id="adding-0">"#));
        let empty = library(0, Vec::new(), Vec::new());
        assert_eq!(empty.changes_since(&old, sort), None);
        assert_eq!(old.changes_since(&empty, sort), None);
        assert!(empty.html(sort).contains("No torrents yet"));
        assert!(old.html(sort).starts_with(r#"<div id="library""#));
        assert!(old.html(sort).contains(r#"<section id="continue-watching" hidden></section><p id="library-summary">2</p><ul id="library-list""#));
    }

    #[test]
    fn the_library_sorts_newest_name_or_size() {
        let lib = Library {
            summary: String::new(),
            adding: vec![item("adding-9", "p", 0, "", 0)],
            cards: vec![
                item("torrent-a", "a", 30, "episode 10", 5),
                item("torrent-b", "b", 10, "episode 9", 7),
                item("torrent-c", "c", 20, "alpha", 1),
            ],
            resume: String::new(),
        };
        let order = |sort| {
            lib.ordered(sort)
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            order(Sort::Newest),
            ["adding-9", "torrent-a", "torrent-c", "torrent-b"]
        );
        assert_eq!(
            order(Sort::Name),
            ["adding-9", "torrent-c", "torrent-b", "torrent-a"]
        );
        assert_eq!(
            order(Sort::Size),
            ["adding-9", "torrent-b", "torrent-a", "torrent-c"]
        );
        assert_eq!(Sort::parse(Some("name")), Sort::Name);
        assert_eq!(Sort::parse(Some("rating")), Sort::Newest);
        assert_eq!(Sort::parse(None), Sort::Newest);
        assert!(
            sort_options(Sort::Size)
                .contains(r#"<option value="size" selected>Largest first</option>"#)
        );
        // Choosing a sort reorders the list at once, in place: an Apply
        // button nobody noticed left the menu saying one order and the list
        // showing another. No page load (WCAG 3.2.2: an arrow key on a closed
        // select would load one); Apply is only for a page without scripts.
        // The browser must not restore a choice over a list it does not
        // describe (autocomplete).
        let html = page(false, "", "", Sort::Size, "", "");
        assert!(html.contains(&format!(r#"<select id="library-sort" name="sort" class="select w-auto" autocomplete="off" data-bind:sort data-on:change="const u = new URL(location.href); u.searchParams.set('sort', $sort); history.replaceState(history.state, '', u); {}"><option"#, super::super::EVENTS)), "{html}");
        // The `sort` signal starts in the page's order; the stream reads it.
        assert!(
            html.contains("_dialogLoading: false, sort: 'size'}"),
            "{html}"
        );
        assert!(
            html.contains(
                r#"</select>
          <noscript><button class="btn" type="submit">Apply</button></noscript>"#
            ),
            "{html}"
        );
        assert!(!html.contains("requestSubmit"));
        // The stream in the new order replaces the old one: its URL is the
        // same (the order is in the `sort` signal), so Datastar ends the old
        // one by itself, and the live check knows the select's stream.
        assert!(html.contains(&format!(r#"<main id="main" class="mx-auto flex max-w-6xl flex-col gap-6 px-4 py-5 sm:px-6 sm:py-8" data-init="{}">"#, super::super::EVENTS)), "{html}");
        assert_eq!(super::super::EVENTS, "@get('/ui/events')");
        assert!(
            html.contains(
                "evt.detail.el?.matches?.('#main, #library-sort, [data-events-reconnect]')"
            ),
            "{html}"
        );
        // The page's empty message lines take no room (empty:hidden), and so
        // do the ones the server sends in their place.
        assert!(
            html.contains(r#"<p id="message" role="status" class="text-sm empty:hidden"></p>"#),
            "{html}"
        );
        assert!(
            html.contains(
                r#"<p id="add-message" role="alert" class="text-sm text-error empty:hidden"></p>"#
            ),
            "{html}"
        );
        assert!(
            message("", false).contains("empty:hidden") && add_error("").contains("empty:hidden")
        );
        // No single-key shortcut takes focus (WCAG 2.1.4).
        assert!(!html.contains("aria-keyshortcuts"));
        assert!(!include_str!("assets/console.js").contains(r#"evt.key === "/""#));
    }

    #[test]
    fn browsers_play_mp4_webm_ogg_and_audio_but_not_mkv() {
        for name in [
            "a.mp4", "A.M4V", "b.webm", "c.ogv", "d.mp3", "e.flac", "f.opus",
        ] {
            assert!(browser_playable(name), "{name}");
        }
        // QuickTime (`video/quicktime`, sent with nosniff) Firefox refuses.
        for name in ["a.mkv", "b.avi", "c.ts", "mp4", "d.srt", "e.mov"] {
            assert!(!browser_playable(name), "{name}");
        }
        assert!(audio_only("x.MP3") && audio_only("x.oga") && !audio_only("x.mp4"));
        // `.ogg` is often Theora video: a <video> plays it, and Ogg audio too.
        assert!(browser_playable("x.ogg") && !audio_only("x.ogg"));
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_796_172_748), "2026-12-02");
        assert_eq!(date(951_782_400), "2000-02-29");
    }

    #[test]
    fn health_badges_and_the_default_target() {
        assert!(health_badge(StreamHealth::TooSlow).contains("badge-warning\">Slow connection"));
        assert!(health_badge(StreamHealth::Marginal).contains("badge-soft\">Marginal speed"));
        assert_eq!(health_badge(StreamHealth::Ok), "");
        assert_eq!(health_badge(StreamHealth::Unknown), "");
        const MIB: u64 = 1 << 20;
        assert_eq!(
            default_prebuffer_target(None, 64 * MIB, u64::MAX),
            10_000_000
        );
        assert_eq!(
            default_prebuffer_target(Some(1000), 64 * MIB, u64::MAX),
            MIB
        );
        assert_eq!(
            default_prebuffer_target(Some(4_000_000), 18 * MIB, u64::MAX),
            18 * MIB
        );
        assert_eq!(default_prebuffer_target(None, 64 * MIB, 3000), 3000);
        assert_eq!(crate::api::percent(false, 0, 0), 100);
        assert_eq!(crate::api::percent(false, 999, 1000), 99);
        assert_eq!(crate::api::percent(false, 5000, 1000), 99);
        assert_eq!(crate::api::percent(true, 0, 1000), 100);
        assert_eq!(crate::api::percent(false, 250, 1000), 25);
    }

    /// The notice of a newer release escapes what GitHub named, opens the
    /// release page apart from the console, and is hidden only by script, for
    /// that version alone.
    #[test]
    fn the_update_notice_escapes_and_dismisses_per_version() {
        assert_eq!(update_notice(None), "");
        let release = crate::update::Release {
            version: "9.0.0\"<b>'".to_owned(),
            url: "https://github.com/x?a=1&b=2".to_owned(),
        };
        let html = update_notice(Some(&release));
        assert!(html.starts_with(r#"<div id="update-notice" role="status" class="alert alert-info alert-soft hidden" data-version="9.0.0&quot;&lt;b&gt;&#39;" data-class:hidden="localStorage.getItem('seedpipe-update-dismissed') === el.dataset.version">"#), "{html}");
        assert!(html.contains(r#"seedpipe <span class="font-mono" translate="no">9.0.0&quot;&lt;b&gt;&#39;</span> is out."#), "{html}");
        assert!(html.contains(r#"<a class="link" href="https://github.com/x?a=1&amp;b=2" target="_blank" rel="noopener noreferrer">What's new</a>"#), "{html}");
        assert!(!html.contains("<b>"), "{html}");
        assert!(html.contains("localStorage.setItem('seedpipe-update-dismissed', notice.dataset.version); notice.remove()"), "{html}");
    }
}
