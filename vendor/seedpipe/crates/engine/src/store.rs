//! Persistence seam (DESIGN §11.1): what the engine keeps across restarts.
//!
//! The engine calls a [`MetaStore`] from blocking threads only, never from an actor
//! or the reactor. [`NoStore`] keeps nothing and is what one-shot commands use.

use std::collections::HashMap;

use seedpipe_wire::Id20;

use crate::meta::{FileInfo, Meta};

/// A file of a stored torrent, enough to list it without the info dictionary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFile {
    pub path: Vec<String>,
    pub len: u64,
    pub padding: bool,
}

/// How far a stream may move after a player reported its time before that
/// time is dropped as stale.
const RESUME_KEEP_BYTES: u64 = 32 << 20;

/// Where a player last was in one file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resume {
    pub file: u32,
    /// File-relative byte offset.
    pub offset: u64,
    /// Unix seconds.
    pub at: u64,
    /// Playback time the player reported when it stopped. Cleared once the
    /// stream moves on, since it no longer matches `offset`.
    pub position_ms: Option<u64>,
    /// The file's playback duration, as a player reported it.
    pub duration_ms: Option<u64>,
    /// The duration read from the file's container header (MKV/WebM, MP4/MOV),
    /// for players that report nothing. `Some(0)` once the header was read and
    /// held none, so it is not read again; `None` while not read yet.
    pub container_duration_ms: Option<u64>,
}

impl Resume {
    /// Where playback can resume, in milliseconds: the player's report, else
    /// the byte offset scaled by a known duration. `None` without either.
    pub fn time_ms(&self, file_len: u64) -> Option<u64> {
        self.position_ms.or_else(|| {
            let duration = self.duration()?;
            (file_len > 0).then(|| {
                let at = u128::from(self.offset.min(file_len)) * u128::from(duration)
                    / u128::from(file_len);
                at as u64
            })
        })
    }

    /// Whether [`Resume::time_ms`] is an estimate from the byte offset rather
    /// than a time a player reported.
    pub fn time_is_estimated(&self, file_len: u64) -> bool {
        self.position_ms.is_none() && self.time_ms(file_len).is_some()
    }

    /// The file's playback duration: the player's report, else the container's.
    pub fn duration(&self) -> Option<u64> {
        self.duration_ms
            .or(self.container_duration_ms)
            .filter(|&d| d > 0)
    }

    /// How far into the file this mark is, 0 to 100: a player's reported time
    /// over the duration when both are known, else the byte offset over the
    /// file's length. `None` for an empty file without a reported time.
    pub fn percent(&self, file_len: u64) -> Option<u8> {
        let (at, total) = match (self.position_ms, self.duration()) {
            (Some(at), Some(total)) => (at, total),
            _ if file_len > 0 => (self.offset, file_len),
            _ => return None,
        };
        Some((u128::from(at.min(total)) * 100 / u128::from(total)) as u8)
    }

    /// Whether the file counts as watched to the end, so it leaves "Continue
    /// watching": a reported time at [`FINISHED_TIME_PERCENT`] of a known
    /// duration, else a byte offset at [`FINISHED_OFFSET_PERCENT`] of the file
    /// (higher: a player buffers ahead of the picture, and the tail holds
    /// credits and, for MP4, often the index).
    pub fn is_finished(&self, file_len: u64) -> bool {
        match (self.position_ms, self.duration()) {
            (Some(at), Some(total)) => {
                u128::from(at) * 100 >= u128::from(total) * u128::from(FINISHED_TIME_PERCENT)
            }
            _ => {
                file_len > 0
                    && u128::from(self.offset) * 100
                        >= u128::from(file_len) * u128::from(FINISHED_OFFSET_PERCENT)
            }
        }
    }

    /// Whether the mark is worth offering to resume: not finished, and with a
    /// reported time past zero or at least 1% read. A mark from a player that
    /// only read the headers and the first minute of a large file is not, even
    /// when a container duration turns its offset into an estimated time.
    pub fn in_progress(&self, file_len: u64) -> bool {
        !self.is_finished(file_len)
            && (self.position_ms.is_some_and(|ms| ms > 0)
                || (file_len > 0 && u128::from(self.offset) * 100 >= u128::from(file_len)))
    }
}

/// A file watched to the end. It stays watched when a later stream goes back
/// (a peek at an earlier scene, a rewatch): only forgetting the file or an
/// explicit "mark unwatched" clears it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watched {
    pub file: u32,
    /// When it was first marked, in Unix seconds.
    pub at: u64,
}

