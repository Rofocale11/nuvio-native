# Trailers in Nuvio Native

How a YouTube trailer becomes a playable clip, how the detail page previews it, and how the
one-shot "Play Trailer" press differs from autoplay. Audited against the shipped tree on
2026-12-15; when a constant below changes, change the code first and then this file.

This document describes **fork behaviour**. The PMS-shaped `ratingKey`, `Media`/`Part`, `/extras`
and `/library/parts` vocabulary is a compatibility boundary, not a Plex feature. Companion
documents: `PLAYBACK.md` (probe, route and decision), `ID-MANAGEMENT.md` (synthetic key ranges),
`TMDB.md` (where the video ids come from), `DETAIL-LATENCY.md` (why resolution moved off the
detail open) and `docs/trailer-ux-plan.md` (the original UX investigation, not the shipped spec).

## The pipeline in one line

```
TMDB videos / Cinemeta meta
  → candidate YouTube ids (shim_pms::trailer_candidates)
  → in-process innertube resolver (shim_trailer::InnertubeResolver)
  → TrailerResolved: DASH video+audio pair, or 360p muxed fallback
  → [every candidate refused] → YouTube title search → new ids → same walk
  → probe + tail-reach gate (shim_pms::publish_trailer)
  → clip row with own ratingKey and Part ids (build_trailer_row)
  → GET /library/parts/<id> (MPD 200 or muxed 302)
  → plx_nuvio_dash parser + play-feed's DASH demux over fMP4
  → Feed preview session (autoplay) or a full play with TRAILER_CONTEXT
```

There is no third-party trailer proxy in the byte path and no UA spoof for googlevideo. The
signed URLs are handed to the transport as they came from YouTube; the shared HTTPS Range
transport fetches the MPD's byte ranges. The old Node trailer-proxy child
(`js-service/trailer-proxy.js` / `shim_trailer::TrailerProxy`) has been **removed** —
`publish_trailer` passes no BaseURL overrides and the direct googlevideo path is the only
one. Do not "fix" a 403 by reintroducing a proxy hop.

## 1. Finding the trailer ids

`Shim::trailer_candidates(rk, with_alternates)` in `rust-modules/pmsshim/src/shim_pms.rs` builds an
ordered, de-duplicated list of `(youtube_id, title)`:

1. **TMDB `videos`** — trailers first, then teasers, only `site == "youtube"`. It reads the
   `videos` answer already cached in the fork-owned enrichment row first; a network fallback is
   only used when that row has no videos and never under `cfg(test)`. An empty title becomes
   "Official Trailer".
2. **Cinemeta meta** — `trailer_streams` and `trailers` from the title's meta row, with its own
   `name`/`title` as the label. For a real key this is always consulted; for a synthetic key only
   when TMDB named nothing, so a related-show key does not pay a live `tmdb:` meta miss per Part.
3. **IMDb fallback** — when nothing else was found and the meta has a different `tt…` id, the
   same title's IMDb-keyed meta is tried.

`shelf_candidates` takes at most **`MAX_TRAILERS = 12`** and keeps every id, including one the
resolver's block map holds. `push_candidate` dedupes by id. `docs/nuvio/MERGE-AUDIT-HISTORY.md` records why
the enrichment-cache read is a fork edit.

### The last resort: a title search

YouTube's anonymous age gate is permanent for an id — every client (VISIONOS, IOS, ANDROID, TV,
WEB) answers `LOGIN_REQUIRED` for a red-band trailer, and no client identity changes that. The
metadata sources name a handful of ids, so a title whose whole list is gated used to have nothing
at all. When the resolve walk refuses **every** candidate, `TrailerState::best_row` asks the resolver
for a title search (the `<title> <year> trailer` query, the same VISIONOS innertube client, one
`youtubei/v1/search` POST) and walks the answer's ids exactly like the metadata's: the block map,
the 30-minute decipher cache, the publish-first walk and the publish gate all apply unchanged. Only the
id list crosses the wire; nothing about the search result is trusted as playable.

The searched copies are ordinary uploads and are usually **not** gated, which is the point — the
trailer exists on YouTube under an id TMDB never listed. `TRAILER_SEARCH_TRIES = 4` bounds one
walk's share, and because blocked ids are filtered *before* that cap, a later attempt walks further
down the same answer instead of re-asking a refused head.

The resolver also returns each hit's own title: the substituted row is named with it, so two chips that
land on the same upload read as the same trailer instead of as two mysteries. And the answer is
deduped by title, because a popular trailer appears many times as reuploads — the walk used to hand
three Jigsaw chips three ids of one trailer. YouTube surfaces only one Jigsaw trailer, so its chips
all substitute that one; the ranking cannot invent a teaser the search does not return.

