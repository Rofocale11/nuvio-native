//! Nuvio profile management for Settings, over the in-process shim.
//!
//! The screens crate may not name `pmsshim` (it is a lower layer), so this module owns the DTOs
//! and the registered control exactly the way `super::nuvio::AddonControl` owns addon flips. The
//! app registers the implementation at boot; before that the control is quiet, never panicking.
//!
//! Every account write is a FULL roster or FULL settings blob — the public API deletes omitted
//! slots and replaces whole blobs — so the screen sends the complete list it read.

use super::client::QueryBuilder;
use super::Client;

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct ProfileView {
    pub profile_index: u32,
    pub name: String,
    pub uses_primary_addons: bool,
    pub avatar_id: Option<String>,
    pub avatar_url: String,
    pub avatar_color_hex: Option<String>,
    pub pin_enabled: bool,
    pub tv_locked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct AvatarView {
    pub id: String,
    pub display_name: String,
    pub url: String,
    pub bg_color: Option<String>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ProfileEditView {
    pub profile_index: u32,
    pub name: String,
    pub uses_primary_addons: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_color_hex: Option<String>,
}

impl Client {
    pub fn nuvio_profiles(&self) -> Option<Vec<ProfileView>> {
        if !self.is_nuvio() { return None; }
        let bytes = self.get_bytes("/nuvio/profiles")?;
        let body: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        serde_json::from_value(body.get("profiles")?.clone()).ok()
    }

    pub fn nuvio_avatars(&self) -> Option<Vec<AvatarView>> {
        if !self.is_nuvio() { return None; }
        let bytes = self.get_bytes("/nuvio/avatars")?;
        let body: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        serde_json::from_value(body.get("avatars")?.clone()).ok()
    }

    pub fn nuvio_save_profiles(&self, profiles: &[ProfileEditView]) -> bool {
        if !self.is_nuvio() { return false; }
        let Ok(roster) = serde_json::to_string(&serde_json::json!({"profiles": profiles})) else { return false };
        let path = QueryBuilder::new("/nuvio/profiles").str("roster", &roster).build();
        self.body_2xx(&path, crate::http::Method::Post, &[]).is_some()
    }

    pub fn nuvio_delete_profile(&self, index: u32) -> bool {
        if !self.is_nuvio() { return false; }
        self.body_2xx(&format!("/nuvio/profiles/{index}/delete"), crate::http::Method::Post, &[]).is_some()
    }

    pub fn nuvio_forgot_pin(&self, index: u32) -> bool {
        if !self.is_nuvio() { return false; }
        let path = QueryBuilder::new("/nuvio/profile-pin/forgot").int("index", index as i64).build();
        self.body_2xx(&path, crate::http::Method::Post, &[]).is_some()
    }

    pub fn nuvio_verify_pin(&self, index: u32, pin: &str) -> bool {
        if !self.is_nuvio() { return false; }
        let path = QueryBuilder::new("/nuvio/profile-pin").int("index", index as i64)
            .str("pin", pin).build();
        let Some(bytes) = self.get_bytes(&path) else { return false };
        serde_json::from_slice::<serde_json::Value>(&bytes)
            .is_ok_and(|v| v["ok"] == true && v["locked"] == true)
    }

    pub fn nuvio_set_pin(&self, index: u32, pin: Option<&str>, current: Option<&str>) -> bool {
        if !self.is_nuvio() { return false; }
        let mut q = QueryBuilder::new("/nuvio/profile-pin").int("index", index as i64);
        match pin {
            Some(p) => q = q.str("pin", p),
            None => q = q.str("clear", "1"),
        }
        if let Some(current) = current { q = q.str("current", current); }
        self.body_2xx(&q.build(), crate::http::Method::Post, &[]).is_some()
    }
}

/// The control the app registers at boot. Screens call these on a press; the app runs the HTTP
/// work. A missing registration reads as an empty roster and a refused write.
pub trait ProfileControl: Send + Sync {
    fn profiles(&self) -> Vec<ProfileView>;
    fn avatars(&self) -> Vec<AvatarView>;
    fn save(&self, profiles: &[ProfileEditView]) -> bool;
    fn delete(&self, index: u32) -> bool;
    /// `current` is required by the shim when a verifier already exists. The first PIN on a
    /// profile has none to check and is set before the remote changes hands.
    fn set_pin(&self, index: u32, pin: Option<&str>, current: Option<&str>) -> bool;
    fn forgot_pin(&self, index: u32) -> bool;
}

static CONTROL: std::sync::OnceLock<std::sync::Arc<dyn ProfileControl>> = std::sync::OnceLock::new();

/// **No HTTP on the frame thread.** The screen reads this snapshot; `refresh()` fills it on a
/// worker and bumps the generation so the page can rebuild on its next tick. A debug build aborts
/// the process on a frame-thread blocking call, which is exactly what a direct `control.profiles()`
/// from a screen did.
#[derive(Default)]
struct Snapshot {
    profiles: Vec<ProfileView>,
    avatars: Vec<AvatarView>,
}

static SNAPSHOT: std::sync::RwLock<Snapshot> = std::sync::RwLock::new(Snapshot {
    profiles: Vec::new(),
    avatars: Vec::new(),
});
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// A refresh was asked for while one was already in flight. The in-flight fetch may have read
/// state from before the ask (a write landing mid-fetch), so dropping the ask ships stale rows
/// until something else refreshes — and a page mount does not. The worker loops while this is
/// set instead of publishing once and going quiet.
static REFRESH_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Which kind of write the Settings screens last asked the control to run — the screen reads
/// [`write_outcome`] after the refresh that follows a write lands, so a refusal (a wrong
/// current PIN, a rejected roster) can be told from success instead of looking identical.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteKind {
    Save,
    Delete,
    Pin,
    ForgotPin,
    /// The two entries of a new PIN disagreed — decided locally on the screen, never by the
    /// control, so no write was attempted.
    PinMismatch,
}

static WRITE_STATE: std::sync::Mutex<(u64, Option<WriteKind>)> = std::sync::Mutex::new((0, None));

fn note_write(kind: WriteKind, ok: bool) {
    if let Ok(mut slot) = WRITE_STATE.lock() {
        slot.0 += 1;
        slot.1 = if ok { None } else { Some(kind) };
    }
}

/// The write sequence and the kind of the last write when it FAILED (`None` after a success
/// or before any write). Peeking, not taking: a refresh can publish twice for one write (the
/// dirty-flag refetch), and taking on the first would let the second publish clear a failure
/// the screen never got to show. The screen compares the sequence against the one it last
/// consumed, so each outcome is shown exactly once.
pub fn write_outcome() -> (u64, Option<WriteKind>) {
    WRITE_STATE.lock().map(|slot| *slot).unwrap_or((0, None))
}

fn publish(profiles: Vec<ProfileView>, avatars: Vec<AvatarView>) {
    if let Ok(mut snap) = SNAPSHOT.write() {
        snap.profiles = profiles;
        snap.avatars = avatars;
    }
    GENERATION.fetch_add(1, std::sync::atomic::Ordering::Release);
}

pub fn register_control(control: std::sync::Arc<dyn ProfileControl>) {
    let _ = CONTROL.set(control);
}

pub fn profiles() -> Vec<ProfileView> {
    SNAPSHOT.read().map(|s| s.profiles.clone()).unwrap_or_default()
}

pub fn avatars() -> Vec<AvatarView> {
    SNAPSHOT.read().map(|s| s.avatars.clone()).unwrap_or_default()
}

pub fn generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

/// The snapshot row for the slot a stored profile uuid names (`nuvio-profile-<n>`), if the
/// snapshot holds it. Display surfaces that read the owner-published profile (built from the
/// roster at sign-in/switch time) ask here for the name/avatar the account holds NOW.
pub fn profile_for_uuid(uuid: &str) -> Option<ProfileView> {
    let slot = slot_of(uuid)?;
    profiles().into_iter().find(|p| p.profile_index == slot)
}

/// Test seam, mirroring `session::publish_profile_for_test`: publish a snapshot directly so a
/// screen test can step the generation a worker refresh would have landed.
#[cfg(any(test, feature = "test-support"))]
pub fn publish_for_test(profiles: Vec<ProfileView>, avatars: Vec<AvatarView>) {
    // Mirrors `publish_seat_for_test`: the snapshot is process-global, so a publisher must
    // hold the serial lock — and restore the previous snapshot before dropping it, or every
    // later test in the binary inherits this one's roster.
    plx_base::testlock::assert_held("nuvio profiles snapshot fixture");
    publish(profiles, avatars);
}

/// Whether a snapshot has ever been published. A screen that reads an empty roster before the
/// first publish cannot tell "still loading" from "the account has no profiles to show", and
/// the writes that page offers are full-roster replacements — so it must treat empty as
/// not-yet-loaded and keep its writes disabled until this answers true.
pub fn loaded() -> bool {
    generation() > 0
}

/// Ask for a fresh snapshot on a worker. At most one refresh is in flight; a caller that
/// arrives while one runs sets [`REFRESH_DIRTY`] so the worker fetches once more before it
/// publishes its final answer instead of dropping the ask. Never call the control directly
/// from a screen or a tick.
pub fn refresh() {
    let Some(control) = CONTROL.get().cloned() else { return };
    use std::sync::atomic::Ordering;
    if REFRESHING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_err() {
        REFRESH_DIRTY.store(true, Ordering::Release);
        return;
    }
    let spawned = plx_base::task::spawn("nuvio-profiles", move || {
        loop {
            REFRESH_DIRTY.store(false, Ordering::Release);
            let profiles = control.profiles();
            let avatars = control.avatars();
            publish(profiles.clone(), avatars);
            sync_session_tiles(&profiles);
            if !REFRESH_DIRTY.load(Ordering::Acquire) { break; }
        }
        REFRESHING.store(false, Ordering::Release);
        // A caller that raced the store above set the dirty flag after the worker's last
        // check; without this re-ask its refresh would be lost exactly as before.
        if REFRESH_DIRTY.swap(false, Ordering::AcqRel) { refresh(); }
    }).is_some();
    if !spawned {
        REFRESHING.store(false, Ordering::Release);
        REFRESH_DIRTY.store(false, Ordering::Release);
    }
}

/// Mirror the freshest snapshot rows into the persisted session's tiles, seated user and
/// cached switch records. Those records are what the boot picker seeds from, what a stored
/// boot resumes as, and what offline seating republishes — all built from the roster at
/// sign-in/switch time, so a rename or avatar change made in Settings otherwise surfaced
/// only after a restart's fresh fetch. Display fields only (`title`/`thumb`): identity,
/// tokens, the owner-set `protected` flag and server records are the session owner's, and
/// this queued edit merges under IO against the current record, discarding itself across an
/// account change once a populated account was captured (the `queue_update` contract). An
/// empty fetch syncs nothing — it is a failed read, never a roster of nobody. Best-effort
/// display state: a refused queue is dropped until the next refresh (boot, write, Retry)
/// re-runs the sync — the named loss class.
fn sync_session_tiles(profiles: &[ProfileView]) {
    if profiles.is_empty() { return; }
    // Nothing persisted to mirror into yet (boot before the owner fills the cache, before a
    // first sign-in): queueing against an empty captured account would lose the mismatch
    // guard (`queue_update` only discards on client/token mismatch when the capture is
    // populated), and a sign-in landing meanwhile could apply this roster's rows to the new
    // account's tiles — slot uuids collide across accounts by design. The login/boot
    // refresh re-runs this sync with a populated cache. An already-mirrored roster queues
    // nothing either (`learn_server_key`'s pre-check pattern).
    let peeked = super::session::peek();
    if peeked.client_id.is_empty() && peeked.account_token.is_empty() { return; }
    if with_profile_tiles(&peeked, profiles).is_none() { return; }
    let rows = profiles.to_vec();
    let _ = super::session::queue_update(move |cur| with_profile_tiles(cur, &rows));
}

/// [`sync_session_tiles`]' edit, pure so it is gradable without a store: the current record
/// with every row the snapshot names applied to the tile, seated user and cached switch
/// record of the same `nuvio-profile-<n>` uuid, or `None` when nothing would change (no
/// write, no generation bump). Rows with no tile invent none.
fn with_profile_tiles(cur: &super::session::Session, rows: &[ProfileView]) -> Option<super::session::Session> {
    if rows.is_empty() { return None; }
    let mut next = cur.clone();
    let mut changed = false;
    for row in rows {
        let uuid = format!("nuvio-profile-{}", row.profile_index);
        let name = (!row.name.is_empty()).then_some(row.name.as_str());
        for tile in next.home_users.iter_mut().filter(|u| u.uuid == uuid) {
            if let Some(name) = name.filter(|n| tile.title != *n) {
                tile.title = name.to_string();
                changed = true;
            }
            if tile.thumb != row.avatar_url {
                tile.thumb = row.avatar_url.clone();
                changed = true;
            }
        }
        let mut apply = |title: &mut String, thumb: &mut String| {
            if let Some(name) = name.filter(|n| title.as_str() != *n) {
                *title = name.to_string();
                changed = true;
            }
            if thumb.as_str() != row.avatar_url.as_str() {
                *thumb = row.avatar_url.clone();
                changed = true;
            }
        };
        if next.user.uuid == uuid { apply(&mut next.user.title, &mut next.user.thumb); }
        for creds in next.profiles.iter_mut().filter(|c| c.uuid == uuid) {
            apply(&mut creds.user.title, &mut creds.user.thumb);
        }
    }
    changed.then_some(next)
}

/// Run one write off the frame, record whether the control accepted it, then refresh the
/// snapshot so a later tick shows the result (or the error).
fn write<F>(kind: WriteKind, job: F) -> bool
where F: FnOnce(&std::sync::Arc<dyn ProfileControl>) -> bool + Send + 'static {
    let Some(control) = CONTROL.get().cloned() else { return false };
    plx_base::task::spawn("nuvio-profiles-write", move || {
        let ok = job(&control);
        note_write(kind, ok);
        refresh();
    }).is_some()
}