/// A reported time at this share of the duration counts as finished.
pub const FINISHED_TIME_PERCENT: u8 = 95;
/// A byte offset at this share of the file counts as finished.
pub const FINISHED_OFFSET_PERCENT: u8 = 97;

/// A torrent's user-assigned library category.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TorrentCategory {
    #[default]
    None,
    Movie,
    Series,
    Music,
    Other,
}

impl TorrentCategory {
    pub const OPTIONS: [Self; 5] = [
        Self::None,
        Self::Movie,
        Self::Series,
        Self::Music,
        Self::Other,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Movie => "movie",
            Self::Series => "series",
            Self::Music => "music",
            Self::Other => "other",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "No category",
            Self::Movie => "Movie",
            Self::Series => "Series",
            Self::Music => "Music",
            Self::Other => "Other",
        }
    }
}

impl std::str::FromStr for TorrentCategory {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::OPTIONS
            .into_iter()
            .find(|category| category.as_str() == value)
            .ok_or("category must be movie, series, music, other or none")
    }
}

/// Optional display information supplied when registering a torrent.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct TorrentDetails {
    #[serde(default)]
    pub category: TorrentCategory,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_url: Option<String>,
}

impl TorrentDetails {
    /// Drops `email` parameters from the poster URL: Lampa adds its account's
    /// address to the posters it links, which no image host needs. The rest of
    /// the URL stays as it is. Returns whether there was one.
    pub fn remove_poster_email(&mut self) -> bool {
        let Some(url) = &self.poster_url else {
            return false;
        };
        let (rest, fragment) = match url.split_once('#') {
            Some((rest, fragment)) => (rest, Some(fragment)),
            None => (url.as_str(), None),
        };
        let Some((base, query)) = rest.split_once('?') else {
            return false;
        };
        let is_email = |pair: &&str| {
            let name = pair.split_once('=').map_or(*pair, |(name, _)| name);
            name.eq_ignore_ascii_case("email")
        };
        if !query.split('&').any(|pair| is_email(&pair)) {
            return false;
        }
        let kept: Vec<&str> = query.split('&').filter(|pair| !is_email(pair)).collect();
        let mut clean = base.to_owned();
        if !kept.is_empty() {
            clean.push('?');
            clean.push_str(&kept.join("&"));
        }
        if let Some(fragment) = fragment {
            clean.push('#');
            clean.push_str(fragment);
        }
        self.poster_url = Some(clean);
        true
    }
}

/// Everything about a torrent except its piece hashes: what listing, status and
/// playlists need, so a restored torrent costs only this until it is first used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentRecord {
    pub info_hash: Id20,
    pub name: String,
    pub details: TorrentDetails,
    /// Unix seconds.
    pub added_at: u64,
    pub trackers: Vec<String>,
    pub piece_len: u32,
    pub pieces: u32,
    pub files: Vec<StoredFile>,
    /// At most one entry per file, newest last.
    pub resume: Vec<Resume>,
    /// Files watched to the end, at most one entry per file.
    pub watched: Vec<Watched>,
}

impl TorrentRecord {
    pub fn from_meta(meta: &Meta, added_at: u64) -> Self {
        Self {
            info_hash: meta.info_hash,
            name: meta.name.clone(),
            details: TorrentDetails::default(),
            added_at,
            trackers: meta.trackers.clone(),
            piece_len: meta.geometry.piece_len(),
            pieces: meta.geometry.num_pieces(),
            files: meta.files.iter().map(StoredFile::from).collect(),
            resume: Vec::new(),
            watched: Vec::new(),
        }
    }

    /// Whether the resume marks and watched files equal `other`'s: what a
    /// write of this record makes durable.
    pub fn same_marks(&self, other: &Self) -> bool {
        self.resume == other.resume && self.watched == other.watched
    }

    /// Total payload bytes.
    pub fn total_len(&self) -> u64 {
        self.files.iter().map(|f| f.len).sum()
    }

    /// Record where a stream is in `file`. Returns whether anything changed. A
    /// known duration is kept; a reported position is dropped once the stream
    /// has moved, as it no longer describes where the viewer is. A mark that
    /// reaches the end marks the file watched.
    pub fn set_resume(&mut self, r: Resume) -> bool {
        let changed = self.put_resume(r);
        self.watch_if_finished(r.file, r.at) || changed
    }