The answer is **ranked for what it is**, not for YouTube's relevance. The resolver sorts by tier
first and by quality second: a hit that names the film *and* says trailer/teaser/bande-annonce,
then a hit that names the film, then any trailer, then neutral hits, and the music videos,
visualizers, scene clips, recaps and reactions last. Naming the film has to outrank "is a
trailer", because a documentary *about* the film is a trailer that is not the film's: Showgirls'
third chip was handed "You Don't Nomi OFFICIAL TRAILER" until relevance to the film became a tier
of its own, and the first cut handed it a fan music video ("Venus Blake - Groupies … Visualizer
Music Video 2025") because ranking ignored what the hit was. The list is wider than the resolve
budget (`TRAILER_SEARCH_CANDIDATES = 8` against `TRAILER_SEARCH_TRIES = 4` resolves), so a head
that is entirely gated still leaves a genuine trailer for the next tile.

Two further properties, learned on the set:

- **Each tile gets a different copy, and keeps it.** A refused tile's chosen id is remembered
  per `(title, tile)`, so a re-press replays it; every id a title has played is kept in an
  append-only list and excluded from the next tile's pick. An offset into the answer was not
  enough: the autoplay scan can publish twice in a race (the background warm and the player's
  first Part request), and the taller copy still fell inside the sibling's window — Irreversible's
  two gated trailers kept playing one 4K re-upload. They now play two different uploads, each at
  the first verified rendition still unclaimed.
- **The shelf keeps every chip, deliberately** (owner decision, 2026-12-14). When a title's whole
  trailer list is age-gated the shelf does not collapse to a single tile: the viewer sees the
  title's real trailer list, and each chip either plays its own copy or the substitute it found.
  For a film with only one anonymously playable trailer (Jigsaw) that means several chips showing
  that one trailer — the HUD names the upload, and that is preferred over hiding chips.
- **A chip never replays a copy another chip is already showing.** `row_at` reads the per-tile
  published ids, and a chip whose own copy another chip already plays substitutes instead
  (the log names the reason: `that copy already plays on another tile`). Publish-first made
  the old route to that collision (the retired tallest-wins scan publishing chip 1's id as
  chip 0 — Showgirls measured chip 0 playing `wGvXwCU7i10` while chip 1 WAS `wGvXwCU7i10`)
  mostly unreachable; the guard stays for concurrent warm/press races.
- **A copy another chip plays is the last resort, never a 404.** When nothing unclaimed is
  playable, the walk repeats once *without* the distinctness filter: a repeated video beats a
  press that does nothing. The same reason lets a chip whose substitution finds nothing fall back
  to its own copy when that copy is playable (it was only skipped because a sibling showed it).
  A remembered substitute is forgotten if it stops playing, so a tile cannot be trapped on a dead
  upload for the life of the process.
- **The fallback publishes the first copy that verifies — and demotes across copies.**
  Its walk resolves up to `TRAILER_SEARCH_TRIES` copies inside the one press deadline;
  the first searched copy with a publishable pair (any height) ends the scan. Only a
  *published* row ends it: if a copy refuses at the publish gate (all opens 403, or no
  decodable pair and no muxed floor — measured on the set 2026-12-15), the walk continues
  to the next searched id. A copy whose opens all refuse is first reminted same-id once
  (§4); after `TRAILER_SEARCH_URL_REFUSALS = 2` such refused searched copies the scan
  treats it as an edge wave, fails the press fast, and keeps any remembered substitute
  pinned rather than forgetting it. With the title ranking above, every substitution
  measured on the set has been a genuine 1080p trailer rather than a re-upload or a
  music video.

Two consequences worth stating plainly:

- **It never runs on a detail open.** The search sits in the resolve walk, which is entered by the
  player's first Part request or the background warm — the same place a decipher already ran. The
  shelf is still metadata-only.
- **A refused tile stays on the shelf, and substitutes on press.** The shelf used to drop every id
  in the block map, and that changed the list under a page that had already drawn it: measured on
  the set, the quality scan refused a title's second and third trailers while resolving the first,
  `/extras` then answered one row while the detail page still drew three cards, and a press on
  either vanished card resolved nothing at all (no `/library/parts` request in the event log).
  Indices are Part keys, so the list must be stable: every metadata candidate is a tile, a blocked
  id is skipped by the walk without a network call, and a pressed tile that cannot play its own
  copy plays the searched one instead.

Addon-supplied entries are held to the same kinds rule (`addon_video_wanted`): an entry that
names its `type` reaches the shelf only as a Trailer or Teaser — a `Clip`, `Featurette` or
behind-the-scenes entry filed under an addon's trailer list is dropped. An entry with no
`type` keeps the old trust (the `trailer_streams`/`trailers` field it arrived in already
promised a trailer). TMDB's own list never admits those kinds either: a title typically has
1–5 TMDB trailers against a long tail of scene clips, and the shelf is a trailer shelf.

## 2. Keys and Part ids

| Value | Rule | Where |
|---|---|---|
| Clip `ratingKey` | `5_000_000_000 + parent + index * 10_000_000_000` | `trailer_rk_at`, `TRAILER_KEY_BASE`, `TRAILER_KEY_SPAN` |
| DASH Part id | `clip * 1000 + 998` | `build_trailer_row` |
| Muxed Part id | `clip * 1000 + 999` | `build_trailer_row` |
| Part → clip | `pid / 1000`, `pid % 1000` in `{998, 999}` | `trailer_part_at` |
| Shelf `guid` | `nuvio://trailer/<parent>` for index 0, `nuvio://trailer/<parent>/<index>` after | `trailer_shelf_row_at` |

The clip is a **separate PMS row** with its own `Media`, `Part` and `/decision`; it never resolves
the film's ranked addon streams. The 5B base is deliberately above the synthetic title, person
and collection ranges, and the 10B span keeps the twelve clip slots from aliasing a parent key.
Part ids are bounded well below `i64::MAX` (there is a debug assertion for it).

## 3. Resolving the id (the slow half)

`rust-modules/pmsshim/src/shim_trailer.rs` defines the `TrailerResolver` seam. Production is
`InnertubeResolver` (`shim_trailer/innertube.rs`), which POSTs the player API through `plx_net`
(the platform's own libcurl):

- **One in-process resolve.** There is no child process to spawn, prime, kill or respawn. The
  boot prime (`TrailerResolver::prime`) mints the visitor token on a background thread while the
  viewer is still on Home; a resolve under the process-wide decipher gate is one player POST,
  bounded by one 4 s deadline per call clamped to the press deadline (the gate wait itself is
  deadline-bounded too),
  so a resolve cannot stack a fresh budget behind its queue wait. A transport failure, a timeout or an unparseable
  answer is a transient outcome — never cached, never an error string containing a URL; only an
  answer that parsed and refused the id is cached.
- **The mint carries the television's TLS fingerprint.** Measured on the dev set, URLs minted by
  Node 16's TLS stack received prefix-only grants (heads served, tails 403 from any fetcher)
  while URLs minted through the platform's libcurl/OpenSSL were served to the end — the grant
  keys on the minting fingerprint. `plx_net` is that same libcurl, so the full-grant path is
  kept without the curl binary the Node child had to exec.
- **Pacing.** A process-wide gate holds one decipher request at a time with at least 300 ms
  between starts (the boot prime takes a gate turn like any request); holding it across the
  request avoids a burst of youtubei POSTs throttling the TV's IP into zero formats. The side
  clients (IOS_PRODUCER, IOS, ANDROID) still run beside VISIONOS, but a ready VISIONOS pair
  waits for none of them: a side answer attaches only if it has already landed. Waiting out
  the Android muxed branch cost up to ~1.5 s per resolve for a 360p floor that every client
  now answers empty (host-verified 2026-12-15), so the grace race is gone.
- **Device ceilings.** `with_device_limits()` reads `plx_os::devcaps` and lists codecs in
  preference order — AV1, then VP9, then h264 — including AV1/VP9 only when that row exists;
  h264 is always listed, last. The highest listed decoder row (clamped to 1080–2160) is the
  rendition ceiling, so a 4K set gets 4K trailers. The publish walk is single-flight per tile
  (one probe/tail walk, not one per caller): the detail warm, the shelf read and the player's
  first Part request all ask for the same tile, and the duplicate walks used to contend for the
  reach transport until a healthy pair's 3 s tail check timed out and demoted it.

The resolver POSTs `youtubei/v1/player` with the **VISIONOS** client and that visitor identity
(`X-Goog-Visitor-Id`). The token comes from the player API itself: a no-identity POST answers
`LOGIN_REQUIRED` in a few hundred bytes but its `responseContext` carries a fresh `visitorData`,
which the resolver caches until it fails. It is not refreshed on a timer: `visitorData` has a
creation timestamp, no expiry field, and host measurement held one token through 70 s of fresh
mints with head, middle and tail ranges all served (206); the earlier 30 s cache life was a
conservative workaround whose device evidence was confounded with a curl candidate latch.
Instead the token is refreshed reactively: when a POST with it answers `LOGIN_REQUIRED` again
(unless the refusal is already proven to be the id's, not the token's: a parallel branch parsed
the same `LOGIN_REQUIRED` for this id, or the token was minted under `FRESH_TOKEN_AGE` (5 s) ago,
so refreshing then would only re-ask the age gate twice), or when the publish gate sees a
URL-refusal wave — it calls `invalidate_visitor` before its same-id remint after all-open-refused
URLs, so that recovery mints a fresh token instead of repeating the stale token's 403 wave inside
the press. Both degradation shapes previously seen on the device — all-403 and prefix-only grants
without `LOGIN_REQUIRED` — surface at the publish gate, so a successful long session needs no
timed token traffic. That VISIONOS client
is measured to serve adaptive tracks to their **end** (IOS_PRODUCER likewise, host-verified
2026-12-15); other anonymous clients historically grant only the first 60 s, which the
publish gate's tail-reach check exists to catch. The resolver ranks DASH pairs by height, then HDR
over SDR at equal height (the `qualityLabel` HDR mark, de-duped per codec+height+HDR so HDR
twins survive), then codec preference in the device table (AV1 before VP9 before h264, each
only where the set can decode it), and returns the best pair with the next ranked pairs as
`alternates` for the shim to walk on refusal. The ranked list is capped at `DASH_PAIRS = 4`
plus the best pair of any listed codec the cap crowded out, so the walk always ends at that
codec's best rendition. It ranks the original audio track (`audioIsDefault`) above untagged
audio and auto-dubs (`isAutoDubbed` ranks last but is not excluded — it can still win when no
non-dubbed mp4a track exists), and falls back first to **IOS_PRODUCER** adaptive — a current
cookieless identity (added by yt-dlp 2026.11) with a plain h264/mp4a ladder, tails verified
served to the end on host 2026-12-15 — then to IOS adaptive, whose identity stays frozen at
the last version returning plain URLs (the newest IOS/Android client versions answer
SABR-only rows with no URL at all, host-verified the same day, so bumping them would break
the branch). IOS_PRODUCER refuses age-gated ids like every other client (the same host run,
three gated ids): it is insurance for ordinary refusals, never an age-gate bypass, and the
title search remains the gated path. The ANDROID muxed itag-18/360p file attaches only
opportunistically. The muxed attach is best-effort: host checks on 2026-12-14/15 found the
ANDROID client answering `formats` empty (26 adaptive rows instead), so when no progressive row
is offered, a resolve whose every DASH pair is refused ends with no trailer rather than a 360p
fallback. The homepage fetch survives only as the fallback for a token mint that stops carrying a
`visitorData`. It does not run a `signatureCipher` decipher: no measured client returns one that
needs it.

**Caching and age gate** (`shim_trailer::TrailerCache` / `resolve_cached`):

| Item | Value |
|---|---|
| Cache entries | 256 max; at the cap, expired rows go first, then the oldest surviving id |
| Positive answer | 30 min (signed URLs live for hours); evicted early when a publish walk fails entirely on open errors (dead signed URLs). The same press remints that id once (`trailer: reminting … after refused opens`); if it still refuses the answer stays evicted and the next press retries fresh instead of re-walking the dead set |
| Negative answer | 60 s, protocol refusals only (a blip must not freeze a tile for half an hour); transport failures are transient and uncached, so the next caller retries |
| Single-flight | `Flight` on youtube id, like the addon meta loop |
| `LOGIN_REQUIRED` id | Blocked for `BLOCK_TTL = 6 h`; the shelf walks to the next candidate. Persisted in the store's trailer cache table and reloaded age-honest at boot, so a restart does not re-walk gated ids |
| Title search | Cached per query for `SEARCH_TTL = 30 min`, `SEARCH_ENTRIES = 32` queries, single-flight per query; an empty answer is reused for `SEARCH_EMPTY_TTL = 60 s` and a transport failure is not cached. Answers are also persisted with the same TTL split; a memory miss promotes the stored row |
| Per-tile substitute | The copy a refused tile was given, kept in memory (`SUBSTITUTE_ENTRIES = 128`) and persisted for 30 days, so a re-press after a restart replays the same copy without re-searching |

The 256 cap is a conservative bound on a low-RAM television, not a URL or memory hard limit —
each answer holds a few signed strings. It used to `clear()` the whole table at the cap, so
roughly 21 titles (12 candidates each) threw away every still-valid 30-minute answer and made the
next browse re-pay a decipher round-trip per trailer. Eviction is now one id at a time.

The block map is consulted at resolve time, so a known age-gated trailer costs no network request
— but it is not used to hide the tile. Part ids encode the tile's index, so hiding a blocked id
renumbers the shelf under a page that has already drawn it; the tile stays and substitutes on
press (§1).

## 4. Choosing and validating a rendition

`trailer_shelf_rows(parent)` builds every tile **without resolving anything** — `/extras` is on
the detail page's critical path and used to spawn a Node child per title (a measured 3–5 s open
against a 1 s baseline). Each shelf row advertises a deterministic DASH Part key with a
placeholder 1080/h264 row and no `Stream[]`; the real row is built when that Part is requested.

`prefetch_trailer(parent)` then warms only **index 0** in a background `trailer-warm` thread
(no-op under test, at most 64 parents remembered) because the detail screen commits its
autoplay fetch at 0.3 s of hero stillness. `trailer_row` is the autoplay resolver:

- It publishes the **first candidate that verifies, at any height/codec** (owner rule
  2026-12-15: playback inside the press budget beats a taller rendition arrived late).
  The old quality scan — resolve up to `TRAILER_QUALITY_SCAN = 2` candidates and publish
  the tallest — is retired; the constant now only caps how many *resolved* candidates a
  scan may spend before the search fallback, and `DECIPHER_TRIES = 6` still bounds attempts
  past dead ids (bot-walled `formats=0`, age-gated, deleted), so two dead head ids cannot
  strand a title with a working trailer fifth in line. One exception: after
  **`GATED_BAIL = 2`** candidates land in the age-gate block map, the autoplay scan stops
  asking the metadata list and goes straight to the title search — two gated cuts of the
  same red-band trailer are enough evidence, and each further first refusal costs a
  resolve. (A pressed tile is unaffected: `row_at` still resolves its own copy exactly.)
  The whole walk — metadata scan, search fallback, publish gate — runs under ONE press
  deadline (`TRAILER_PRESS_BUDGET = 10 s`, minted in `best_row`/`row_at`; the publish
  gate itself keeps a 3 s floor past it — see `MIN_PUBLISH_BUDGET`): past it no new leg
  starts (the search leg is skipped entirely, and a remembered substitute is not forgotten
  for a copy that was never tried), and the next press re-walks on cached verdicts, which
  is usually instant. The honest bound is the press deadline plus at most one in-flight
  leg's remainder and the publish floor — legs are deadline-clamped (resolve gate wait
  and internal budget, search budget, probe/reach abandonment), but a leg already running
  when the deadline passes finishes its clamped span. Decipher stays sequential behind
  the process-wide gate (concurrent requests throttle the TV IP into `formats=0`).
  An all-open-refused mint is a **URL-refusal wave**, not a run of unpublishable
  candidates: the publish walk drops the cached visitor token and remints that id once (§4),
  and a metadata scan that still
  sees `TRAILER_URL_REFUSALS = 1` such candidate fails the press fast
  (`trailer: url-refusal wave …`) without walking further metadata ids or the title
  search; the search fallback allows `TRAILER_SEARCH_URL_REFUSALS = 2` searched copies.
  The next press retries on fresh signed URLs. The stable 0.1.6 event log showed 29 of
  41 fresh resolves all-403 on every rendition across three titles, with the same ids
  serving on a later fresh mint; the log cannot pin the edge-side cause of the wave.
