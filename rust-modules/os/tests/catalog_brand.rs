// The brand transform is build-script-only, so the integration test compiles its sibling modules
// directly and lets `catalog_brand`'s unit tests run against the same private rules the build uses.
#[allow(dead_code)]
#[path = "../build_support/catalog.rs"]
mod catalog;
#[allow(dead_code)]
#[path = "../build_support/catalog_brand.rs"]
mod catalog_brand;

#[cfg(test)]
mod shipped_config {
    use super::catalog::{Catalog, LanguageSpec};
    use std::collections::BTreeMap;

    fn spec(tag: &str) -> LanguageSpec {
        LanguageSpec {
            tag: tag.into(),
            variant: String::new(),
            native_name: tag.into(),
            region: "en-US".into(),
            script: "Latn".into(),
            plurals: vec!["one".into(), "other".into()],
            excluded_regions: Vec::new(),
            row: 1,
        }
    }

    fn catalog(tag: &str) -> Catalog {
        Catalog { spec: spec(tag), entries: BTreeMap::new(), origin: BTreeMap::new() }
    }

    #[test]
    fn the_shipped_brand_config_applies_to_every_shipped_language() {
        let mut catalogs: Vec<Catalog> = ["en", "be", "es", "de", "fr", "pt", "ru", "pl", "nl"]
            .iter()
            .map(|tag| catalog(tag))
            .collect();
        super::catalog_brand::apply(&mut catalogs).expect("the shipped brand.json must apply cleanly");
        for catalog in &catalogs {
            assert!(!catalog.entries.is_empty(), "additions landed for {}", catalog.spec.tag);
            assert_eq!(
                catalog.entries["settings.addons.sync"].as_str().or_else(|| {
                    catalog.entries["settings.addons.sync"].get("value").and_then(|v| v.as_str())
                }).is_some(),
                true,
                "an added key has text for {}",
                catalog.spec.tag
            );
        }
    }
}
