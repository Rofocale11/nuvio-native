//! Engine settings saved from the web console. They take effect when the engine
//! starts, so they work on hosts without a command line (Android TV).
//!
//! Each field is an override: `None` keeps the profile default. Launch options
//! (flags, environment, config file) win over saved values; see [`Locked`].

use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

use crate::{EngineConfig, MetaStore, StoreError};

/// Store key of the saved [`EngineSettings`].
pub const ENGINE_SETTINGS_KEY: &str = "engine_settings_v1";
/// Store key of the saved `natpmp` override (JSON `true`, `false` or `null`).
/// It lives beside [`ENGINE_SETTINGS_KEY`] because builds from before it
/// reject unknown fields there and would drop every saved setting after a
/// downgrade.
pub const NATPMP_SETTING_KEY: &str = "engine_settings_natpmp_v1";
/// Store key of the saved `update_check` override (JSON `true`, `false` or
/// `null`), apart from [`ENGINE_SETTINGS_KEY`] for the same reason as
/// [`NATPMP_SETTING_KEY`].
pub const UPDATE_CHECK_SETTING_KEY: &str = "engine_settings_update_check_v1";
/// Store key of the saved `cache_burst_mib` override (JSON number or `null`),
/// apart from [`ENGINE_SETTINGS_KEY`] for the same reason as
/// [`NATPMP_SETTING_KEY`].
pub const CACHE_BURST_SETTING_KEY: &str = "engine_settings_cache_burst_v1";
/// Store key of the saved `public_trackers` override (JSON `true`, `false` or
/// `null`), apart from [`ENGINE_SETTINGS_KEY`] for the same reason as
/// [`NATPMP_SETTING_KEY`].
pub const PUBLIC_TRACKERS_SETTING_KEY: &str = "engine_settings_public_trackers_v1";

/// Payload cache bounds, in MiB. A 32-bit process cannot map gigabytes of
/// cache next to everything else (and such hosts are low-memory TVs), so its
/// ceiling is 512 MiB.
#[cfg(not(target_pointer_width = "32"))]
pub const CACHE_MIB_RANGE: std::ops::RangeInclusive<u32> = 16..=4096;
/// Payload cache bounds, in MiB. A 32-bit process cannot map gigabytes of
/// cache next to everything else (and such hosts are low-memory TVs), so its
/// ceiling is 512 MiB.
#[cfg(target_pointer_width = "32")]
pub const CACHE_MIB_RANGE: std::ops::RangeInclusive<u32> = 16..=512;
/// Peers per torrent bounds.
pub const PEERS_RANGE: std::ops::RangeInclusive<u16> = 1..=500;
/// Stall timeout bounds, in seconds; it must exceed the 10 s watchdog warning.
pub const STALL_TIMEOUT_RANGE: std::ops::RangeInclusive<u32> = 11..=600;
/// Rate limit bounds, in KiB/s, besides 0 (no limit): one block a second up to
/// 4 GiB/s.
pub const RATE_KIB_RANGE: std::ops::RangeInclusive<u32> =
    (crate::rate::MIN_RATE / 1024) as u32..=4 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub struct EngineSettings {
    pub cache_mib: Option<u32>,
    /// Cache burst: the most the cache may grow to, in total, while a stream
    /// downloads flat out (MiB; 0 is off). It never goes below `cache_mib`,
    /// so a value at or under it is off too. Saved under
    /// [`CACHE_BURST_SETTING_KEY`], never in the main record.
    pub cache_burst_mib: Option<u32>,
    pub peers: Option<u16>,
    /// 0 picks a free port, kept across restarts while it stays free.
    pub bt_port: Option<u16>,
    pub dht: Option<bool>,
    /// Built-in public trackers for torrents that are not private. Saved under
    /// [`PUBLIC_TRACKERS_SETTING_KEY`], never in the main record.
    pub public_trackers: Option<bool>,
    pub upnp: Option<bool>,
    /// NAT-PMP/PCP port mapping. Saved under [`NATPMP_SETTING_KEY`], never in
    /// the main record.
    pub natpmp: Option<bool>,
    pub stall_timeout_secs: Option<u32>,
    /// Engine-wide download limit in KiB/s; 0 is none. Applies at once.
    pub download_limit_kib: Option<u32>,
    /// Engine-wide upload limit in KiB/s; 0 is none. Applies at once.
    pub upload_limit_kib: Option<u32>,
    /// Ask GitHub once a day for a newer release. Saved under
    /// [`UPDATE_CHECK_SETTING_KEY`], never in the main record.
    pub update_check: Option<bool>,
}