- **When nothing resolved, the title is searched.** The fallback (§1) costs one
  `youtubei/v1/search` POST (its own 3 s cap, inside the same press deadline) plus the ids
  it contributes — up to `TRAILER_SEARCH_TRIES` resolves, publishing the first searched copy
  that verifies at any height, and demoting to the next searched id when a copy has no
  publishable pair — and only a title whose metadata list was already fully refused pays
  it. Measured on the host against the then-current child (2026-12-14): 451 ms for the
  search, 227 ms for the first searched id's resolve (warm child), ~0.68 s in total, after
  the ~0.44 s the gated refusal itself had already cost. It runs in the warm thread that
  starts at 0.3 s of hero stillness, so the **detail page does not wait for it**; the trailer
  preview or the press does, by about that much.
- `trailer_rung(width, height)` uses width as well as height, so a 3840×1600 trailer is still 4K.
  Rungs: 2160 / 1080 / 720 / 576 / 480. (Ranking inside one candidate's pairs still uses
  the rung; the scan no longer compares candidates by height.)

`publish_trailer` evaluates the candidate's ranked pairs **in waves in parallel** under
the press deadline — the serial walk measured 65 s+ on the set (2026-12-15 Irishman log:
pairs probed one after another, one burning 38.8 s). The first wave is only the top
`TRAILER_FIRST_WAVE_PAIRS = 2` pairs (the top pair plus one alternate), and the first
publishable tier-0/1 verdict that lands in a wave publishes at once: the sibling worker is
cancelled (`probe_head_timed_cancellable` / the reach wait) rather than joined, so a slow
pair in the wave cannot hold the gate open, and a healthy trailer never opens the
remaining alternates. That fixes the stable 0.1.6 log's 52 healthy head probes (median
2.13 s, 13 at ≥ 3 s), where the walk opened every ranked pair (four or five, ~20–25 fresh
TLS dials) before publishing. Remaining alternates are probed only when the first wave yields
nothing publishable. Each pair gets two checks, run together:

1. The **bounded HEAD probe** (`ProbeCache::probe_head_timed`, abandoned at the walk's
   remaining budget): `find_stream_info` capped at 16 KiB / 250 ms of media
   (`probe_url_bounded`, falling back to the full probe when the bounded window cannot
   identify the stream), because the gate needs only header facts — `mp4`/`mov`/`webm`/`mkv`
   (WebM is the VP9/AV1 arm; `mkv` must be allowed or every 4K pair is demoted), h264/VP9/AV1,
   decodable. The previous unbounded movie probe read libavformat's ~5 MiB default window
   over an open-ended transfer and measured **8594 ms** on a Shawshank AV1 pair (2026-12-10
   device log). The head verdict (result + the run's own elapsed) is cached 60 s in the
   shim, never in the durable movie cache. The probe's curl OPEN is deadline-bound too
   (watchdog + abort in `plx_nuvio_probe`, added 2026-12-15: reads honoured the deadline
   but a crawling redirect/TLS open did not, and the bounded→full fallback re-opened —
   one pair measured 38.8 s against a nominal 10 s cap). A pair whose head elapsed exceeds
   **`TRAILER_PROBE_SLOW_MS` (3000 ms)** is a crawling edge (the Shawshank pair held 75 s
   at t=6 s) — now a *tier*, not a refusal (below).
2. `trailer_tracks_reachable(video, audio)` — with a boot-installed reacher, asks each track
   for its **last 64 KiB** within the remaining press budget (3 s standalone); anonymous
   clients that only serve the first 60 s pass the probe and then die mid-play. No reacher
   (host/tests) means the probe alone decides. A **served** verdict is kept for **60 s** keyed
   by the pair (asks under 1 s are not cached); refusals and timeouts are never cached — a
   failed URL must be re-opened or reminted, not read back as a cached failure. This lets a
   detail publish and the player's Part request share one pass without freezing a 403.

Selection is by tier, best first: **fast + tail-served, slow + tail-served, verified muxed
row, fast/slow + tail-timeout**. Within a wave the first publishable verdict to arrive
publishes; among verdicts already queued when that happens, the lower tier then the
resolver's earlier rank wins (a fast top pair does not wait for a slower sibling). Across
waves the next wave is probed only if the previous one had nothing publishable. A pair
whose tail *hard-refused* (403/prefix-only grant)
never publishes at any tier — it demotes to the next candidate — while a tail *timeout*
(crawling edge, no answer in budget) publishes below the muxed floor: starting beats an
error surface (owner rule), and the chunked transport re-rolls crawling edges at play
time. An abandoned probe is unknown: never published, never evicts (a prober that returns
its own error at its deadline counts as abandoned, not as a hard failure). The
muxed row itself requires `mp4`/`mov` + h264 + decodable AAC. The URLs are never logged;
only verdicts are. The resolver deliberately does not tail-check the pair it returns: this
gate is the single verifier, so a primed resolve's critical path is one player POST plus
this gate's parallel evaluation (a cold or stale-token resolve still pays the visitor probe
first; no branch waits on a side answer).

