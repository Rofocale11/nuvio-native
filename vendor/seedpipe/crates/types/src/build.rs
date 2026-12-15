//! What this build is: the product version and, for release builds, the commit
//! and date it was built from.
//!
//! The version is the workspace version, which every crate inherits, so this
//! is the one place the CLI, the HTTP API, the web console, `/metrics`, the
//! BitTorrent handshake and the TV app read it from. The release workflow sets
//! SEEDPIPE_BUILD_COMMIT and SEEDPIPE_BUILD_DATE at compile time; a plain
//! `cargo build` has neither, which keeps local builds reproducible. rustc
//! tracks `option_env!` itself, so changing either variable rebuilds this crate
//! and its dependents without a build script.

/// The product version, for example "0.1.0".
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The commit this build was made from, when the build set one.
pub const COMMIT: Option<&str> = non_empty(option_env!("SEEDPIPE_BUILD_COMMIT"));

/// The commit date (YYYY-MM-DD) this build was made from, when the build set one.
pub const DATE: Option<&str> = non_empty(option_env!("SEEDPIPE_BUILD_DATE"));

/// The version with whatever build details are known:
/// "0.1.0 (3f2a9c1d0b7e 2027-01-15)", "0.1.0 (3f2a9c1d0b7e)" or "0.1.0".
pub fn describe() -> String {
    describe_with(VERSION, COMMIT, DATE, None)
}

/// `describe` for given parts, with `extra` (such as the platform) appended
/// inside the parentheses after a comma: "1.2.3 (0123abc 2026-12-01, linux-x86_64)".
/// Blank parts are skipped.
pub fn describe_with(
    version: &str,
    commit: Option<&str>,
    date: Option<&str>,
    extra: Option<&str>,
) -> String {
    let build: Vec<&str> = [commit, date]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let extra = extra.map(str::trim).filter(|part| !part.is_empty());
    match (build.is_empty(), extra) {
        (true, None) => version.to_owned(),
        (true, Some(extra)) => format!("{version} ({extra})"),
        (false, None) => format!("{version} ({})", build.join(" ")),
        (false, Some(extra)) => format!("{version} ({}, {extra})", build.join(" ")),
    }
}

/// An empty variable (`SEEDPIPE_BUILD_COMMIT=`) means unknown, like an unset one.
const fn non_empty(value: Option<&'static str>) -> Option<&'static str> {
    match value {
        Some(value) if !value.trim_ascii().is_empty() => Some(value.trim_ascii()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_the_workspace_version() {
        // This crate inherits `version.workspace = true`, so its package
        // version is the one in [workspace.package].
        let workspace = include_str!("../../../Cargo.toml");
        let line = format!("\nversion = \"{VERSION}\"\n");
        assert!(
            workspace.contains(&line),
            "{line:?} not in the workspace Cargo.toml"
        );
        assert!(include_str!("../Cargo.toml").contains("version.workspace = true"));
        assert!(describe().starts_with(VERSION));
        assert!(!COMMIT.is_some_and(str::is_empty));
        assert!(!DATE.is_some_and(str::is_empty));
    }

    #[test]
    fn describe_names_what_is_known() {
        assert_eq!(describe_with("0.1.0", None, None, None), "0.1.0");
        assert_eq!(
            describe_with("0.1.0", Some("3f2a9c1d0b7e"), None, None),
            "0.1.0 (3f2a9c1d0b7e)"
        );
        assert_eq!(
            describe_with("0.1.0", Some("3f2a9c1d0b7e"), Some("2027-01-15"), None),
            "0.1.0 (3f2a9c1d0b7e 2027-01-15)"
        );
        assert_eq!(
            describe_with("1.2.3", Some(" "), Some("2026-12-01"), None),
            "1.2.3 (2026-12-01)"
        );
    }

    #[test]
    fn describe_appends_extra_after_the_build() {
        assert_eq!(
            describe_with("1.2.3", None, None, Some("linux-x86_64")),
            "1.2.3 (linux-x86_64)"
        );
        assert_eq!(
            describe_with(
                "1.2.3",
                Some("0123abc"),
                Some("2026-12-01"),
                Some("linux-x86_64")
            ),
            "1.2.3 (0123abc 2026-12-01, linux-x86_64)"
        );
    }

    #[test]
    fn blank_variables_mean_unknown() {
        assert_eq!(non_empty(None), None);
        assert_eq!(non_empty(Some("")), None);
        assert_eq!(non_empty(Some("  ")), None);
        assert_eq!(non_empty(Some(" abc ")), Some("abc"));
    }
}
