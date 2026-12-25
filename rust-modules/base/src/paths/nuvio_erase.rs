//! every on-device path Nuvio Native owns, for Settings ▸ Privacy & data's
//! one destructive sweep.
//!
//! Upstream's erase path names session and telemetry candidates. The fork keeps a single redb
//! file (`nuvio.redb`) plus addon/config files, a poster cache, torrent swarm state, a probe
//! verdict and installed HUD packages OUTSIDE that set. Enumerating them here, next to the path
//! resolution they mirror, keeps the sweep from growing a second definition of the install id:
//! every path below is keyed by `app_id()`, so a debug build's erase cannot reach the stable or
//! nightly install's data.

use super::{app_id, hud_candidates, image_cache_candidates, in_runtime_dir, p2p_state_candidates, persistent_state_root, runtime_dir};
use std::path::{Path, PathBuf};

/// all four roots `nuvio_data_dir()` chooses between, not just the winner.
/// A jail or firmware change can leave an older rung behind; an erase that only visits the
/// currently writable one would leave the household's records on the set.
pub fn data_dir_candidates() -> Vec<PathBuf> {
    vec![
        PathBuf::from(format!("/media/developer/{}.nuvio", app_id())),
        persistent_state_root().join("nuvio"),
        PathBuf::from(format!("/media/developer/temp/{}-nuvio", app_id())),
        runtime_dir().join("nuvio"),
    ]
}

/// every path the Nuvio half of "Delete all local data" must visit.
///
/// Directories are listed before their files' parent so a failed child removal is still reported
/// on its own. `plx_nuvio_store::erase` clears the tables first, so a read-only rung that cannot
/// be unlinked still holds no data.
pub fn all_data_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut push = |path: PathBuf| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    for data in data_dir_candidates() {
        push(data.join("shim")); // the one redb file and its legacy siblings
        push(data.join("addons.json"));
        push(data.join("settings.json"));
        push(data);
    }
    for cache in image_cache_candidates() {
        push(cache);
    }
    for state in p2p_state_candidates() {
        // The probe verdict lives beside the swarm state, in the parent directory.
        if let Some(parent) = state.parent() {
            push(parent.to_path_buf());
        }
        push(state);
    }
    for hud in hud_candidates() {
        push(hud);
    }
    // Handoff files from the dev shell: an imported addon set is account data too.
    push(in_runtime_dir("nuvio-import.json"));
    push(in_runtime_dir("nuvio-import"));
    // A synthetic boot's private store is deleted at boot, but an erase must not leave one behind.
    push(in_runtime_dir("nuvio-synthetic.redb"));
    paths
}

/// refuse to erase anything that is not this install's own data root. The
/// sweep never calls this on a path it did not enumerate, but the check is cheap and keeps a
/// future edit from turning an app-id-keyed sweep into a prefix wildcard.
pub fn is_owned(path: &Path) -> bool {
    let Some(text) = path.to_str() else { return false };
    let id = app_id();
    if path == runtime_dir() || path == persistent_state_root() || path == super::app_dir() {
        return false;
    }
    let under = |root: &Path| path != root && path.starts_with(root);
    if under(&persistent_state_root()) || under(super::app_dir()) {
        return true;
    }
    if runtime_dir() == Path::new("/tmp") {
        // The stable install shares `/tmp` with the rest of the system, so only its known entries
        // are owned; a debug install has its own `/tmp/<app id>` root and may own anything under it.
        let known = ["nuvio", "nuvio-import", "nuvio-import.json", "nuvio-synthetic.redb",
            "imgcache", "huds", "serverp2p"];
        if known.iter().any(|name| {
            text == format!("/tmp/{name}") || text.starts_with(&format!("/tmp/{name}/"))
        }) {
            return true;
        }
    } else if under(runtime_dir()) {
        return true;
    }
    let roots = [
        format!("/media/developer/{id}.nuvio"),
        format!("/media/developer/{id}-imgcache"),
        format!("/media/developer/{id}-engine-p2p"),
        format!("/media/developer/{id}-huds"),
        format!("/media/developer/temp/{id}-nuvio"),
        format!("/media/developer/temp/{id}-imgcache"),
        format!("/media/developer/temp/{id}-engine-p2p"),
        format!("/media/developer/temp/{id}-huds"),
        format!("/media/internal/.{id}"),
        format!("/media/internal/.{id}-imgcache"),
        format!("/media/internal/.{id}-engine-p2p"),
        format!("/media/internal/.{id}-huds"),
    ];
    roots.iter().any(|root| text == root || text.starts_with(&format!("{root}/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_erase_target_is_this_installs_own_data() {
        let paths = all_data_paths();
        assert!(!paths.is_empty());
        for path in &paths {
            assert!(is_owned(path), "not an owned data path: {}", path.display());
            assert!(path.components().count() > 1, "never erase a bare root: {}", path.display());
        }
    }

    #[test]
    fn shared_temp_nuvio_rung_is_erased() {
        let expected = PathBuf::from(format!("/media/developer/temp/{}-nuvio", app_id()));
        assert!(data_dir_candidates().contains(&expected));
        assert!(is_owned(&expected));
        assert!(all_data_paths().contains(&expected.join("shim")));
    }

    #[test]
    fn a_name_alone_never_makes_a_path_owned() {
        for path in [
            "/etc/shim",
            "/media/developer/other.nuvio/shim",
            "/tmp/other/shim",
            "/var/lib/state/addons.json",
        ] {
            assert!(!is_owned(Path::new(path)), "{path} must not be erase-owned");
        }
        let sibling = format!("/media/developer/{}-other.nuvio/shim", app_id());
        assert!(!is_owned(Path::new(&sibling)), "prefix collision: {sibling}");
    }

    #[test]
    fn no_other_flavours_path_can_reach_the_list() {
        let other = format!("/media/developer/{}-other.nuvio", app_id());
        assert!(!all_data_paths().iter().any(|p| p.to_string_lossy().contains(&other)));
        let paths = all_data_paths();
        let mut seen = std::collections::HashSet::new();
        assert!(paths.iter().all(|p| seen.insert(p)), "duplicate target in the erase list");
    }
}
