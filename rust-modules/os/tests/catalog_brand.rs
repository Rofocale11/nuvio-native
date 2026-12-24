// The brand transform is build-script-only, so the integration test compiles its sibling modules
// directly and lets `catalog_brand`'s unit tests run against the same private rules the build uses.
#[allow(dead_code)]
#[path = "../build_support/catalog.rs"]
mod catalog;
#[allow(dead_code)]
#[path = "../build_support/catalog_brand.rs"]
mod catalog_brand;