    fn put_resume(&mut self, r: Resume) -> bool {
        match self.resume.iter_mut().find(|x| x.file == r.file) {
            Some(x) if x.offset == r.offset => false,
            Some(x) => {
                // A reported time survives small moves (a player draining its
                // connection after it stopped); real playback moves further.
                let moved = x.offset.abs_diff(r.offset) > RESUME_KEEP_BYTES;
                *x = Resume {
                    duration_ms: r.duration_ms.or(x.duration_ms),
                    container_duration_ms: r.container_duration_ms.or(x.container_duration_ms),
                    position_ms: if moved {
                        r.position_ms
                    } else {
                        r.position_ms.or(x.position_ms)
                    },
                    ..r
                };
                true
            }
            None => {
                self.resume.push(r);
                true
            }
        }
    }

    /// Record the time a player reported when it stopped. Returns whether
    /// anything changed. A time at the end marks the file watched.
    pub fn set_resume_time(
        &mut self,
        file: u32,
        position_ms: u64,
        duration_ms: Option<u64>,
        at: u64,
    ) -> bool {
        let changed = self.put_resume_time(file, position_ms, duration_ms, at);
        self.watch_if_finished(file, at) || changed
    }

    fn put_resume_time(
        &mut self,
        file: u32,
        position_ms: u64,
        duration_ms: Option<u64>,
        at: u64,
    ) -> bool {
        match self.resume.iter_mut().find(|x| x.file == file) {
            Some(x) => {
                let next = Resume {
                    position_ms: Some(position_ms),
                    duration_ms: duration_ms.or(x.duration_ms),
                    at,
                    ..*x
                };
                let changed =
                    (x.position_ms, x.duration_ms) != (next.position_ms, next.duration_ms);
                *x = next;
                changed
            }
            None => {
                self.resume.push(Resume {
                    file,
                    offset: 0,
                    at,
                    position_ms: Some(position_ms),
                    duration_ms,
                    container_duration_ms: None,
                });
                true
            }
        }
    }

    /// Forget where `file` stopped. Returns whether there was a mark.
    pub fn clear_resume(&mut self, file: u32) -> bool {
        let before = self.resume.len();
        self.resume.retain(|x| x.file != file);
        self.resume.len() != before
    }

    pub fn resume_of(&self, file: u32) -> Option<Resume> {
        self.resume.iter().copied().find(|r| r.file == file)
    }

    /// Forget where `file` stopped and that it was watched. Returns whether
    /// there was either.
    pub fn forget(&mut self, file: u32) -> bool {
        let mark = self.clear_resume(file);
        self.clear_watched(file) || mark
    }

    /// When `file` was marked watched, if it is.
    pub fn watched_at(&self, file: u32) -> Option<u64> {
        self.watched.iter().find(|w| w.file == file).map(|w| w.at)
    }

    /// Mark `file` watched at `at`, keeping an earlier time. Returns whether it
    /// was not watched before.
    pub fn set_watched(&mut self, file: u32, at: u64) -> bool {
        if self.watched_at(file).is_some() {
            return false;
        }
        self.watched.push(Watched { file, at });
        true
    }

    /// Mark `file` unwatched. A mark at the end goes too, or the file would
    /// still read as finished. Returns whether anything changed.
    pub fn clear_watched(&mut self, file: u32) -> bool {
        let before = self.watched.len();
        self.watched.retain(|w| w.file != file);
        let len = self.files.get(file as usize).map_or(0, |f| f.len);
        let finished = self.resume_of(file).is_some_and(|m| m.is_finished(len));
        let cleared = finished && self.clear_resume(file);
        self.watched.len() != before || cleared
    }

    fn watch_if_finished(&mut self, file: u32, at: u64) -> bool {
        let Some(len) = self.files.get(file as usize).map(|f| f.len) else {
            return false;
        };
        self.resume_of(file).is_some_and(|m| m.is_finished(len)) && self.set_watched(file, at)
    }
}

impl From<&FileInfo> for StoredFile {
    fn from(f: &FileInfo) -> Self {
        Self {
            path: f.path.clone(),
            len: f.len,
            padding: f.padding,
        }
    }
}