/// Which settings launch options fix, so saved values cannot change them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Locked {
    pub cache: bool,
    pub cache_burst: bool,
    pub peers: bool,
    pub bt_port: bool,
    pub dht: bool,
    pub public_trackers: bool,
    pub upnp: bool,
    pub natpmp: bool,
    pub stall_timeout: bool,
    pub download_limit: bool,
    pub upload_limit: bool,
    pub update_check: bool,
}

impl Locked {
    /// The fixed fields by their API name, in the order of [`EngineSettings`].
    pub fn names(self) -> Vec<&'static str> {
        [
            (self.cache, "cache_mib"),
            (self.cache_burst, "cache_burst_mib"),
            (self.peers, "peers"),
            (self.bt_port, "bt_port"),
            (self.dht, "dht"),
            (self.public_trackers, "public_trackers"),
            (self.upnp, "upnp"),
            (self.natpmp, "natpmp"),
            (self.stall_timeout, "stall_timeout_secs"),
            (self.download_limit, "download_limit_kib"),
            (self.upload_limit, "upload_limit_kib"),
            (self.update_check, "update_check"),
        ]
        .into_iter()
        .filter_map(|(fixed, name)| fixed.then_some(name))
        .collect()
    }
}

impl EngineSettings {
    /// Every value within bounds.
    pub fn validate(&self) -> Result<(), String> {
        fn check<T: PartialOrd + std::fmt::Display>(
            value: Option<T>,
            range: &std::ops::RangeInclusive<T>,
            what: &str,
            unit: &str,
        ) -> Result<(), String> {
            match value {
                Some(v) if !range.contains(&v) => Err(format!(
                    "{what} must be between {} and {}{unit}.",
                    range.start(),
                    range.end()
                )),
                _ => Ok(()),
            }
        }
        check(self.cache_mib, &CACHE_MIB_RANGE, "Memory cache", " MiB")?;
        check(
            self.cache_burst_mib.filter(|&mib| mib != 0),
            &CACHE_MIB_RANGE,
            "Cache burst (0 for off)",
            " MiB",
        )?;
        check(self.peers, &PEERS_RANGE, "Peers per torrent", "")?;
        check(
            self.stall_timeout_secs,
            &STALL_TIMEOUT_RANGE,
            "Stall timeout",
            " seconds",
        )?;
        let limited = |v: Option<u32>| v.filter(|&v| v != 0);
        check(
            limited(self.download_limit_kib),
            &RATE_KIB_RANGE,
            "Download limit (0 for none)",
            " KiB/s",
        )?;
        check(
            limited(self.upload_limit_kib),
            &RATE_KIB_RANGE,
            "Upload limit (0 for none)",
            " KiB/s",
        )
    }

    /// Apply the saved overrides that launch options do not fix.
    pub fn apply(&self, cfg: &mut EngineConfig, locked: Locked) {
        if let (Some(mib), false) = (self.cache_mib, locked.cache) {
            cfg.cache_bytes = u64::from(mib) << 20;
        }
        if let (Some(mib), false) = (self.cache_burst_mib, locked.cache_burst) {
            cfg.cache_burst_bytes = u64::from(mib) << 20;
        }
        if let (Some(peers), false) = (self.peers, locked.peers) {
            cfg.peer_target = usize::from(peers);
        }
        if let (Some(port), false, Some(listen)) = (self.bt_port, locked.bt_port, cfg.listen) {
            cfg.listen = Some(SocketAddr::new(listen.ip(), port));
        }
        if let (Some(dht), false) = (self.dht, locked.dht) {
            cfg.dht = dht;
        }
        if let (Some(public), false) = (self.public_trackers, locked.public_trackers) {
            cfg.public_trackers = public;
        }
        if let (Some(upnp), false) = (self.upnp, locked.upnp) {
            cfg.upnp = upnp;
        }
        if let (Some(natpmp), false) = (self.natpmp, locked.natpmp) {
            cfg.natpmp = natpmp;
        }
        if let (Some(secs), false) = (self.stall_timeout_secs, locked.stall_timeout) {
            cfg.sched.stall_ladder[3] = seedpipe_types::ticks::secs(u64::from(secs));
        }
        if let (Some(kib), false) = (self.download_limit_kib, locked.download_limit) {
            cfg.download_limit = u64::from(kib) << 10;
        }
        if let (Some(kib), false) = (self.upload_limit_kib, locked.upload_limit) {
            cfg.upload_limit = u64::from(kib) << 10;
        }
        if let (Some(check), false) = (self.update_check, locked.update_check) {
            cfg.update_check = check;
        }
    }