If a candidate's whole publish fails on **open errors** — probe opens refused (403s), tail
reaches refused, or the muxed open refused — its cached decipher answer is evicted
(`trailer: evicted cached decipher for …`), drops the cached visitor token, and the same
press leader immediately remints that same id once inside the publish flight
(`trailer: reminting … after refused opens`, `trailer: remint published …`), so dead signed
URLs are not re-walked for the 30-minute positive TTL. A fresh mint of the same id is what
served seconds after a refusal on the set; the refusal belongs to the mint, not the video,
so the remint must not reuse the token that minted the refused URLs. If the remint also
refuses opens, the walk reports `UrlsRefused` and the scan counts it toward the URL-refusal
wave bound above (metadata one candidate, search two) before failing fast; a remembered
substitute is not forgotten on a wave bail. A total refusal on *identified* grounds
(tracks open but are undecodable) keeps the cache: fresh URLs would identify the same.
Slow-only pairs publish at a lower tier instead of refusing (§4).

Index 0 is therefore *"the title's first verified trailer"*. `trailer_row_at`
resolves **exactly** the clicked index for every other tile: a tile that plays plays its own copy,
never a substituted one. When its own copy is refused, the same title search runs and the playable
copy is published **on that tile's key** — the alternative was a 404 for a press, and the walled
case (`formats=0`, which the block map does not hold, so the tile stays on the shelf) is exactly
where a viewer meets it. An age-gated tile is not hidden either: it stays on the shelf, is
skipped by every walk without a network call, and substitutes on press (§1).

## 5. The clip row and the MPD

`build_trailer_row(parent, index, resolved, youtube_id, title)` emits a `type: "clip"`,
`subtype: "trailer"`, `extraType: 1` row with a YouTube `hqdefault.jpg` thumb, its own duration,
and one `Media` per surviving rendition:

- **DASH** — one part with both video and audio `Stream` rows, `addon_name: "YouTube"`, container
  `mp4` (h264/AV1) or `webm` (VP9), bitrate = video + audio, and resolution/frame-rate labels from
  the rungs above.
- **Muxed** — one part with h264/AAC streams at the resolved height.

`dash_manifest(d, video_url, audio_url)` in `shim_pms.rs` produces a **static SegmentBase MPD**:
two `AdaptationSet`s (video, then audio), each with one `Representation`, one `SegmentBase`
(init + index byte ranges) and a `BaseURL` that is the signed googlevideo URL (XML-escaped).
`GET /library/metadata/<rk>/extras` returns the shelf; `GET /library/metadata/<rk>/trailer`
returns the single resolved clip.

`GET /library/parts/<id>` answers an MPD with **200** and a muxed trailer with **302** to the
signed URL. It resolves a trailer Part on demand if the shelf row has not warmed it, before any
stream ranking.

The bundled FFmpeg has no `dash` demuxer, so `rust-modules/nuvio-dash` (`plx_nuvio_dash`, the
fork-owned strict parser) validates that exact MPD shape and
`rust-modules/play-feed/src/dash.rs` opens each track's BaseURL as a seekable progressive fMP4
source through the bundled `mov` demuxer — two independent format contexts, packets alternated
onto the two AU lanes. `dash.rs` is a child module of upstream `ff.rs`: the only upstream edits
are a `#[path]` declaration and the `.mpd` routing branch. There is no ABR; trailers are
direct-play. The manifest is capped at 1 MiB when fetched.