pub fn save(rows: &[ProfileEditView]) -> bool {
    let rows = rows.to_vec();
    write(WriteKind::Save, move |control| control.save(&rows))
}

pub fn delete(index: u32) -> bool {
    write(WriteKind::Delete, move |control| control.delete(index))
}

pub fn set_pin(index: u32, pin: Option<&str>, current: Option<&str>) -> bool {
    let pin = pin.map(str::to_string);
    let current = current.map(str::to_string);
    write(WriteKind::Pin, move |control| control.set_pin(index, pin.as_deref(), current.as_deref()))
}

/// Arm the QR reset on a worker, then the caller opens the existing QR sign-in screen. The
/// verifier is cleared only after that QR is approved by the account.
pub fn forgot_pin(index: u32) -> bool {
    write(WriteKind::ForgotPin, move |control| control.forgot_pin(index))
}

/// The slot a stored Nuvio profile uuid names (`nuvio-profile-<n>`), or `None` for any other
/// identity — non-Nuvio profiles simply have no TV PIN on this fork.
fn slot_of(uuid: &str) -> Option<u32> {
    uuid.strip_prefix("nuvio-profile-").and_then(|s| s.parse::<u32>().ok())
        .filter(|n| (1..=6).contains(n))
}

/// True when a durable TV PIN verifier exists for the slot named by a stored Nuvio profile.
/// Unlike upstream's auto-sign-in decision this does NOT depend on `boot_shows_picker`, which is
/// false when auto sign-in is on — that combination used to walk straight into a locked profile.
fn tv_pin_locked_in(store: Option<&plx_nuvio_store::Store>, uuid: &str) -> bool {
    let Some(index) = slot_of(uuid) else { return false };
    store.is_some_and(|s| plx_nuvio_store::pins::get(s, index).is_some())
}

