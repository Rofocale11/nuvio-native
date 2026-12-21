//! **The PMS shim.** An in-process HTTP server on 127.0.0.1 that answers the subset of the Plex
//! Media Server REST dialect the PlxNative front end requests (`tests/mock_pms.py` is the field
//! spec; `docs/pms-api.md` the protocol), backed by Stremio addons. The front end registers it as
//! its one server and never learns it is not Plex — see `docs/nuvio/ARCHITECTURE.md`.
//!
//! Mapping:
//! - sections `1` Movies and `2` TV Shows list the first movie/series catalog;
//! - Home hubs are Continue Watching plus one hub per home catalog (`/hubs/nuvio/{i}`, paged);
//! - a Stremio title, a season and an episode each get a stable numeric ratingKey ([`store::Keys`]);
//! - a movie's or episode's `Media[]` is its playable streams, best first ([`media`]); a Part key
//!   redirects to the stream's real URL;
//! - movie and show detail rows can add TMDB cast, trailer and related-title metadata when
//!   `TMDB_API_KEY` is configured; the addon crate performs those requests through its existing
//!   HTTP client;
//! - the transcoder decision always answers direct play; watch state is kept locally.
//!
//! Side API for the front end's own Nuvio screens (not PMS): `/nuvio/streams?ratingKey=` lists
//! the classified streams, `/nuvio/select?ratingKey=&index=` moves one to `Media[0]`.

/// The ratingKey newtype and the synthetic key space (TMDB bases, trailer
/// clips). Declared first so every other module names keys through it.
pub mod rating_key;
pub mod shim_account;
/// Pure profile-roster, avatar and settings rules behind both the Plex dialect and the Nuvio
/// management routes.
pub mod shim_profiles;
pub mod shim_backend;
pub mod shim_fake;
pub mod shim_flight;
pub mod shim_http;
pub mod shim_livetv;
pub mod shim_media;
// pure choice of a show's next episode from watch state + addon meta, used by the
// `includeOnDeck` branch of the detail read. Fork-owned so it never meets an upstream merge.
pub mod shim_on_deck;
pub mod shim_pms;
pub mod shim_probe;
pub mod shim_store;
/// One-time pre-redb migration readers (keys.tsv, watch.json, JSONL caches, session file),
/// collected so their removal gate is one file. See the module doc.
pub(crate) mod legacy;
pub mod shim_subtitle_cache;
pub mod shim_subs;
pub mod shim_trailer;
pub mod shim_core;
// catalog pages survive a TV relaunch for one 15-minute window, keyed by the addon
// fingerprint and the installed manifests' catalog declarations so a change always misses.
pub mod shim_catalog_cache;
// per-profile Home catalogue show/hide + order (Settings > Home catalogues): the
// record, its merge rule and the list lens, in a fork-owned file beside the cache.
pub mod shim_catalog_prefs;
// Nuvio collections storage and (in later slices) sync/resolution service.
pub mod shim_collections;
// best-effort crowd-sourced outro timestamps for titles whose file has no
// chapter atoms. Kept in its own file so the merge surface is this one line plus a field and a
// routing branch in shim_pms.rs.
pub mod shim_credits;
pub mod shim_introdb;
// permanent IMDb -> TMDB id lookups (DETAIL-LATENCY Stage 2C). A new fork-owned
// file keeps the only upstream edit in shim_pms.rs to visibility and four routed call sites.
pub mod shim_tmdb_ids;
// carry the played source across episodes of a series, so Next keeps the
// season-pack torrent instead of falling to a higher-ranked (and often expired) debrid URL.
pub mod shim_source_memory;
// the Under posters details line words Length and Age rating from the row. A thin catalog entry
// (Nuvio's TMDB catalogs send no runtime and no rating) borrows them from the title's own meta,
// fetched once off the request path and cached in the same MetaCache a detail open reads.
pub mod shim_facts;

pub use shim_backend::{AddonBackend, Backend, CatalogInfo};
pub use shim_core::{start, start_on, Config, Handle, MACHINE_ID};