Each track is fetched as sequential **finite ranges of `DASH_RANGE_CHUNK_BYTES` (8 MiB)**
through the curl transport's opt-in chunked source (`plx_net::curlio`, `chunk_len`), rolling
over to the next chunk at each clean chunk end instead of holding one open-ended transfer for
the whole file. Measured on the host (2026-12-10): googlevideo paces one large open-ended
response to roughly the rendition bitrate — a 1080p h264 track dripped at ~6.1 Mbps against its
4.3 Mbps bitrate, a 2160p VP9 at ~28 Mbps against 26.5, a 1080p h264 at ~6.3 Mbps against
6.7 — so the demuxer could never get ahead of the playhead and every hold read as buffering;
finite ranges up to ~11 MiB arrived unpaced (an 8 MiB request at 26–76 MB/s depending on
rendition and edge), with the pacing threshold measured between 11 and 12 MiB. A chunked
source also **abandons a crawling chunk**: if a chunk's pace stays under 2 Mb/s (0.25 MB/s) past a 10 s age
it is written off (`curlio: chunk abandon …`) and reopened at the same byte on a fresh attempt —
per-connection edge luck varies by orders of magnitude (host finite chunks of one file: 148 Mbps
to 1.7 Mbps; one TV connection crawled at ~86 kbps for a whole chunk), and a reopen re-rolls it.
At most 3 write-offs per chunk position, then the slow chunk is ridden out. The muxed
fallback keeps the ordinary progressive open: it is 360p, reached only when every DASH pair
was refused, and its file is small enough that the paced realtime drip sustains it.

## 6. Two ways to play a trailer

### Background autoplay (the default)

`plx_media::player::preview` owns the session. `screens/src/detail/mod.rs` accumulates a dwell
while the hero is active, not promoted, no picture is playing, no preview occupies the engine,
and the item is neither blocked nor already played *this sitting at the hero*: natural
completion (EOS) and a BACK-dismiss while sitting there suppress a re-dwell only until the
viewer leaves the hero (focus or scroll away, not promoted), which clears the slot — so every
return to the very top is a fresh dwell that fires again (owner request,
2026-12-10; an earlier Fork rule marked a focus-halted preview played-for, so scrolling to
the bottom and back never refired). Autoplay is two timers (owner request, 2026-12-11,
the `docs/trailer-ux-plan.md` §2.1 mechanism): at `COMMIT_S = 0.3` s of hero stillness the
page emits `ContentReq::PreviewStart` with the extra's `rk`, `part`, codecs and title —
the fetch commits (resolve/demux flight) but its landing is HELD app-side, no engine
starts and no cycle is spent. At the reveal stillness (`REVEAL_S = 0.8` cold,
`REVEAL_RETURN_S = 0.5` warm) the page emits `ContentReq::PreviewReveal` and the held
landing admits its Load. Leaving the hero between commit and reveal abandons the fetch
for free. Warm means the trailer's publish/probe resolve has already run, judged keyed to
its cache rk (a swapped-in trailer reveals cold again): a picture shown for it this visit,
an admission ever accepted for it this process (the preview machine's fact, so a
revisit counts), or its extra has been present on the page a full `PUBLISH_AGE_S = 2.0`
already — the background publish warm spawns when the shelf lands, so by then it has had
its window even if no preview ever fired (the viewer who scrolls to the cast at 1 s and
returns at 30 s is warm). The shelf extra itself is a placeholder that never changes at
publish, so the screen cannot read the shim's publish cache directly; that trio is its
evidence. Dwell only
accumulates once a playable trailer extra has landed in the detail meta: firing earlier (the
shelf still in flight on a cold open) sent a doomed start that recorded `NoExtra` against the
parent rk and reset the dwell — the 2026-12-10 device log shows ×16 such blocks, including on
warm revisits until the shelf landed. Each accepted preview spends one of the 100
process-lifetime admitted Loads (raised from 14 after a device session exhausted 14
mid-browsing and every later title blocked `BudgetSpent`; §7); 0 would spend one on every
browsed-past hero and exhaust the budget for the run. A 1 s trial was reverted: the device log showed `preview: start`
while the prefetch's decipher was still in flight, so the shorter gate only moved the wait
into `dwell_ms` and spent the Loads sooner. A later fix parks the demux on teardown instead of
joining it on the key frame (`play-feed/src/preview_teardown.rs`, `ParkedDemux`); a reaper drains
one parked demux per frame so a late preview cannot stall the next key press.

A preview shares the engine but **not** the session services: no PlayQueue, no timeline reporter,
no scrobble, no watch-state write. `/decision` still creates Activity, which is a server write but
not a watch-state write. The route context is `plx_data::metadata::TRAILER_CONTEXT`, which also
omits `continuous`. Startup priming uses the `Preview` profile (one accepted AU, no fill
requirement, no ceiling). Per-item negative facts (`NoExtra`, `RefusedDirect`, 64 entries) and a
process-wide breaker stop a known-bad trailer from being retried on every dwell.

**UP promotes the running preview to full-trailer mode** without a route change: all page chrome
fades out and `screens/src/detail/trailer.rs` draws the player HUD's own scrim/title/playbar.
Keys: OK / PLAYPAUSE toggle playback (dedicated PLAY resumes, dedicated PAUSE pauses); UP toggles the transport; LEFT and
RIGHT hold-to-scrub (a tap hops a skip interval, a held key ramps); DOWN and BACK collapse to
background. The transport auto-hides on the HUD's `LINGER_MS` unless paused. LEFT/RIGHT go through
`player::preview::seek`'s **admitted reload** accounting, never `player::request_seek`: an
un-admitted reload would spend a 64 KiB Starfish slot outside the cycle budget and a failure
would arm the breaker for every later item. The ceiling is `CYCLE_BUDGET = 100` admitted Loads
(raised from the source-arithmetic 14 — 958 KiB headroom / 64 KiB slot — after device
evidence showed 14 exhausting mid-session with the leak premise still unmeasured; Fork
Nuvio). Sound
stays on; a preview has no mute control.

### One-shot full trailer (item menu)