pub fn tv_pin_locked(uuid: &str) -> bool {
    tv_pin_locked_in(plx_nuvio_store::get(), uuid)
}

/// Test-support: open (or reuse) the process store at `dir` and seed a TV PIN verifier for
/// the slot `uuid` names, so another crate's tests can exercise the stale-roster predicates
/// without depending on the store crate across a layer boundary.
#[cfg(any(test, feature = "test-support"))]
pub fn seed_tv_pin_for_test(dir: &std::path::Path, uuid: &str, pin: &str) -> bool {
    let Some(index) = slot_of(uuid) else { return false };
    let Ok(opened) = plx_nuvio_store::Store::open_at(&dir.join("t.redb")) else { return false };
    let store = match plx_nuvio_store::install(opened.clone()) {
        Ok(()) => opened,
        Err(existing) => existing,
    };
    let Some(verifier) = plx_nuvio_store::pins::PinVerifier::new(pin) else { return false };
    plx_nuvio_store::pins::put(&store, index, &verifier).is_ok()
}

/// Test-support: remove the verifier [`seed_tv_pin_for_test`] seeded for `uuid`'s slot.
#[cfg(any(test, feature = "test-support"))]
pub fn clear_tv_pin_for_test(uuid: &str) -> bool {
    let (Some(index), Some(store)) = (slot_of(uuid), plx_nuvio_store::get()) else { return false };
    plx_nuvio_store::pins::remove(store, index).is_ok()
}

