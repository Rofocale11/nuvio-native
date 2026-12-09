//! The shim's ratingKey, as a transparent newtype over the `i64` it has always
//! been on the wire and in storage.
//!
//! A ratingKey is spelled decimal everywhere it leaves this crate (JSON
//! `ratingKey` strings, `/library/metadata/{rk}` paths) and stored as slot
//! indices or decimal map keys inside `shim_store`. Wrapping the integer in
//! [`RatingKey`] changes only the type the shim's internal APIs carry: the
//! `Display` spelling is exactly `i64`'s decimal rendering and `FromStr`
//! accepts exactly what `parse::<i64>()` accepted, so no wire byte and no
//! stored byte moves. Part ids (`ratingKey * PART_STRIDE + idx`, in
//! `shim_media`) and the trailer Part ids (`clip * 1000 + 998/999`) keep their
//! values; they unwrap `.0` at the one arithmetic site each.
//!
//! The synthetic key space lives here too: the TMDB movie/show/person/
//! collection bases a billion apart, and the trailer clip range above them.
//! Ranges stay bounded above by the next base, so a key from one family never
//! decodes as another, and trailer index 0 is still the historical
//! `5B + parent` key a stored row round-trips through.

use std::fmt;
use std::str::FromStr;

/// A ratingKey issued or recognised by the shim. Transparent: the wrapped
/// `i64` is the whole value, spelled the way the wire has always spelled it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RatingKey(pub i64);

impl fmt::Display for RatingKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for RatingKey {
    type Err = std::num::ParseIntError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse::<i64>().map(RatingKey)
    }
}

/// Synthetic related-movie keys: `1B + tmdb movie id`.
pub(crate) const TMDB_FALLBACK_KEY_BASE: RatingKey = RatingKey(1_000_000_000);
/// Synthetic related-show keys: `2B + tmdb show id`. A billion above the movie
/// base so the two decoders cannot alias (TMDB movie ids already pass 100,000).
pub(crate) const TMDB_SHOW_KEY_BASE: RatingKey = RatingKey(2_000_000_000);
/// Synthetic cast-and-crew person keys: `3B + tmdb person id`.
pub(crate) const TMDB_PERSON_KEY_BASE: RatingKey = RatingKey(3_000_000_000);
/// Synthetic TMDB collection keys: `4B + tmdb collection id`.
pub(crate) const TMDB_COLLECTION_KEY_BASE: RatingKey = RatingKey(4_000_000_000);
/// Trailer clip keys: `5B + parent + index * TRAILER_KEY_SPAN`. A billion above
/// every title/person/collection key, so a clip key never decodes as one.
pub(crate) const TRAILER_KEY_BASE: RatingKey = RatingKey(5_000_000_000);

/// Width of one trailer index's slot above the previous one: index 0 is the
/// historical `5B + parent`, so a stored key still round-trips, and every
/// later index is far from any title/person/collection key.
pub(crate) const TRAILER_KEY_SPAN: i64 = 10_000_000_000;

/// How many trailer clip rows one title may advertise.
pub(crate) const MAX_TRAILERS: usize = 12;

impl RatingKey {
    fn offset_in(&self, lo: RatingKey, hi: RatingKey) -> Option<u64> {
        (lo.0..hi.0)
            .contains(&self.0)
            .then_some((self.0 - lo.0) as u64)
    }

    /// The TMDB movie id behind a synthetic related-movie key, bounded above
    /// by the show base.
    pub(crate) fn synthetic_tmdb_id(&self) -> Option<u64> {
        self.offset_in(TMDB_FALLBACK_KEY_BASE, TMDB_SHOW_KEY_BASE)
    }

    /// The TMDB show id behind a synthetic related-show key, bounded above by
    /// the person base, or a person key would decode as the show a billion
    /// ids below it.
    pub(crate) fn synthetic_show_tmdb_id(&self) -> Option<u64> {
        self.offset_in(TMDB_SHOW_KEY_BASE, TMDB_PERSON_KEY_BASE)
    }

    /// The TMDB person id behind a synthetic person key, bounded above by the
    /// collection base so a collection page is never mistaken for a person.
    pub(crate) fn synthetic_person_id(&self) -> Option<u64> {
        self.offset_in(TMDB_PERSON_KEY_BASE, TMDB_COLLECTION_KEY_BASE)
    }

    /// The TMDB collection id behind a synthetic collection key, bounded
    /// above by the trailer base so a trailer clip key (5B+) never decodes
    /// as a collection.
    pub(crate) fn synthetic_collection_id(&self) -> Option<u64> {
        self.offset_in(TMDB_COLLECTION_KEY_BASE, TRAILER_KEY_BASE)
    }

    /// The clip key for trailer `index` of `parent`.
    pub(crate) fn trailer_at(parent: RatingKey, index: usize) -> RatingKey {
        RatingKey(TRAILER_KEY_BASE.0 + parent.0 + index as i64 * TRAILER_KEY_SPAN)
    }

    /// `(parent, index)` behind any trailer clip key.
    pub(crate) fn trailer_key_parts(&self) -> Option<(RatingKey, usize)> {
        let offset = self.0.checked_sub(TRAILER_KEY_BASE.0)?;
        if offset < 0 {
            return None;
        }
        let index = (offset / TRAILER_KEY_SPAN) as usize;
        let parent = offset % TRAILER_KEY_SPAN;
        (index < MAX_TRAILERS).then_some((RatingKey(parent), index))
    }

    /// The parent title key behind the FIRST trailer clip key (`5B..10B`), so
    /// a parent's own key (up to ~4B synthetic) round-trips and no collection,
    /// person or title key can alias into the clip range.
    #[allow(dead_code)] // test-pinned round-trip helper; the pitch path reads parts directly
    pub(crate) fn trailer_parent_rk(&self) -> Option<RatingKey> {
        self.trailer_key_parts()
            .filter(|(_, index)| *index == 0)
            .map(|(parent, _)| parent)
    }

    /// The parent title and trailer index behind a trailer **Part** id
    /// (`clip * 1000 + 998/999`), or `None` for any other part. The Part id is
    /// not itself a ratingKey, so it arrives as the bare integer it always was.
    pub(crate) fn trailer_part_at(pid: i64) -> Option<(RatingKey, usize)> {
        let (clip, slot) = (pid / 1000, pid % 1000);
        if slot != 998 && slot != 999 {
            return None;
        }
        RatingKey(clip).trailer_key_parts()
    }
}

/// The clip key for trailer `index` of `parent`.
pub(crate) fn trailer_rk_at(parent: RatingKey, index: usize) -> RatingKey {
    RatingKey::trailer_at(parent, index)
}

/// `(parent, index)` behind any trailer clip key.
pub(crate) fn trailer_key_parts(rk: &RatingKey) -> Option<(RatingKey, usize)> {
    rk.trailer_key_parts()
}

/// The parent title key behind the FIRST trailer clip key (`5B..10B`).
#[allow(dead_code)] // see the method above
pub(crate) fn trailer_parent_rk(rk: &RatingKey) -> Option<RatingKey> {
    rk.trailer_parent_rk()
}

/// The parent title and trailer index behind a trailer **Part** id.
pub(crate) fn trailer_part_at(pid: i64) -> Option<(RatingKey, usize)> {
    RatingKey::trailer_part_at(pid)
}