`Action::PlayTrailer` (`screens/src/item_menu.rs`) is turned into a `PlayIntent::Item` with
`TRAILER_CONTEXT` in `app::input::apply_item_action`, which goes through
`app::content::clear_engine_for_play`, or holds it with `hold_feature` when the menu press lands
while the autoplay preview's Load still owns the engine.
That hold is deliberate: starting a second Load against an installed engine hits the
double-start guard and silently refuses.

**Held play supersedes the preview's in-flight resolve.** Without this, no `request_play` is
issued, `PLAY_GEN` does not advance, and the preview's late resolve is applied as a full play —
the observed `playing item: rk=<trailer>` followed by a 404 and fps 0 in the owner's event log
(lines 754–836 of `plxnative-events.log`). `hold_feature` now calls
`plx_media::route::cancel_play()` so the stale landing is dropped at the generation gate;
`route/decision_resolve_route_tests.rs` pins the regression.

## 7. Numbers worth knowing

| Constant | Value | Meaning |
|---|---|---|
| `MAX_TRAILERS` | 12 | shelf tiles per title |
| `TRAILER_KEY_BASE` / span | 5B / 10B | clip key space |
| `TRAILER_QUALITY_SCAN` | 2 | resolved candidates a scan may spend before falling back (publish-first: normally 1) |
| `TRAILER_PRESS_BUDGET` | 10 s | the one deadline spanning resolve scan + search + publish gate for a press (§4) |
| `MIN_PUBLISH_BUDGET` | 3 s | minimum window the publish gate keeps even if earlier legs spent the press budget |
| `DASH_PAIRS` | 4 | ranked DASH pairs per resolve before the per-codec guarantee |
| `BLOCK_TTL` | 6 h | age-gated id skipped |
| `SEARCH_TTL` / `SEARCH_ENTRIES` | 30 min / 32 | title-search answers reused, then re-asked |
| `TRAILER_SEARCH_TRIES` / `TRAILER_SEARCH_CANDIDATES` | 4 / 8 | searched ids one walk may resolve / ids a tile may be handed |
| `SEARCH_HITS` | 12 | ids the search answer returns, ranked and title-deduped |
| `SEARCH_EMPTY_TTL` | 60 s | an empty answer is reused briefly so presses do not re-pay the POST |
| positive / negative cache | 30 min / 60 s | 256 entries, single-flight |
| Resolve / search deadline / start gap | 4 s / 3 s / ≥300 ms | one POST (plus a probe on a stale token) inside the press budget, one resolve at a time; side branches never wait out a ready VISIONOS pair |
| `GATED_BAIL` | 2 | age-gated metadata refusals after which the autoplay scan stops and searches (§4) |
| Persisted substitutes | 30 days in the store | per-tile pinned copy + its search answer survive restarts (§3) |
| visitor token | cached until it fails | refreshed on `LOGIN_REQUIRED` or before the URL-refusal remint; no timed TTL (see §3) |
| tail-reach probe | last 64 KiB, 3 s | both tracks in parallel |
| `DASH_RANGE_CHUNK_BYTES` | 8 MiB | finite range size per trailer track fetch (googlevideo paces large open-ended responses to ~realtime; §5) |
| `TRAILER_PROBE_SLOW_MS` | 3000 ms | head-probe elapsed over which a DASH pair tiers below fast pairs in the publish walk (§4) |
| `TRAILER_FIRST_WAVE_PAIRS` | 2 | ranked DASH pairs opened in the publish walk's first wave; the first publishable verdict publishes and cancels the sibling (§4) |
| `TRAILER_URL_REFUSALS` / `TRAILER_SEARCH_URL_REFUSALS` | 1 / 2 | all-open-refused candidates (each after one same-id remint) before a metadata / search scan fails fast as a URL-refusal wave (§4) |
| `COMMIT_S` | 0.3 s | hero stillness that commits the fetch (landing held, no cycle spent) |
| `REVEAL_S` | 0.8 s | cold stillness that reveals (admits the held landing's Load) |
| `REVEAL_RETURN_S` | 0.5 s | reveal once the trailer is warm (pictured this visit, admitted ever this process, or extra present ≥ `PUBLISH_AGE_S`) |
| `PUBLISH_AGE_S` | 2.0 s | extra presence that alone makes a trailer warm (the publish window) |
| `CYCLE_BUDGET` | 100 | admitted Starfish Loads per process (raised from the 14 of the source math; §6) |

Useful event-log lines: `trailer: youtube ids from tmdb videos`, `trailer: innertube resolved`,
`trailer: youtube id is not anonymously playable`,
`trailer: search fallback found a playable trailer` (with the upload's title),
`trailer: pressed tile … playing the searched copy …`, `trailer: dash pair served to its end`,
`trailer: dash probe ok=…`, `trailer: muxed probe refusal`, `trailer: reminting … after
refused opens`, `trailer: remint published …`, `trailer: url-refusal wave on … candidate(s)
… — failing fast`, `sbengine:`/player lines for the preview's engine. The trailers
themselves never appear in the log as URLs.

## 8. Verification status

- Host coverage: `plx_pmsshim` pins shelf rows built without a resolve, the publish-first scan and
  autoplay Part, the age-block walk, a refused tile staying on the shelf, the title
  search fallback (a playable searched id publishing at index 0, a refused pressed tile playing
  the searched copy on its own key while a playable tile keeps its own, the answer being cached,
  and a healthy title never searching at all), DASH/muxed probe fallbacks, the ranked-pair walk
  (a refused AV1 pair demoting to VP9, every pair refused demoting to muxed), alternate
  parsing, direct BaseURLs, cache TTLs, single-flight and the ranking rules. `plx_media` pins the held-play supersede. These are
  deterministic fakes — the suite contacts no network, and the innertube resolver's payload,
  ranking and search functions are unit-tested from JSON fixtures. `live_innertube_smoke` is
  `#[ignore]`d: run it by hand against the real endpoint after a payload or ranking change
  (`cargo test -p plx_pmsshim --lib live_innertube_smoke -- --ignored --nocapture`); run
  2026-12-15 against the IOS_PRODUCER branch change — resolved 1080p.
- Also pinned from the stable 0.1.6 event log: the first-wave early publish
  and sibling cancellation (`fast_top_pair_publishes_without_probing_beyond_the_first_wave`,
  and `a_slow_av1_pair_walks_to_the_vp9_alternate`'s sub-2 s publish against a 3.1 s slow
  sibling), the same-id remint recovering a refused first mint
  (`refused_first_mint_recovers_on_the_single_remint`), the metadata URL-wave fail-fast
  (`url_refusal_wave_fails_fast_without_walking_metadata_or_search`), and the remembered
  substitute kept across a refused wave (`a_refused_wave_keeps_the_remembered_substitute`).
  The log itself: 52 healthy head probes median 2.13 s (13 ≥ 3 s), 29 of 41 fresh resolves
  all-403 on every rendition across `rk=10213`, `rk=10295`, `rk=10258`, the same ids
  serving on later fresh mints; the log cannot pin the edge-side cause of the wave
  (co-occurring `net: curl rc=28 … timed out`), which is why the fix bounds and recovers
  rather than asserting one.
- Also pinned (2026-12-15): the gated bail (`gated_bail_skips_the_remaining_metadata_candidates`),
  the fallback's 1080p stop (`search_fallback_stops_at_the_first_1080p_copy`) and its
  publish-failure demotion to the next searched copy
  (`search_fallback_demotes_when_the_first_searched_copy_wont_publish`, from the rk=11581
  device log above), IOS_PRODUCER's
  place in `finish` preference (`finish_prefers_producer_over_ios_when_visionos_refuses`), and
  the store round-trips for blocked ids, search answers and substitutes across instances.
  A host client matrix the same day verified: VISIONOS unchanged and tails served to the end;
  IOS_PRODUCER plain URLs with tails served; newest IOS/Android versions SABR-only (no URL);
  ANDROID `formats` empty at both our version and the newest; IOS_PRODUCER `LOGIN_REQUIRED`
  on three gated ids. Fallback latency on the set remains unmeasured: the shim now logs
  `search_ms`, `press_ms`, `fallback_ms` and `walk_ms`, so the next device run can measure
  each stage (host has only the unit/live legs).
- **Device log (2026-12-15, The Irishman rk=1000398978, tiles 0–2).** Tile 0 played after a
  long demotion walk (399 slow 4450 ms → 248 tail timeout → audio throttled → 137 slow
  4164 ms → next candidate AV1 1541 ms served). Tile 1 played a searched copy (aaQ6, 654 ms)
  after its own copy failed every pair. Tile 2 was still walking 65 s after the press when
  the viewer backed out: its own AV1 pair probed decodable with tail served but was
  slow-demoted at 3470 ms, one VP9 probe burned **38.8 s** (the bounded probe's curl open
  ignored its deadline; the fallback re-opened) eating the 30 s walk budget before the
  h264 alternates were tried, and three searched copies then answered 403 on every open.
  That log drove the press-budget rework in §4 (parallel pair evaluation, tiers, probe-open
  deadline, publish-first) — pinned by the renamed publish-first tests, the tier tests
  (`a_slow_av1_pair_walks_to_the_vp9_alternate`, `reach_refused_pair_publishes_when_muxed_also_refuses`,
  `a_throttled_dash_pair_publishes_the_muxed_row_only`) and `probe_open_failure_total_evicts_and_retry_remints`.
- The search fallback's network legs were measured on the host against the real YouTube
  endpoint through the then-current Node child (2026-12-14): an age-gated red-band id is refused to every anonymous
  client (VISIONOS, IOS, ANDROID_VR, MWEB, `web_embedded` — the last two via yt-dlp 2026.12.12,
  which reports the bypass as "only the lowest tiers, only when embeddable"), while the title
  search answers and its first hit resolves to a DASH pair.
- **Device-verified (2026-12-14, debug build on the TV).** Goodfellas' second and third trailer
  tiles are both refused to anonymous playback; pressing either logged
  `pressed tile N rk=… — its own copy was refused — searching for a playable copy (N unclaimed
  id(s))` and then `playing the searched
  copy …`, and the shim served that tile's Part as an MPD (`/library/parts/…998/file.mpd`).
  A title whose only metadata trailer was refused got a searched copy through the autoplay path
  (`search fallback found a playable trailer`). **The fallback's latency on the set was not
  measured then**; the timing fields now in the log are what a follow-up device run needs.
- A synthetic (`tmdb:`-keyed) title used to get no query at all — its meta row is absent locally —
  so a title whose every trailer is gated failed silently (Saw 2 on the set: two refusals, no
  search). The query is now built lazily, so the one meta fetch a synthetic key needs is paid only
  when the fallback actually runs, never on a detail open (`a_synthetic_key_still_gets_a_search_query`).
- The per-tile distinctness and the wider quality scan came from the owner's Irreversible run
  (both tiles played one 4K re-upload) and were verified on `nuviolive` afterwards: autoplay
  published `ZoDtJjqkfxU` (1080p) and the pressed tile a different copy, both Parts 200.
- The bounded head probe, its elapsed-caching verdicts, the slow-pair rate demotion and the
  transport's chunk abandonment are pinned on the host (`plx_nuvio_probe` sufficiency,
  `plx_pmsshim` head-cache and slow-walk tests, `plx_net` finite-rollover and
  crawl-abandon tests against a local server). The 2026-12-10 device run that followed
  measured chunk abandons firing on crawling chunks with no rebuffer holds across
  17 admissions; the Shawshank log that motivated them is the baseline.
- Device evidence from the owner's log established the failure sequence behind the held-play
  fix; the owner confirmed the deployed 0.10.0 stable build works after that fix (2026-11-25).
- **Owner-confirmed (2026-11-26):** a filmed device run of an actual trailer reaching its end at
  each rendition, and a measurement of the two-candidate quality scan's latency on the set, are
  verified. No command or log was attached to this document. VISIONOS "serves to the end" remains a
  measured 2026-11-06 host fact recorded in the innertube resolver's module docs, not a firmware matrix.