/// What a store held at startup.
#[derive(Debug, Default)]
pub struct Restored {
    pub torrents: Vec<TorrentRecord>,
    /// Records the store could not decode (skipped, not fatal).
    pub skipped: usize,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct StoreError(pub String);

/// Durable storage for torrents and a few named values. Implementations must be
/// crash-safe: after a crash, every call that returned `Ok` from a durable method
/// is visible, and none half-applied.
pub trait MetaStore: Send + Sync + 'static {
    /// Every stored torrent record (not the info dictionaries).
    fn load_all(&self) -> Result<Restored, StoreError>;
    /// A torrent's raw info dictionary.
    fn load_info(&self, info_hash: &Id20) -> Result<Option<Vec<u8>>, StoreError>;
    /// Store a new torrent. Durable when it returns.
    fn save_meta(&self, record: &TorrentRecord, info: &[u8]) -> Result<(), StoreError>;
    /// Update a record (resume positions). Not durable until [`MetaStore::flush`]
    /// or the next durable call.
    fn save_record(&self, record: &TorrentRecord) -> Result<(), StoreError>;
    /// Update an existing record in one durable operation.
    fn save_record_durable(&self, record: &TorrentRecord) -> Result<(), StoreError> {
        let info = self
            .load_info(&record.info_hash)?
            .ok_or_else(|| StoreError("torrent info is missing".into()))?;
        self.save_meta(record, &info)
    }
    /// Forget a torrent. Durable when it returns.
    fn remove(&self, info_hash: &Id20) -> Result<(), StoreError>;
    /// The value of each of `keys`, all as of one moment.
    fn get_values(&self, keys: &[&str]) -> Result<Vec<Option<Vec<u8>>>, StoreError>;
    /// Store every `(key, value)`, or none of them. Durable when it returns.
    fn put_values(&self, values: &[(&str, &[u8])]) -> Result<(), StoreError>;
    fn get_value(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.get_values(&[key])?.pop().flatten())
    }
    /// Durable when it returns.
    fn put_value(&self, key: &str, value: &[u8]) -> Result<(), StoreError> {
        self.put_values(&[(key, value)])
    }
    /// Make earlier non-durable writes durable.
    fn flush(&self) -> Result<(), StoreError>;
}

/// Keeps nothing.
#[derive(Debug, Default)]
pub struct NoStore;

impl MetaStore for NoStore {
    fn load_all(&self) -> Result<Restored, StoreError> {
        Ok(Restored::default())
    }
    fn load_info(&self, _: &Id20) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(None)
    }
    fn save_meta(&self, _: &TorrentRecord, _: &[u8]) -> Result<(), StoreError> {
        Ok(())
    }
    fn save_record(&self, _: &TorrentRecord) -> Result<(), StoreError> {
        Ok(())
    }
    fn save_record_durable(&self, record: &TorrentRecord) -> Result<(), StoreError> {
        self.save_record(record)
    }
    fn remove(&self, _: &Id20) -> Result<(), StoreError> {
        Ok(())
    }
    fn get_values(&self, keys: &[&str]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        Ok(vec![None; keys.len()])
    }
    fn put_values(&self, _: &[(&str, &[u8])]) -> Result<(), StoreError> {
        Ok(())
    }
    fn flush(&self) -> Result<(), StoreError> {
        Ok(())
    }
}

/// In-memory store for tests: durable means "kept in the map".
#[derive(Debug, Default)]
pub struct MemStore {
    inner: std::sync::Mutex<MemInner>,
}

#[derive(Debug, Default)]
struct MemInner {
    records: HashMap<Id20, TorrentRecord>,
    info: HashMap<Id20, Vec<u8>>,
    values: HashMap<String, Vec<u8>>,
    /// Fail every write from now on (tests of the failure policy).
    fail_writes: bool,
}

impl MemStore {
    pub fn fail_writes(&self, fail: bool) {
        self.lock().fail_writes = fail;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> Result<std::sync::MutexGuard<'_, MemInner>, StoreError> {
        let g = self.lock();
        if g.fail_writes {
            return Err(StoreError("write failed (test)".into()));
        }
        Ok(g)
    }
}

