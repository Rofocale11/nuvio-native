//! Code generation for the os layer: the `i18n::msg` localization catalog and the language registry's `Preference`/`Language` enums and the
//! install-identity `Flavor` enum `storage::state` includes. Nothing else happens at build time
//! here, and nothing here links anything: the host link configuration (SDL, GL, the nanosvg object)
//! belongs to the application crate's build script, which owns the final binary.
//!
//! Both generators write into this crate's `OUT_DIR` and both are included only from this crate
//! (`i18n/mod.rs`, `storage/state.rs`). The storage helper (`plxnative-storage`) includes
//! `storage/state.rs` by `#[path]` and runs `install_identities` from its own build script, so the
//! client and the helper cannot disagree about which installs exist.
//!
//! The inputs are the only things this script re-runs for: the catalog sources under `locales/`,
//! the packaging manifest of installs (plus optional `PLX_EXTRA_INSTALL_IDENTITIES`), and the two
//! generator files. Ordinary builds keep `PLX_EXTRA_INSTALL_IDENTITIES` unset and never re-run it.

use std::path::{Path, PathBuf};

#[path = "build_support/catalog.rs"]
mod catalog;
// Fork Nuvio: brand copy lives in fork-owned nuvio-locales/, not in upstream locale files, so
// an upstream merge cannot reintroduce Plex wording or freeze upstream translations behind ours.
#[path = "build_support/catalog_brand.rs"]
mod catalog_brand;
#[path = "../build_support/install_identities.rs"]
mod install_identities;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_support/catalog.rs");
    println!("cargo:rerun-if-changed=../build_support/install_identities.rs");
    println!("cargo:rerun-if-changed=../../locales");
    println!("cargo:rerun-if-changed=../../nuvio-locales");
    // Fork Nuvio: the brand hook lives in a build-script-only child module; the transformation
    // is passed in so catalog.rs stays compilable as the host tests' `i18n::catalog_tests`.
    if let Err(mut errors) = catalog::build_with(
        Path::new("../../locales"),
        &PathBuf::from(std::env::var_os("OUT_DIR").unwrap()),
        catalog_brand::apply,
    )
    {
        errors.sort();
        for e in &errors {
            eprintln!("{e}");
        }
        panic!("localization catalogs: {} error(s), listed above", errors.len());
    }

    install_identities::emit(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci/install-identities.json"));
}