    /// A configuration in this shape, every field present (MiB, seconds); `bt_port`
    /// is the port actually bound when one is given.
    pub fn of(config: &EngineConfig, bt_port: Option<u16>) -> Self {
        Self {
            cache_mib: Some(u32::try_from(config.cache_bytes >> 20).unwrap_or(u32::MAX)),
            cache_burst_mib: Some(
                u32::try_from(config.cache_burst_bytes >> 20).unwrap_or(u32::MAX),
            ),
            peers: Some(u16::try_from(config.peer_target).unwrap_or(u16::MAX)),
            bt_port: Some(bt_port.unwrap_or_else(|| config.listen.map_or(0, |a| a.port()))),
            dht: Some(config.dht),
            public_trackers: Some(config.public_trackers),
            upnp: Some(config.upnp),
            natpmp: Some(config.natpmp),
            stall_timeout_secs: Some(
                u32::try_from(config.sched.stall_ladder[3] / 1_000_000).unwrap_or(u32::MAX),
            ),
            download_limit_kib: Some(kib(config.download_limit)),
            upload_limit_kib: Some(kib(config.upload_limit)),
            update_check: Some(config.update_check),
        }
    }

    /// What a running engine uses: [`of`](Self::of) its configuration, with the
    /// rate limits it has now (they change without a restart).
    pub fn running(engine: &crate::Engine) -> Self {
        let (download, upload) = engine.rate_limits();
        Self {
            download_limit_kib: Some(kib(download)),
            upload_limit_kib: Some(kib(upload)),
            ..Self::of(engine.config(), Some(engine.peer_port()))
        }
    }

    /// Unset the fields `locked` fixes.
    pub fn drop_locked(&mut self, locked: Locked) {
        if locked.cache {
            self.cache_mib = None;
        }
        if locked.cache_burst {
            self.cache_burst_mib = None;
        }
        if locked.peers {
            self.peers = None;
        }
        if locked.bt_port {
            self.bt_port = None;
        }
        if locked.dht {
            self.dht = None;
        }
        if locked.public_trackers {
            self.public_trackers = None;
        }
        if locked.upnp {
            self.upnp = None;
        }
        if locked.natpmp {
            self.natpmp = None;
        }
        if locked.stall_timeout {
            self.stall_timeout_secs = None;
        }
        if locked.download_limit {
            self.download_limit_kib = None;
        }
        if locked.upload_limit {
            self.upload_limit_kib = None;
        }
        if locked.update_check {
            self.update_check = None;
        }
    }

    /// These settings with the fields `named` picks (by API name) from `new`.
    #[must_use]
    pub fn with(mut self, new: &Self, named: impl Fn(&str) -> bool) -> Self {
        macro_rules! take {
            ($($field:ident),*) => {
                $(if named(stringify!($field)) {
                    self.$field = new.$field;
                })*
            };
        }
        take!(
            cache_mib,
            cache_burst_mib,
            peers,
            bt_port,
            dht,
            public_trackers,
            upnp,
            natpmp,
            stall_timeout_secs,
            download_limit_kib,
            upload_limit_kib,
            update_check
        );
        self
    }

    /// Every field's API name, in order.
    pub fn names() -> [&'static str; 12] {
        Self::default().fields().map(|(name, _)| name)
    }

    /// Every field by its API name; a switch is 0 or 1.
    fn fields(&self) -> [(&'static str, Option<u32>); 12] {
        let switch = |on: Option<bool>| on.map(u32::from);
        [
            ("cache_mib", self.cache_mib),
            ("cache_burst_mib", self.cache_burst_mib),
            ("peers", self.peers.map(u32::from)),
            ("bt_port", self.bt_port.map(u32::from)),
            ("dht", switch(self.dht)),
            ("public_trackers", switch(self.public_trackers)),
            ("upnp", switch(self.upnp)),
            ("natpmp", switch(self.natpmp)),
            ("stall_timeout_secs", self.stall_timeout_secs),
            ("download_limit_kib", self.download_limit_kib),
            ("upload_limit_kib", self.upload_limit_kib),
            ("update_check", switch(self.update_check)),
        ]
    }

    /// The names of the fields in which an engine run with `self` differs from
    /// one run with `other`; both name every field ([`of`](Self::of)). A cache
    /// burst that is not above the cache is off, whatever its size.
    pub fn differing(&self, other: &Self) -> Vec<&'static str> {
        let effective = |s: &Self| {
            Self {
                cache_burst_mib: s.cache_burst_mib.filter(|&burst| Some(burst) > s.cache_mib),
                ..*s
            }
            .fields()
        };
        effective(self)
            .into_iter()
            .zip(effective(other))
            .filter(|(a, b)| a != b)
            .map(|((name, _), _)| name)
            .collect()
    }