/// Does `pin` open the slot named by `uuid`? A slot with no verifier accepts anything — there
/// is nothing to check — which mirrors the shim's own `pin_allows`. The session layer's
/// offline activation asks this so a stale cached roster cannot seat a TV-locked slot on the
/// pick alone.
pub fn tv_pin_allows(uuid: &str, pin: Option<&str>) -> bool {
    let Some(index) = slot_of(uuid) else { return true };
    let Some(store) = plx_nuvio_store::get() else { return true };
    match plx_nuvio_store::pins::get(store, index) {
        None => true,
        Some(verifier) => pin.is_some_and(|p| verifier.verify(p)),
    }
}

/// The boot gate: force the who's-watching picker only for a Nuvio slot with a TV PIN verifier.
/// Non-Nuvio identities are left to upstream's own picker decision.
fn must_show_picker_in(store: Option<&plx_nuvio_store::Store>, uuid: &str) -> bool {
    uuid.starts_with("nuvio-profile-") && tv_pin_locked_in(store, uuid)
}

pub fn must_show_picker(uuid: &str) -> bool {
    must_show_picker_in(plx_nuvio_store::get(), uuid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_control_is_quiet_until_the_app_registers_it() {
        assert!(profiles().is_empty());
        assert!(avatars().is_empty());
        assert!(!save(&[]));
        assert!(!delete(2));
        assert!(!set_pin(2, Some("1234"), None));
        assert!(!forgot_pin(2));
        // No verifier: the roster may not have landed yet, but an unlocked profile keeps auto sign-in.
        assert!(!must_show_picker("nuvio-profile-1"));
    }

    #[test]
    fn a_durable_tv_pin_verifier_forces_the_picker() {
        // A LOCAL store: installing the process-global one here would make every later session
        // test read install preferences from it instead of the file they assert on.
        let dir = std::env::temp_dir().join(format!("nuvio-plex-pin-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap();
        let verifier = plx_nuvio_store::pins::PinVerifier::new("1234").unwrap();
        plx_nuvio_store::pins::put(&store, 3, &verifier).unwrap();
        assert!(tv_pin_locked_in(Some(&store), "nuvio-profile-3"));
        assert!(must_show_picker_in(Some(&store), "nuvio-profile-3"));
        plx_nuvio_store::pins::remove(&store, 3).unwrap();
        assert!(!must_show_picker_in(Some(&store), "nuvio-profile-3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fresh_snapshot_row_rewrites_only_the_display_fields_of_its_records() {
        use super::super::session::{HomeUserRef, ProfileCreds, Session, UserRef};
        let cur = Session {
            home_users: vec![
                HomeUserRef { id: 1, uuid: "nuvio-profile-1".into(), title: "Old".into(),
                    thumb: "old.png".into(), protected: true, admin: true, ..Default::default() },
                HomeUserRef { id: 2, uuid: "nuvio-profile-2".into(), title: "Kids".into(),
                    thumb: "kids.png".into(), ..Default::default() },
            ],
            user: UserRef { uuid: "nuvio-profile-1".into(), title: "Old".into(),
                thumb: "old.png".into(), token: "tok".into(), ..Default::default() },
            profiles: vec![ProfileCreds {
                uuid: "nuvio-profile-1".into(),
                user: UserRef { uuid: "nuvio-profile-1".into(), title: "Old".into(),
                    thumb: "old.png".into(), token: "tok".into(), ..Default::default() },
                pin: Some(super::super::session::PinVerifier::new("1234")),
                ..Default::default()
            }],
            ..Default::default()
        };
        let rows = vec![ProfileView { profile_index: 1, name: "Renamed".into(),
            avatar_url: "new.png".into(), ..Default::default() }];
        let next = with_profile_tiles(&cur, &rows).expect("a rename is a change");
        assert_eq!(next.home_users[0].title, "Renamed");
        assert_eq!(next.home_users[0].thumb, "new.png");
        assert!(next.home_users[0].protected && next.home_users[0].admin && next.home_users[0].id == 1,
            "identity and lock fields are the session owner's, never the snapshot's");
        assert_eq!(next.home_users[1].title, "Kids", "unnamed rows are untouched");
        assert_eq!(next.user.title, "Renamed");
        assert_eq!(next.user.thumb, "new.png");
        assert_eq!(next.user.token, "tok", "credentials are never rewritten here");
        assert_eq!(next.profiles[0].user.title, "Renamed");
        assert_eq!(next.profiles[0].user.thumb, "new.png");
        assert!(with_profile_tiles(&next, &rows).is_none(), "already in sync: no write, no generation bump");
        assert!(with_profile_tiles(&cur, &[]).is_none(), "an empty fetch is a failed read, never a roster of nobody");
        let stranger = vec![ProfileView { profile_index: 9, name: "Ghost".into(),
            avatar_url: "g.png".into(), ..Default::default() }];
        assert!(with_profile_tiles(&cur, &stranger).is_none(), "a row with no record invents none");
        assert!(next.profiles[0].pin.as_ref().is_some_and(|p| p.verify("1234")),
            "the cached switch PIN verifier rides along untouched");
        // An empty name never blanks a title; an empty avatar_url is the no-avatar answer
        // (the shim's avatar_url derivation treats "" the same way) and clears the thumb.
        let blank = vec![ProfileView { profile_index: 2, name: String::new(),
            avatar_url: String::new(), ..Default::default() }];
        let blanked = with_profile_tiles(&next, &blank).expect("clearing a thumb is a change");
        assert_eq!(blanked.home_users[1].title, "Kids", "an empty name keeps the old title");
        assert_eq!(blanked.home_users[1].thumb, "", "an empty avatar_url clears the thumb");
    }

    #[test]
    fn a_full_roster_payload_has_six_slots_and_no_pin_fields() {
        let profiles: Vec<ProfileEditView> = (1..=6)
            .map(|i| ProfileEditView {
                profile_index: i,
                name: format!("Profile {i}"),
                uses_primary_addons: i % 2 == 0,
                avatar_id: Some("avatar_lalo".into()),
                avatar_url: Some("https://example.invalid/a.png".into()),
                avatar_color_hex: None,
            })
            .collect();
        let edits: Vec<_> = profiles
            .iter()
            .map(|p| ProfileEditView { avatar_url: None, ..p.clone() })
            .collect();
        let body = serde_json::to_value(&edits).expect("the edit view serializes");
        let rows = body.as_array().unwrap();
        assert_eq!(rows.len(), 6, "a full roster carries six slots");
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row["profile_index"], i as u32 + 1);
            assert_eq!(row["name"], format!("Profile {}", i + 1));
            assert!(row.get("pin_enabled").is_none(), "the server owns PIN fields");
            assert!(row.get("avatar_url").is_none(), "the caller's avatar_url never leaves the device");
            assert_eq!(row["avatar_id"], "avatar_lalo");
        }
    }

    #[test]
    fn slot_indices_outside_one_to_six_are_refused() {
        assert_eq!(slot_of("nuvio-profile-1"), Some(1));
        assert_eq!(slot_of("nuvio-profile-6"), Some(6));
        for bad in ["nuvio-profile-0", "nuvio-profile-7", "nuvio-profile-x", "other"] {
            assert_eq!(slot_of(bad), None, "{bad}");
        }
    }
}
