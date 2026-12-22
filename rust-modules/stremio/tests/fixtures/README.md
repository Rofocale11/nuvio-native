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

Recorded Trakt public-list API responses (anonymous `trakt-api-key` requests, 2026-12-21) for the
Trakt client and source-mapping regression tests in `stremio/src/trakt.rs` and
`stremio/src/collections.rs`; the collection lists are trimmed to two rows where noted. They hold
public catalogue metadata and artwork paths only, no access token or account data:

- `trakt_list_details.json` — `GET /lists/34808679?extended=full,images`, list summary with ids,
  images, item count and sort pair; sha256
  `05631338b26e90b3782b4050d06acfb32a1ea377acc25f3dfcb69bafa007c064`.
- `trakt_list_items_movies.json` — first two rows of `GET /lists/.../items/movie?extended=full,images`
  with IMDb/TMDB ids, ratings, runtimes, certifications and image arrays; sha256
  `80172ee3efad4f0824e8dee62e8d9f495f7c337ba48e23b1d937266c1ab5b1f9`.
- `trakt_list_items_shows.json` — first two rows of `GET /lists/.../items/show?extended=full,images`
  (first-aired dates, show ids, images); sha256
  `b16b7711d35c81eda787302874e4618a75efcb538c0e9e714a5d82cbbcee006b`.
- `trakt_lists_trending.json` / `trakt_lists_popular.json` — first two entries of
  `GET /lists/trending` / `GET /lists/popular` with prominent-list counts and nested list summaries;
  sha256 `3c0f76e5f96752a0db21aa38ec7a1a3f25d8fbfd9533fc439ccd9e07111ef76f` and
  `d704b1152ff5e1c887652307e3419bd819f215222c7dfb59d26228567f7bc833`.
- `trakt_search_list.json` — first two entries of `GET /search/list?query=...` with `type: "list"`
  rows; sha256 `a593d091ea954686932b7d52fe83663c8352992a93cb511c06add7af054fc2dd`.
