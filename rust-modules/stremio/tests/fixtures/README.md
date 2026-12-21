# Nuvio collections fixtures

Public community collection packs copied verbatim for normaliser and resolver regression tests:

- `collections_perfect.json` — Nuvio Perfect Collections
  (`https://raw.githubusercontent.com/luckynumb3rs/stremio-perfect-setup/main/templates/Nuvio-Collections.json`),
  sha256 `6542776b8031ad7ea0c89e47a53778e8df4d6877af73d0efc424c96d68148e9b`:
  8 collections, 83 folders, 174 addon sources.
- `collections_kaptain.json` — Kaptain's Mega Nuvio Native 0.61
  (`https://raw.githubusercontent.com/DaanVT86/Kaptain-Collection/main/Kaptain_Mega_Nuvio_Native_0.61.json`),
  sha256 `80bb8b276f2d6be7d0276addde7f33c19e829071cf16842ed9b1beacbda829b0`:
  11 collections, 362 folders, 822 TMDB and 933 Trakt sources.
- `collections_maliking.json` — `mali-king/nuvio-collections`
  (`https://raw.githubusercontent.com/mali-king/nuvio-collections/main/nuvio-collections.json`),
  sha256 `d1cebb3f25a13d15924c8f8cc2117f2b9c43b15047dfc547dfc1630d0967eedc`:
  13 collections, 247 folders, 940 TMDB sources including networks, directors and watch-provider
  discover rails.

They contain public catalogue metadata and artwork URLs only; no account session or private
library data. Re-download them only when testing a normaliser change against the real packs.

Recorded TMDB responses for the collection source resolver regression tests in
`stremio/src/collections.rs` (synthetic fixture payloads, not live captures):

- `tmdb_list_details.json` — a `/list/{id}` page mixing movies and shows, blank-title fallback,
  duplicate and cross-type same-id rows.
- `tmdb_collection_10.json` — a `/collection/{id}` movie-part list with a blank-title part.
- `tmdb_person_combined_credits.json` — cast and crew careers with director/non-director jobs.
- `tmdb_discover_movie.json` / `tmdb_discover_tv.json` — `/discover/{movie|tv}` pages with
  title fallbacks, missing artwork/date fields and duplicate ids.