    /// The saved settings; defaults when none are saved. Values that fail
    /// [`validate`](Self::validate) are an error, so a bad record never reaches
    /// the engine.
    pub fn load(store: &dyn MetaStore) -> Result<Self, StoreError> {
        fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
            serde_json::from_slice(bytes).map_err(|error| StoreError(error.to_string()))
        }
        fn apart<T: serde::de::DeserializeOwned>(
            field: &mut Option<T>,
            value: Option<Vec<u8>>,
        ) -> Result<(), StoreError> {
            if let (None, Some(bytes)) = (&field, value) {
                *field = parse(&bytes)?;
            }
            Ok(())
        }
        let mut values = store
            .get_values(&[
                ENGINE_SETTINGS_KEY,
                NATPMP_SETTING_KEY,
                CACHE_BURST_SETTING_KEY,
                UPDATE_CHECK_SETTING_KEY,
                PUBLIC_TRACKERS_SETTING_KEY,
            ])?
            .into_iter();
        let mut next = || values.next().flatten();
        let Some(bytes) = next() else {
            return Ok(Self::default());
        };
        let mut settings: Self = parse(&bytes)?;
        apart(&mut settings.natpmp, next())?;
        apart(&mut settings.cache_burst_mib, next())?;
        apart(&mut settings.update_check, next())?;
        apart(&mut settings.public_trackers, next())?;
        // A cache saved by a build with a higher ceiling (64-bit, or before the
        // 32-bit cap) is clamped rather than dropping every saved field.
        for mib in [&mut settings.cache_mib, &mut settings.cache_burst_mib] {
            if let Some(saved) = *mib
                && saved > *CACHE_MIB_RANGE.end()
            {
                tracing::warn!(
                    saved,
                    max = *CACHE_MIB_RANGE.end(),
                    "clamping saved cache to this build's ceiling"
                );
                *mib = Some(*CACHE_MIB_RANGE.end());
            }
        }
        settings.validate().map_err(StoreError)?;
        Ok(settings)
    }

    /// What stands for the saved settings when the record cannot be loaded:
    /// the defaults, but with the saved `update_check` and `public_trackers`,
    /// which have their own keys, so saving other settings over a bad record
    /// keeps those opt-outs.
    pub fn fallback(store: &dyn MetaStore) -> Self {
        Self {
            update_check: Self::saved_update_check(store),
            public_trackers: Self::saved_public_trackers(store),
            ..Self::default()
        }
    }

    /// The saved `update_check` alone, read even when the rest of the record
    /// is unreadable or is not applied (a start with defaults after saved
    /// settings failed): turning the check off is a privacy choice, which a
    /// bad port or cache value must not undo.
    pub fn saved_update_check(store: &dyn MetaStore) -> Option<bool> {
        Self::saved_switch(store, UPDATE_CHECK_SETTING_KEY)
    }

    /// The saved `public_trackers` alone, for the same reason.
    pub fn saved_public_trackers(store: &dyn MetaStore) -> Option<bool> {
        Self::saved_switch(store, PUBLIC_TRACKERS_SETTING_KEY)
    }

    fn saved_switch(store: &dyn MetaStore, key: &str) -> Option<bool> {
        let bytes = store.get_value(key).ok()??;
        serde_json::from_slice::<Option<bool>>(&bytes).ok()?
    }

    /// Saved whole or not at all, and durable when it returns. Unset rate
    /// limits are left out of the record, and `natpmp`, `update_check`,
    /// `cache_burst_mib` and `public_trackers` go under their own keys, so a
    /// build from before them (which refuses unknown fields) still loads it
    /// after a rollback.
    pub fn save(&self, store: &dyn MetaStore) -> Result<(), StoreError> {
        fn json(value: &impl Serialize) -> Result<Vec<u8>, StoreError> {
            serde_json::to_vec(value).map_err(|error| StoreError(error.to_string()))
        }
        self.validate().map_err(StoreError)?;
        let mut record =
            serde_json::to_value(self).map_err(|error| StoreError(error.to_string()))?;
        if let Some(fields) = record.as_object_mut() {
            for key in [
                "natpmp",
                "update_check",
                "cache_burst_mib",
                "public_trackers",
            ] {
                fields.remove(key);
            }
            for key in ["download_limit_kib", "upload_limit_kib"] {
                if fields.get(key).is_some_and(serde_json::Value::is_null) {
                    fields.remove(key);
                }
            }
        }
        store.put_values(&[
            (NATPMP_SETTING_KEY, &json(&self.natpmp)?),
            (UPDATE_CHECK_SETTING_KEY, &json(&self.update_check)?),
            (CACHE_BURST_SETTING_KEY, &json(&self.cache_burst_mib)?),
            (PUBLIC_TRACKERS_SETTING_KEY, &json(&self.public_trackers)?),
            (ENGINE_SETTINGS_KEY, &json(&record)?),
        ])
    }
}