impl MetaStore for MemStore {
    fn load_all(&self) -> Result<Restored, StoreError> {
        let g = self.lock();
        let mut torrents: Vec<TorrentRecord> = g.records.values().cloned().collect();
        torrents.sort_by_key(|r| r.added_at);
        Ok(Restored {
            torrents,
            skipped: 0,
        })
    }
    fn load_info(&self, ih: &Id20) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.lock().info.get(ih).cloned())
    }
    fn save_meta(&self, r: &TorrentRecord, info: &[u8]) -> Result<(), StoreError> {
        let mut g = self.write()?;
        g.info.insert(r.info_hash, info.to_vec());
        g.records.insert(r.info_hash, r.clone());
        Ok(())
    }
    fn save_record(&self, r: &TorrentRecord) -> Result<(), StoreError> {
        let mut g = self.write()?;
        if g.records.contains_key(&r.info_hash) {
            g.records.insert(r.info_hash, r.clone());
        }
        Ok(())
    }
    fn save_record_durable(&self, record: &TorrentRecord) -> Result<(), StoreError> {
        self.save_record(record)
    }
    fn remove(&self, ih: &Id20) -> Result<(), StoreError> {
        let mut g = self.write()?;
        g.records.remove(ih);
        g.info.remove(ih);
        Ok(())
    }
    fn get_values(&self, keys: &[&str]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let inner = self.lock();
        Ok(keys.iter().map(|k| inner.values.get(*k).cloned()).collect())
    }
    fn put_values(&self, values: &[(&str, &[u8])]) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        for (key, value) in values {
            inner.values.insert((*key).to_owned(), value.to_vec());
        }
        Ok(())
    }
    fn flush(&self) -> Result<(), StoreError> {
        self.write().map(|_| ())
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    fn record() -> TorrentRecord {
        TorrentRecord {
            info_hash: Id20::new([7; 20]),
            name: "t".into(),
            details: TorrentDetails::default(),
            added_at: 0,
            trackers: Vec::new(),
            piece_len: 1 << 20,
            pieces: 1,
            files: Vec::new(),
            resume: Vec::new(),
            watched: Vec::new(),
        }
    }

    fn sample(offset: u64) -> Resume {
        Resume {
            file: 0,
            offset,
            at: 9,
            ..Resume::default()
        }
    }

    #[test]
    fn reported_time_survives_drain_but_not_playback() {
        let mut r = record();
        r.set_resume(sample(100 << 20));
        r.set_resume_time(0, 60_000, Some(3_600_000), 5);
        // A player draining its connection moves a little: the time stays.
        assert!(r.set_resume(sample((100 << 20) + (4 << 20))));
        assert_eq!(r.resume_of(0).unwrap().position_ms, Some(60_000));
        // Watching on moves far: the time is stale, the duration is kept.
        assert!(r.set_resume(sample(300 << 20)));
        let mark = r.resume_of(0).unwrap();
        assert_eq!(mark.position_ms, None);
        assert_eq!(mark.duration_ms, Some(3_600_000));
        assert_eq!(mark.time_ms(3_600 << 20), Some(300_000));
        assert!(r.clear_resume(0));
        assert!(!r.clear_resume(0));
    }

    #[test]
    fn container_duration_scales_an_offset_and_the_player_wins() {
        let mut r = record();
        r.set_resume(sample(250 << 20));
        let mut mark = r.resume_of(0).unwrap();
        assert_eq!(mark.time_ms(1000 << 20), None);
        assert!(!mark.time_is_estimated(1000 << 20));
        r.resume[0].container_duration_ms = Some(4_000_000);
        // A later sample keeps the container duration.
        assert!(r.set_resume(sample(500 << 20)));
        mark = r.resume_of(0).unwrap();
        assert_eq!(mark.container_duration_ms, Some(4_000_000));
        assert_eq!(mark.time_ms(1000 << 20), Some(2_000_000));
        assert!(mark.time_is_estimated(1000 << 20));
        assert_eq!(mark.duration(), Some(4_000_000));
        // A player's duration and position win over the container's.
        r.set_resume_time(0, 60_000, Some(3_000_000), 10);
        mark = r.resume_of(0).unwrap();
        assert_eq!(mark.time_ms(1000 << 20), Some(60_000));
        assert!(!mark.time_is_estimated(1000 << 20));
        assert_eq!(mark.duration(), Some(3_000_000));
        // "Read, none there" is not a duration.
        let none = Resume {
            container_duration_ms: Some(0),
            ..sample(5)
        };
        assert_eq!((none.duration(), none.time_ms(10)), (None, None));
    }

    #[test]
    fn finished_and_in_progress_thresholds() {
        let len = 1000 << 20;
        // Offset only: 97% of the bytes.
        let at = |percent: u64| sample(len / 100 * percent);
        assert!(at(50).in_progress(len));
        assert_eq!(at(50).percent(len), Some(50));
        assert!(!at(96).is_finished(len) && at(97).is_finished(len));
        assert!(!at(97).in_progress(len));
        // Under 1% read and no time: nothing to resume, even with an
        // estimated time from the container.
        assert!(!sample(4 << 20).in_progress(len));
        let early = Resume {
            container_duration_ms: Some(1_000_000),
            ..sample(4 << 20)
        };
        assert!(early.time_ms(len).is_some_and(|ms| ms > 0));
        assert!(!early.in_progress(len));
        let past = Resume {
            container_duration_ms: Some(1_000_000),
            ..at(2)
        };
        assert!(past.in_progress(len));
        // A reported time: 95% of the duration, whatever the offset.
        let timed = |ms: u64| Resume {
            position_ms: Some(ms),
            duration_ms: Some(1_000_000),
            ..sample(len / 2)
        };
        assert!(!timed(949_999).is_finished(len) && timed(950_000).is_finished(len));
        assert_eq!(timed(400_000).percent(len), Some(40));
        assert!(timed(5_000).in_progress(len));
        // An estimated time from the container duration follows the offset.
        let estimated = Resume {
            container_duration_ms: Some(1_000_000),
            ..at(98)
        };
        assert!(estimated.is_finished(len));
        assert_eq!(sample(0).percent(0), None);
        assert!(!sample(0).in_progress(0));
    }

    #[test]
    fn watched_survives_a_peek_and_clears_only_on_request() {
        let len = 1000 << 20;
        let mut r = record();
        r.files.push(StoredFile {
            path: vec!["e01.mkv".into()],
            len,
            padding: false,
        });
        // Read to the end by bytes: watched, at the sample's time.
        assert!(r.set_resume(sample(len / 100 * 98)));
        assert_eq!(r.watched_at(0), Some(9));
        // A later backwards stream (a peek) moves the mark, not the watched state.
        assert!(r.set_resume(Resume {
            at: 20,
            ..sample(len / 10)
        }));
        assert!(r.resume_of(0).unwrap().in_progress(len));
        assert_eq!(r.watched_at(0), Some(9));
        // Finishing again keeps the first time.
        assert!(r.set_resume(Resume {
            at: 30,
            ..sample(len)
        }));
        assert_eq!(r.watched_at(0), Some(9));
        // Marking unwatched drops a mark at the end too, so it reads as new.
        assert!(r.clear_watched(0));
        assert_eq!((r.watched_at(0), r.resume_of(0)), (None, None));
        assert!(!r.clear_watched(0));
        // A reported time at the end marks it watched as well.
        assert!(r.set_resume_time(0, 3_500_000, Some(3_600_000), 40));
        assert_eq!(r.watched_at(0), Some(40));
        // Unwatching keeps a mark part-way through (a rewatch in progress).
        r.set_resume(Resume {
            at: 41,
            ..sample(len / 2)
        });
        assert!(r.clear_watched(0));
        assert!(r.resume_of(0).is_some());
        // Forget clears both.
        assert!(r.set_watched(0, 50) && !r.set_watched(0, 60));
        assert!(r.forget(0));
        assert_eq!((r.watched_at(0), r.resume_of(0)), (None, None));
        assert!(!r.forget(0));
        // A file the record does not list is never marked by a sample.
        assert!(r.set_resume(Resume {
            file: 5,
            ..sample(len)
        }));
        assert_eq!(r.watched_at(5), None);
    }
}

#[cfg(test)]
mod details_tests {
    use super::TorrentDetails;

    #[test]
    fn a_poster_loses_only_its_email() {
        for (url, expected) in [
            ("https://h/a.jpg?email=me%40h.test", "https://h/a.jpg"),
            ("https://h/a.jpg?email=", "https://h/a.jpg"),
            (
                "https://h/a.jpg?w=1&Email=x&k=%20y#f",
                "https://h/a.jpg?w=1&k=%20y#f",
            ),
            ("https://h/a.jpg?emails=1", "https://h/a.jpg?emails=1"),
            ("https://h/email=x/a.jpg", "https://h/email=x/a.jpg"),
        ] {
            let mut details = TorrentDetails {
                poster_url: Some(url.into()),
                ..TorrentDetails::default()
            };
            assert_eq!(details.remove_poster_email(), url != expected, "{url}");
            assert_eq!(details.poster_url.as_deref(), Some(expected));
        }
        assert!(!TorrentDetails::default().remove_poster_email());
    }
}