/// Bytes per second in whole KiB/s, rounded up so a small limit never shows as none.
fn kib(rate: u64) -> u32 {
    u32::try_from(rate.div_ceil(1024)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemStore;

    #[test]
    fn load_clamps_a_cache_above_this_builds_ceiling() {
        let store = MemStore::default();
        let over = u64::from(*CACHE_MIB_RANGE.end()) + 1;
        store
            .put_value(
                ENGINE_SETTINGS_KEY,
                format!(r#"{{"cache_mib":{over},"peers":77}}"#).as_bytes(),
            )
            .unwrap_or_default();
        let loaded = EngineSettings::load(&store).unwrap_or_default();
        assert_eq!(loaded.cache_mib, Some(*CACHE_MIB_RANGE.end()));
        assert_eq!(loaded.peers, Some(77), "other fields survive");
    }

    #[test]
    fn apply_respects_locks_and_defaults() {
        let saved = EngineSettings {
            cache_mib: Some(96),
            cache_burst_mib: Some(0),
            peers: Some(60),
            bt_port: Some(51413),
            dht: Some(false),
            public_trackers: Some(false),
            upnp: Some(true),
            natpmp: Some(false),
            stall_timeout_secs: Some(45),
            download_limit_kib: Some(2048),
            upload_limit_kib: Some(64),
            update_check: Some(false),
        };
        let mut cfg = EngineConfig::default();
        let before = cfg.clone();
        saved.apply(
            &mut cfg,
            Locked {
                peers: true,
                upload_limit: true,
                ..Locked::default()
            },
        );
        assert_eq!(cfg.cache_bytes, 96 << 20);
        assert_eq!(cfg.cache_burst_bytes, 0, "burst off");
        assert_eq!(
            cfg.peer_target, before.peer_target,
            "locked by a launch option"
        );
        assert_eq!(cfg.listen.map(|a| a.port()), Some(51413));
        assert!(!cfg.dht);
        assert!(cfg.upnp);
        assert!(!cfg.natpmp);
        assert!(!cfg.public_trackers);
        assert_eq!(cfg.sched.stall_ladder[3], seedpipe_types::ticks::secs(45));
        assert_eq!(cfg.download_limit, 2048 << 10);
        assert_eq!(cfg.upload_limit, 0, "locked by a launch option");
        assert!(!cfg.update_check);

        let mut untouched = EngineConfig::default();
        EngineSettings::default().apply(&mut untouched, Locked::default());
        assert_eq!(untouched.cache_bytes, before.cache_bytes);
        assert_eq!(untouched.cache_burst_bytes, 256 << 20);
        assert_eq!(untouched.listen, before.listen);
    }

    /// A record saved before `natpmp` existed loads, and leaves it to the
    /// profile.
    #[test]
    fn records_from_before_natpmp_load() {
        let store = MemStore::default();
        store
            .put_value(
                ENGINE_SETTINGS_KEY,
                br#"{"cache_mib":64,"peers":40,"bt_port":0,"dht":true,"upnp":false,"stall_timeout_secs":30}"#,
            )
            .unwrap();
        let loaded = EngineSettings::load(&store).unwrap();
        assert_eq!(loaded.upnp, Some(false));
        assert_eq!(loaded.natpmp, None);
        let mut cfg = EngineConfig::tv();
        loaded.apply(&mut cfg, Locked::default());
        assert!(cfg.natpmp, "the profile default");
    }

    /// A saved record stays readable by a build from before `natpmp`, which
    /// rejects unknown fields; `natpmp` still round-trips.
    #[test]
    fn saved_records_load_in_builds_from_before_natpmp() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct Previous {
            cache_mib: Option<u32>,
            peers: Option<u16>,
            bt_port: Option<u16>,
            dht: Option<bool>,
            upnp: Option<bool>,
            stall_timeout_secs: Option<u32>,
        }
        let store = MemStore::default();
        let saved = EngineSettings {
            peers: Some(60),
            natpmp: Some(false),
            public_trackers: Some(false),
            ..EngineSettings::default()
        };
        saved.save(&store).unwrap();
        let main = store.get_value(ENGINE_SETTINGS_KEY).unwrap().unwrap();
        let previous: Result<Previous, _> = serde_json::from_slice(&main);
        assert!(previous.is_ok(), "{}", String::from_utf8_lossy(&main));
        assert_eq!(EngineSettings::load(&store).unwrap(), saved);
        let cleared = EngineSettings {
            natpmp: None,
            ..saved
        };
        cleared.save(&store).unwrap();
        assert_eq!(EngineSettings::load(&store).unwrap(), cleared);
        let api = serde_json::to_value(cleared).unwrap();
        assert_eq!(
            api.get("natpmp"),
            Some(&serde_json::Value::Null),
            "the API lists every field"
        );
    }

    /// `update_check` lives under its own key, so a build from before it
    /// still loads the main record, and a record from before it leaves the
    /// check to the default (on).
    #[test]
    fn update_check_is_stored_apart() {
        let store = MemStore::default();
        let saved = EngineSettings {
            peers: Some(60),
            update_check: Some(false),
            public_trackers: Some(false),
            ..EngineSettings::default()
        };
        saved.save(&store).unwrap();
        let main = store.get_value(ENGINE_SETTINGS_KEY).unwrap().unwrap();
        assert!(
            !String::from_utf8_lossy(&main).contains("update_check"),
            "{}",
            String::from_utf8_lossy(&main)
        );
        assert_eq!(EngineSettings::load(&store).unwrap(), saved);
        let mut cfg = EngineConfig::default();
        EngineSettings::load(&store)
            .unwrap()
            .apply(&mut cfg, Locked::default());
        assert!(!cfg.update_check);
        let mut locked = EngineConfig::default();
        saved.apply(
            &mut locked,
            Locked {
                update_check: true,
                ..Locked::default()
            },
        );
        assert!(locked.update_check, "a launch option wins");

        // Read on its own when the main record is unreadable.
        store.put_value(ENGINE_SETTINGS_KEY, b"{not json").unwrap();
        assert!(EngineSettings::load(&store).is_err());
        assert_eq!(EngineSettings::saved_update_check(&store), Some(false));
        // Saving other settings over the bad record keeps the opt-out.
        let fallback = EngineSettings::fallback(&store);
        assert_eq!(
            fallback,
            EngineSettings {
                update_check: Some(false),
                public_trackers: Some(false),
                ..EngineSettings::default()
            }
        );
        EngineSettings {
            peers: Some(50),
            ..fallback
        }
        .save(&store)
        .unwrap();
        assert_eq!(
            EngineSettings::load(&store).unwrap().update_check,
            Some(false)
        );
        assert_eq!(
            EngineSettings::fallback(&MemStore::default()),
            EngineSettings::default()
        );

        let old = MemStore::default();
        assert_eq!(EngineSettings::saved_update_check(&old), None);
        old.put_value(ENGINE_SETTINGS_KEY, br#"{"peers":40}"#)
            .unwrap();
        let loaded = EngineSettings::load(&old).unwrap();
        assert_eq!(loaded.update_check, None);
        let mut cfg = EngineConfig::tv();
        loaded.apply(&mut cfg, Locked::default());
        assert!(cfg.update_check, "on by default");
    }

    /// `cache_burst_mib` lives under its own key, like `update_check`; 0 is
    /// off and anything else takes the cache range.
    #[test]
    fn cache_burst_is_stored_apart_and_validated() {
        let store = MemStore::default();
        let saved = EngineSettings {
            cache_mib: Some(64),
            cache_burst_mib: Some(512),
            ..EngineSettings::default()
        };
        saved.save(&store).unwrap();
        let main = store.get_value(ENGINE_SETTINGS_KEY).unwrap().unwrap();
        assert!(!String::from_utf8_lossy(&main).contains("cache_burst"));
        assert_eq!(EngineSettings::load(&store).unwrap(), saved);
        let mut cfg = EngineConfig::tv();
        saved.apply(&mut cfg, Locked::default());
        assert_eq!(cfg.cache_burst_bytes, 512 << 20);
        let mut locked = EngineConfig::default();
        saved.apply(
            &mut locked,
            Locked {
                cache_burst: true,
                ..Locked::default()
            },
        );
        assert_eq!(locked.cache_burst_bytes, 256 << 20, "a launch option wins");

        for (mib, ok) in [(0, true), (16, true), (15, false), (u32::MAX, false)] {
            let s = EngineSettings {
                cache_burst_mib: Some(mib),
                ..EngineSettings::default()
            };
            assert_eq!(s.validate().is_ok(), ok, "{mib}");
        }
        // A record from before the key leaves it to the profile.
        let old = MemStore::default();
        old.put_value(ENGINE_SETTINGS_KEY, br#"{"cache_mib":64}"#)
            .unwrap();
        assert_eq!(EngineSettings::load(&old).unwrap().cache_burst_mib, None);
    }

    #[test]
    fn round_trips_and_rejects_out_of_range() {
        let store = MemStore::default();
        assert_eq!(
            EngineSettings::load(&store).unwrap(),
            EngineSettings::default()
        );
        let saved = EngineSettings {
            cache_mib: Some(128),
            ..EngineSettings::default()
        };
        saved.save(&store).unwrap();
        assert_eq!(EngineSettings::load(&store).unwrap(), saved);

        let bad = EngineSettings {
            cache_mib: Some(8),
            ..EngineSettings::default()
        };
        assert!(bad.validate().is_err());
        assert!(bad.save(&store).is_err());
        let over = EngineSettings {
            cache_mib: Some(CACHE_MIB_RANGE.end() + 1),
            ..EngineSettings::default()
        };
        let error = over.validate().expect_err("above the host's cache ceiling");
        assert!(
            error.contains(&format!("{} MiB", CACHE_MIB_RANGE.end())),
            "{error}"
        );
        store
            .put_value(ENGINE_SETTINGS_KEY, br#"{"stall_timeout_secs":5}"#)
            .unwrap();
        assert!(EngineSettings::load(&store).is_err());
    }

    #[test]
    fn rate_limits_take_zero_or_the_range() {
        let with = |download, upload| EngineSettings {
            download_limit_kib: Some(download),
            upload_limit_kib: Some(upload),
            ..EngineSettings::default()
        };
        assert!(with(0, 0).validate().is_ok());
        assert!(with(16, *RATE_KIB_RANGE.end()).validate().is_ok());
        assert!(with(15, 0).validate().is_err());
        assert!(with(0, 1).validate().is_err());
        assert_eq!(kib(1), 1, "a limit under 1 KiB/s is not shown as none");
    }

    /// A record saved without rate limits names only the fields a build from
    /// before them knows, so a rollback still loads it; with them it round-trips.
    #[test]
    fn records_without_rate_limits_keep_the_old_fields_only() {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct Before {
            cache_mib: Option<u32>,
            peers: Option<u16>,
            bt_port: Option<u16>,
            dht: Option<bool>,
            upnp: Option<bool>,
            stall_timeout_secs: Option<u32>,
        }
        let store = MemStore::default();
        let settings = EngineSettings {
            peers: Some(60),
            ..EngineSettings::default()
        };
        settings.save(&store).unwrap();
        let bytes = store.get_value(ENGINE_SETTINGS_KEY).unwrap().unwrap();
        assert!(serde_json::from_slice::<Before>(&bytes).is_ok());
        assert_eq!(EngineSettings::load(&store).unwrap(), settings);

        let limited = EngineSettings {
            download_limit_kib: Some(512),
            upload_limit_kib: Some(0),
            ..settings
        };
        limited.save(&store).unwrap();
        assert_eq!(EngineSettings::load(&store).unwrap(), limited);
    }

    /// A record saved before the rate limits existed loads, with no limits.
    #[test]
    fn records_without_rate_limits_still_load() {
        let store = MemStore::default();
        store
            .put_value(
                ENGINE_SETTINGS_KEY,
                br#"{"cache_mib":96,"peers":60,"bt_port":0,"dht":true,"upnp":false,"stall_timeout_secs":30}"#,
            )
            .unwrap();
        let loaded = EngineSettings::load(&store).unwrap();
        assert_eq!(loaded.cache_mib, Some(96));
        assert_eq!(
            (loaded.download_limit_kib, loaded.upload_limit_kib),
            (None, None)
        );
    }

    /// Counts the store's reads and writes of values, each of which is one
    /// snapshot or one transaction.
    #[derive(Default)]
    struct Counted {
        inner: MemStore,
        reads: std::sync::atomic::AtomicUsize,
        writes: std::sync::atomic::AtomicUsize,
    }

    impl MetaStore for Counted {
        fn load_all(&self) -> Result<crate::Restored, StoreError> {
            self.inner.load_all()
        }
        fn load_info(&self, ih: &crate::Id20) -> Result<Option<Vec<u8>>, StoreError> {
            self.inner.load_info(ih)
        }
        fn save_meta(&self, r: &crate::TorrentRecord, info: &[u8]) -> Result<(), StoreError> {
            self.inner.save_meta(r, info)
        }
        fn save_record(&self, r: &crate::TorrentRecord) -> Result<(), StoreError> {
            self.inner.save_record(r)
        }
        fn remove(&self, ih: &crate::Id20) -> Result<(), StoreError> {
            self.inner.remove(ih)
        }
        fn get_values(&self, keys: &[&str]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get_values(keys)
        }
        fn put_values(&self, values: &[(&str, &[u8])]) -> Result<(), StoreError> {
            self.writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.put_values(values)
        }
        fn flush(&self) -> Result<(), StoreError> {
            self.inner.flush()
        }
    }

    fn every_field() -> EngineSettings {
        EngineSettings {
            cache_mib: Some(96),
            cache_burst_mib: Some(256),
            peers: Some(60),
            bt_port: Some(51413),
            dht: Some(false),
            public_trackers: Some(false),
            upnp: Some(true),
            natpmp: Some(false),
            stall_timeout_secs: Some(45),
            download_limit_kib: Some(2048),
            upload_limit_kib: Some(64),
            update_check: Some(false),
        }
    }

    /// The settings lie under five keys, but a save is one transaction and a
    /// load one snapshot: a crash or a failed write between keys cannot leave
    /// new values beside old ones, nor can a load see half of a save.
    #[test]
    fn a_save_is_one_write_and_a_load_one_read() {
        let store = Counted::default();
        every_field().save(&store).unwrap();
        assert_eq!(store.writes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(EngineSettings::load(&store).unwrap(), every_field());
        assert_eq!(store.reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Every field has one API name, the same in the JSON, in `locked` and in
    /// what differs, and merges on its own.
    #[test]
    fn field_names_match_the_json() {
        let json = serde_json::to_value(every_field()).unwrap();
        let mut names: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        names.sort_unstable();
        let mut fields = every_field().fields().map(|(name, _)| name);
        fields.sort_unstable();
        assert_eq!(names, fields);
        let all = Locked {
            cache: true,
            cache_burst: true,
            peers: true,
            bt_port: true,
            dht: true,
            public_trackers: true,
            upnp: true,
            natpmp: true,
            stall_timeout: true,
            download_limit: true,
            upload_limit: true,
            update_check: true,
        };
        let mut locked = all.names();
        locked.sort_unstable();
        assert_eq!(names, locked);
        assert!(Locked::default().names().is_empty());
        let mut none = every_field();
        none.drop_locked(all);
        assert_eq!(none, EngineSettings::default());
        for name in fields {
            let one = EngineSettings::default().with(&every_field(), |field| field == name);
            let set: Vec<_> = one
                .fields()
                .into_iter()
                .filter_map(|(field, value)| value.map(|_| field))
                .collect();
            assert_eq!(set, [name]);
        }
    }

    #[test]
    fn differing_treats_a_burst_within_the_cache_as_off() {
        let at = |cache, burst| EngineSettings {
            cache_mib: Some(cache),
            cache_burst_mib: Some(burst),
            ..every_field()
        };
        assert!(at(64, 0).differing(&at(64, 64)).is_empty());
        assert_eq!(at(64, 128).differing(&at(64, 192)), ["cache_burst_mib"]);
        assert_eq!(
            at(32, 64).differing(&at(64, 64)),
            ["cache_mib", "cache_burst_mib"]
        );
    }
}
