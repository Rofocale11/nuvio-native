# Nuvio Native playback: third-party stream URLs through the PMS shim

How a Stremio stream (debrid CDN link, AIOStreams proxy, Torrentio RD link, a LAN Stremio
streaming server) reaches LG's decoder through PlxNative's unchanged direct-play path, and what
the shim (`plx_pmsshim`) must do for that to work. Read with `ARCHITECTURE.md`.

## The path

`Part.key` (`/library/parts/<id>/<n>/file.mkv` on `http://127.0.0.1:<port>`) → shim answers
**302 `Location: <stream url>`** → the player follows it:

- plaintext hop chain in `plx_net::stream::redirect::open_following`; the first https hop is
  handed to `curlio` (libcurl), which follows any further hops itself (max 5 redirects followed
  after the first request, never https → http);
- **credentials never cross origin**: the `X-Plex-Token` query pair and the credential header
  block ride a hop only when scheme+host+port equal the shim's; a third-party host gets exactly
  what its `Location` spells (`stream_redirect.rs` module doc; curlio `next_hop`);
- a seek reopens with `Range: bytes=N-`. Measured on the host (probe over a loopback 302 to an
  https CDN): the curl source re-asks the shim's Part URL on each reopen, so the shim's 302 is
  re-issued per seek — cheap, and correct for short-lived per-request debrid links (the shim may
  re-resolve an expired link there). A server that ignores `Range` (200 instead of 206)
  fails the seek rather than silently restarting at byte 0;
- `Origin` 127.0.0.1/::1 may carry the token in plaintext even in a store build
  (`plex::origin::is_loopback`, this branch). Without it a RELEASE build refuses every shim request.

## TLS (this branch)

Debrid/addon hosts are verified against the TV's own store first. If that fails for a missing
issuer (a 2020 CX firmware lacks newer roots), the request is retried once against
`pkg/public-roots.pem` (Mozilla's list, curl.se extract) — chain, dates and name still verified.
`*.plex.direct` keeps `le-roots.pem`; IP literals and `localhost` never use a bundle. This is the
shared `net::keypin` ladder, so the **control plane (addon JSON via `plx_net::net::request`) gets
the same fallback**.

## Real metadata: `plx_nuvio_probe::probe_url`

The route, the Load payload (`"video":"H265"`, `"audio":"AC3 PLUS"`), the audio-track pick and
the Dolby Vision presentation are all derived from PMS metadata **before** the stream opens
(`player::route_start::start_bufferfeed_inner`, via `feed_open`'s capture, reads
`route::stream_vcodec/stream_acodec`). A label-guessed
codec that is wrong makes the Load declare the wrong decoder and stall. So:

```rust
let p = plx_nuvio_probe::probe_url(&stream_url, Duration::from_secs(45))?;
```

opens the URL with the bundled libavformat over a private curl transfer and returns container,
duration, size, the video track (codec, WxH, fps, bit depth, profile, `color_trc/primaries/space`,
`dovi {profile, level, bl_compat, rpu, el, bl}`), and every audio/subtitle track in **file order**
(codec, profile, channels, language, title, default, forced). Callable from any thread after
`plx_media_codecs::ffi::boot()` — it is the same single ABI table the demuxer uses, not a second
one. The shim runs it when the player asks `/video/:/transcode/universal/decision`
for an item (a detail read also pre-probes the leading stream in the background), and emits the PMS
fields from it. `ProbeCache` keys by scheme+host+path with the query stripped (except
`*.googlevideo.com`, which keeps `id`+`itag`) — torrents by content and file index. The 30-min
TTL applies only to URL-keyed entries; content-keyed verdicts never expire, so a re-signed CDN
URL for the same file reuses the verdict. Content
verdicts survive a relaunch; a plain-URL failure is cached for that window, while a content-keyed
failure and a googlevideo failure are never cached so a slow swarm or a throttled trailer edge can
recover. A detail page never pulls a torrent: its read only warms (dials) the remembered
swarm — no stream, no priorities, no payload — and the leading-stream pre-probe above also
skips torrent markers, so browsing cannot keep a torrent downloading under Home/detail or
through the next title's Preparing. The demuxer probes every play, at Play, where the bytes
belong. Line anchors below are snapshots —
prefer the symbol when one drifts:

| PMS field | from |
|---|---|
| `Media.container` | `p.container()` (`mkv`/`mp4`/`mpegts`) |
| `Media.videoCodec`, `width`, `height`, `videoFrameRate` | `p.video` |
| `Stream(type 1).codec/bitDepth/colorTrc/colorPrimaries/colorSpace/frameRate` | `p.video` (`colorTrc`: 16 → `smpte2084`, 18 → `arib-std-b67`; primaries/space 9 → `bt2020`/`bt2020nc`) |
| `Stream(type 1).DOVIPresent/DOVIProfile/DOVILevel/DOVIBLCompatID/DOVIRPUPresent/DOVIELPresent/DOVIBLPresent` | `p.video.dovi` (send all, together) |
| `Stream(type 2)` per audio track, in order: `codec`, `channels`, `languageCode`, `title`, `default`/`selected` | `p.audio` (`profile` 60 → `DTS-HD MA`, 30 on eac3/truehd → Atmos `title`/`displayTitle`) |
| `Stream(type 3)` per embedded sub, in order: `codec`, `languageCode`, `title`, `forced`, `default` | `p.subtitles` |
| `Part.size`, `Part.duration`, `Media.duration` | `p.size`, `p.duration_ms` |
| `Chapter[]` and `Marker[]` (intro / recap / credits) | `p.chapters` (all chapters read during the same probe) and markers in precedence order: a named chapter, then IntroDB (intro, recap and outro by IMDb id + aired-order S/E; the recap is its own `recap` marker with a "Skip Recap" pill, offered alongside the intro), then SkipDB `outro`, then the 10-second synthesized tail |

Crowd markers are warmed in the background BEFORE play, off the paint path: a movie detail
open, the one hero-episode read a show detail page makes (on-deck, else the first episode —
the episode its hero Play acts on), and an episode click opening the source picker each start
a detached, single-flight IntroDB+SkipDB fetch, claimed synchronously so repeat polls and
re-opens spawn nothing. Reply bodies are stored RAW and parsed at play under the probed
file's real duration (acceptance is duration-relative, and a warm only knows a guessed one);
a definitive 404 from a warm is remembered for the session without settling a miss. The play
read is cache-only for markers (and for the subtitle grace: it returns as soon as a playable
stream exists): anything still warming does not hold the open — the player's background
`/nuvio/streams` poll appends late sidecars and markers to the playing item (auto-selecting
the shim's picked sidecar once, while no subtitle choice stands — as a forced-only commit in
a ForcedOnly session, never as a Track pick, and never over a standing Off (a pre-play pick,
remembered Off/Forced only, retry selection or viewer pick; the Off the ladder falls into
because no sidecar existed yet is not a choice and is replaced when the addon answers)), and a play with no prior
warm (Continue Watching on a cold process) kicks the same background warm instead of
fetching inline. The Cast role fill on the play read is likewise cache-only.
Listing and shelf reads warm nothing and series rows never warm; an episode other than the
hero warms at its own picker poll. (A first `tmdb:`-identified title may pay one cached
external-ids lookup on the detail/poll thread to resolve its IMDb key.) Slot stream/subtitle
fetches likewise run ungated by the catalog permits (catalog fills and Live TV keep them):
warm sites are bounded to one title at a detail open and one episode at a click, with
concurrent titles bounded by how fast the viewer navigates.

Until the probe answers, label guesses are acceptable for the **detail page** only; a play must
not start on guessed fields. The Nuvio route fetches this decision BEFORE queueing or
planning playback, replaces the detail item with the probed item, and uses Original
quality because the shim has no transcoder. Discovery has a 60 s budget, probing 45 s,
and the control-plane decision request has a 120 s deadline for a Plex server — for a Nuvio
shim decision it is **30 s, deadline-only** (no silence watchdog), as below. A probe failure
(`Err`) means "not playable here" (unsupported
container — the bundled FFmpeg demuxes only Matroska/WebM, MP4/MOV, MPEG-TS and raw H.264/HEVC —
or unreachable); say so instead of starting the player. An **HLS manifest** is the exception the
bundled FFmpeg does not cover: the probe recognizes `#EXTM3U` with the private curl transport,
picks the highest-bandwidth variant and probes its first media segment (`nuvio-probe/src/hls.rs`),
and publishes that codec/track record like any other file. The route then direct-plays the
playlist (`part_is_streamable` accepts a `.m3u8` Part) and the Feed's segmented-HLS demux reads
the CDN's segments, its children resolving onto the variant's own origin. MPEG-TS HLS is read
with H.264 or HEVC video and AAC, AC-3 or E-AC-3 audio; CMAF/fMP4 HLS is read too: the probe
resolves `#EXT-X-MAP` and prepends the init segment before parsing, the demux caches init bytes
per origin+path and prepends them to each `.m4s`/`.mp4` media segment (byte-range maps and
segments are refused). A direct addon playlist with `#EXT-X-KEY` is refused — the player reads
the CDN's playlist itself — while Live TV's shim proxy decrypts AES-128-CBC and clear-key
SAMPLE-AES MPEG-TS segments before serving them (see the Live TV paragraph in `MERGE-AUDIT.md`);
SAMPLE-AES over fMP4 and HEVC SAMPLE-AES are refused by name.

The probe also **pre-warms** slow sources: a cold torrent takes far longer than the player's 15 s
plaintext header timeout (`stream.rs MEDIA_RECV_TIMEOUT_MS`) and curl's 30 s low-speed floor. The
C++ engine's `warm` opens the torrent to restore its kept swarm state without preparing a stream,
and `resolve_stream` waits for metadata plus a bounded prebuffer before handing back the URL;
probing at decision time (generous deadline) means the player's own open hits a warmed torrent.

Fork Nuvio: the Nuvio `/decision` is sent with a **30-second deadline and no silence watchdog**.
The shim may be waiting on the torrent engine to find peers and hand back a URL, during which it
sends no bytes; the ordinary deadline policy layered a 15-second inactivity timer on top of the
absolute deadline and threw a playback error before a cold source could answer. The deadline-only
transport removes that inactivity timer, so a cold engine has the full 30 s to answer. All other
deadline-bearing requests keep the watchdog. The engine's own resolve cap is also 30 s, so a
resolve that uses its whole budget and the player's wait end together.

### Startup prime

The first Play follows the upstream gate: `native_executor::try_prime` releases on the accepted
depth the engine already demanded — 700 ms of video and 300 ms of audio from the sink
(`PRIME_NS` / `PRIME_AUDIO_NS`), or `PRIME_VIDEO_MAX_NS` (2.5 s) of accepted video when the
demuxer proved the file audioless. Segmented HLS keeps its own runway certificate, and a seek
reload keeps the same floors so a scrub does not stall behind a film's buffer. A landed seek
restarts the prime.

The `primed: v=<n>ms a=<n>ms runway=<n>ms -> Play` event-log line records what released the gate.

For a torrent swarm the URL reaches the player as soon as metadata is in: there is no prebuffer wait
(see `TORRENT-ENGINE.md`), and the demuxer seeks from the header + container index while seedpipe's
reads block per piece until pieces verify.

A mid-play stall on a progressive stream is a separate, older mechanism: the clock-debt/dead-link
watch pauses the sink and holds until it has a certificate. The certificates are upstream's — a
queue at its byte cap (`reason=full`) or the end of the stream (`reason=eof`) — so a link slower
than the file holds once, until a cap or EOF, and the same hold stands while the link keeps
delivering.

### Audio

Initial selection is decided in the fork-owned shim when it publishes the probe's tracks
(`shim_probe::apply_with`). **Original is the default for every viewer**, not an opt-in:

- With no named language — whether the viewer explicitly chose Original (`autoSelectAudio=true`
  with an empty `defaultAudioLanguage`) or never touched Settings > Audio > Language at all — the
  shim selects the container's `default` decodable track, which is the original-language one in a
  multi-audio release. An English dub is no longer stamped `selected` just for being English.
- A named language selects a decodable track whose probed language folds to that code (`es` against
  a probe's `spa`), falling back to the container default when no such track is offered.

An explicit track choice in the player still outranks both. Because Original is an empty
string on the wire, the route still logs
`route: account audio language — automatic audio selection not reported (language not set)`;
that line is expected and no longer implies an English pick.


<!-- Fork Nuvio: this section previously said DTS/TrueHD conversion was NOT implemented.
     The upstream merge brought the bundled `dca`/`truehd`/`opus` decoders and the app's PCM
     Load path; this fork now uses them in Auto, so keep this paragraph on the merge checklist. -->
`devcaps` still admits DTS only when the TV's codec table lists it (a 2020 CX does not), and TrueHD
is never natively direct-play — **but in Auto the app now converts DTS, TrueHD and Opus itself**
when the TV has no native path for the track. `src/app/nuvio.rs` marks such tracks `decodable` in
the probe (so the shim's `refusal()` no longer refuses them) and includes them in the shim's
audio-codec list (so stream ranking does not mark them bad). The route then direct-plays the
stream, `route::stream_pcm` declares a stereo 48 kHz S16 PCM Load, and `ff_pcm::PcmDecoder`
downmixes by the frame's channel layout and feeds raw PCM to libpf. A 5.1/7.1 source is mixed
down to stereo; the track menu labels it "played in stereo". A TV that can decode a codec
natively keeps using its own decoder, because the app arm only fires when there is no native
path. A stream that is unprobed, has undecodable video, or has no playable audio at all is still
refused by the shim as before.

Three refinements on top of that path:

- **The initial pick prefers a native sibling.** The probe now also records whether the set
  decodes a track itself (`native`, from the same supports-plus-rate-fit test the route
  applies), and `apply_with` prefers a native track over an app-converted one at the same
  language (container default first, then any native, then the old decodable tiers) — but
  only when the native track is at least as wide as the converted default it would displace,
  so a stereo sibling never outranks a surround default. A file whose default DTS would be
  downmixed but which carries an AC-3 5.1 sibling therefore plays the sibling's own surround.
  An explicit player pick still outranks this.
- **Settings > Playback > Audio Conversion (below Dolby Vision): PCM Stereo | AC-3 5.1.** The
  fork always plays Auto/Standard (the Direct Play and Playback engine rows are hidden), so
  this pick is the fork's substitute for upstream's server conversion. With AC-3 5.1 chosen, a
  surround (>2 ch) DTS/TrueHD/Opus track at 48 kHz that the app would decode anyway takes the
  encode lane instead: `route::stream_ac3_encode` suppresses the PCM declaration, the Load
  declares AC-3, and `ff_pcm` decodes the core, remaps by layout to an AC-3 layout (7.1 folds
  to 5.1; a DTS-HD 7.1 arrives as its 5.1 core), and encodes with the bundled native `ac3`
  encoder (1536-sample blocks; the encoder's
  own initial padding is already compensated in packet pts). The track menu does not label it
  "played in stereo". Everything else keeps the PCM lane exactly: stereo tracks, non-48 kHz
  tracks, the pick off (the default), and any track the set decodes natively. The route gate
  and layout mapping are host-tested; the DTS→AC-3→decode roundtrip runs under
  `make check-ffmpeg` (macOS staging) and has not run yet. **Owner-tested on the 7500PSC
  (2026-12-12):** a TrueHD track took the lane (event log: `ff: truehd -> AC-3 encode on`,
  `ff: ac3 encoder open (delay 256 samples)`) and played through — the owner reports it works.
  The DTS-HD MA core-shape path and frame-accurate lip-sync are unmeasured; no sync claim is
  made beyond that playback.

- **Settings > Playback > Receiver passthrough (below Audio Conversion): Off | DTS 5.1 core | High-bitrate eARC.**
  This is the fork's port of upstream commits `5a87a85c7` (#1619), `c0794cecd` (#1780),
  `7a1e463dc` (#1785) and `87d4be774` (#1788), kept as its own row so `Audio Conversion` still
  decides what happens when passthrough cannot engage. **Off** is the default, so a user with no
  receiver keeps the existing path. The row is offer-gated: upstream's `ReceiverOffer` offers
  DTS 5.1 core on webOS 5/6 `liblxa` ARM (ARC/eARC or optical via `getSoundOutput`), and
  adds High-bitrate eARC on webOS 6 with the rooted external `earc_route` lease; unsupported
  platforms hide the row and an HBR selection downgrades to DTS 5.1 core. WebOS 10 /
  `lgaudiosink` sets have no offer, so the row does not appear there. The fork labels the row
  "Receiver passthrough" and rewrites the explanation (all fourteen languages in
  `nuvio-locales/brand.json`) to drop upstream's "Requires Direct Play Auto and Standard"
  wording, because this fork hides those two rows. Playback always watches the active output
  during a receiver play; if it leaves a suitable receiver or packing is refused, playback
  steps down or reopens on the normal audio path. Host-tested across the route, receiver
  machine, packer, KADP seam and UI; no device run on the fork's webOS 10 set is claimed.

**Verified on the 7500PSC (owner, 2026-11-25):** DTS, TrueHD and Opus tracks each played through
that in-app stereo PCM path. This set has no native path for those tracks, so this is an
observation on this set — not a rule that overrides a TV's native decoder.

### Dolby Vision on the CX

With the probe's `dovi` record in the PMS fields, `Dovi::presentation` behaves as on a Plex server:
P8.x and P5 single-layer **declare** (when configd confirms DV) and direct play; **P7 (UHD BluRay
remux, `el=true`) converts to single-layer P8.1 and declares** when the base layer is
cross-compatible (`bl_compat != 0`, as a UHD remux's 6 is) — the buffer feed carries one
elementary stream; only an unconvertible P7 (e.g. `bl_compat == 0`) is refused ("dual-layer").
**Decision (lead/playback): the player keeps upstream's rule; the shim does this:** to play a P7
remux as HDR10 instead, the shim must **omit `DOVIELPresent`/all DOVI keys for a
P7 stream whose `bl_compat` is 6 or 1 (HDR10 base)** — the route then direct-plays it as plain
HEVC; the decoder ignores the EL NAL units (layer id > 0) and shows the HDR10 base layer. This was unverified on
the CX; the owner confirmed the fallback on the 7500PSC on 2026-11-25.

### Subtitles

- Embedded (SRT/ASS/PGS/VOBSUB/mov_text/WebVTT in the container): drawn by the app from the
  demuxer; they only need correct `Stream(type 3)` rows in file order (the probe gives them).
- External (addon subtitles, OpenSubtitles): give each a `Stream(type 3)` row with
  `key: /library/streams/<digits>.srt` (digits only, ≤20, ext alnum ≤10 — `sidecar_key_allowed`)
  and `codec: srt` (or `ass`). The app GETs, in order, `<key>?encoding=utf-8&format=srt`,
  `<key>?encoding=utf-8`, `<key>`, over the control plane, which does **not** follow redirects —
  the shim must fetch the addon URL itself and answer **200 with UTF-8 text** (gunzip, transcode
  cp1252/etc. to UTF-8). SRT and WebVTT both parse; ASS goes to libass.
- Sidecar auto-sync (`media/src/player/subsync.rs`, fork-owned): when the container's demuxer
  observes embedded **text** subtitle cues, those timespans are the reference for aligning the
  selected sidecar in a bounded recent window. Nothing extra is read or fetched; a file with no
  embedded text track (or no embedded cues observed yet, including image-only PGS/VOBSUB
  references) draws the sidecar unchanged. It first tries one constant shift with `alass-core`'s
  `align_nosplit`; if that fails and the sidecar drifts (the usual wrong-frame-rate file), it
  fits a bounded linear playback-rate correction (rate candidates vote by matched reference
  starts, then least-squares refinement, bounded to ±10% or 100,000 ppm). A correction is applied
  once and only with at least eight matching cues spanning 20 s, at least 80% of the reference
  sample matched (a short window can produce a coincidental offset), cue starts within 500 ms and
  cue overlap at least 60%, and `|delta| ≤ 60 s`. It is written into the player's subtitle timing
  (`player::subtitle_offset_ms` plus the `rate_ppm`/`anchor_ms` drift pair), which the renderer
  applies to every sidecar cue; the Timing menu shows the automatic value and the viewer's own
  adjustment composes on top while preserving any active drift. The automatic alignment is
  queued from the worker, drained on the app's frame loop while on Player, and persisted with
  the item in `SubtitleOffsetEntry` (`rate_ppm`/`anchor_ms` are omitted when zero), so a later
  resume restores the aligned timing (and a retry carries the complete snapshot). A nonzero
  manual offset or rate suppresses auto-sync; choosing Original (offset 0) clears the drift, and
  auto-sync is cleared on sidecar change, deselect, or new item (the collected reference cues
  stay for the next pick, so picking another sidecar re-aligns at once when enough cues exist).

## What the shim must answer during playback

All on the shim origin with the token; JSON shapes per `tests/mock_pms.py`.

1. `GET /library/metadata/<rk>` — item with `Media[]` (one per stream) / `Part[]` / `Stream[]`.
2. `GET /video/:/transcode/universal/decision?path=/library/metadata/<rk>&mediaIndex=0&partIndex=0&hasMDE=1&directPlay=1&…&audioStreamID=&subtitleStreamID=` —
   answer `MediaContainer{generalDecisionCode:1000, Metadata:[{…, Media:[{…, Part:[{decision:"directplay", …, Stream:[…]}]}]}]}`
   for a stream whose probed video and chosen audio are decodable. For one that would need
   conversion (no decodable audio track, an undecodable video codec, a failed probe) answer
   `generalDecisionCode: 2000` with `transcodeDecisionText: "<why>"` — `route::plan::refusal`
   stops the playback before a byte moves and shows that sentence. Never answer `transcode`: the
   app would then request `start.mkv` from a server that has no transcoder.
3. `GET <Part.key>` (with `X-Plex-Session-Identifier`/`session` query) — **302** to the stream URL,
   or 502 if it cannot be resolved (`shim_pms.rs:7918-7969`). If `behaviorHints.proxyHeaders` is
   present, the shim streams bytes instead, preserving `Range` and applying declared proxy headers
   (`PMSSHIM.md` §9).
4. `PUT /library/parts/<id>?allParts=1&subtitleStreamID=&audioStreamID=` — 200 `ok_empty()` **and a
   committed pick** (`shim_pms.rs:7155`, `:7881-7897`): the Part id is `ratingKey*1000 + arrival
   index`, so the route sets that slot's selected stream, exactly as `/nuvio/select` does
   (`:7447-7469`). A successful decision probe also remembers the played source
   (`shim_source_memory.rs`): an episode pick carries across the series when that source is still
   offered, and an explicit picker choice wins.
5. `GET /:/timeline?ratingKey=&key=&state=playing|paused|stopped&time=&duration=&…` (~10 s) — 200,
   store resume offset / watched (≥90%).
6. `GET /:/scrobble?key=<rk>&identifier=com.plexapp.plugins.library`, `/:/unscrobble` — 200.
7. `POST /playQueues?type=video&uri=…&continuous=1` and `GET /playQueues/<id>` — for Up Next
   (series: return the following episodes).
8. `GET /library/streams/<id>[.ext]` — sidecar subtitle bytes (above).
9. `GET /library/metadata/<rk>/subtitles?language=` (subtitle SEARCH, optional) — `Stream[]` of
   candidates; may return empty.
10. `GET /identity` — `{MediaContainer:{machineIdentifier}}`.
Never reached for direct play: `/video/:/transcode/universal/start.mkv`, `/transcode/sessions/*`,
`/video/:/transcode/universal/stop`. `start.*` specifically answers **404**
`"no transcoder: streams play direct"` (`shim_pms.rs:7403-7408`); the generic `/video/*` arm answers
200 (`:7409`).

## Verified on the host (2026-10-10, `cargo test -p plx_media --lib live_probe`, host FFmpeg 9.0)

| URL | result |
|---|---|
| jellyfin `4K DV P8.1.mp4` (https) | mp4, hevc 3840x2160 60 fps, 10-bit, trc 16 / pri 9 / spc 9, dovi P8 L9 bl_compat 1, el false |
| jellyfin `1080p DV P5.mp4` (https) | mp4, hevc 1920x1080, trc/pri/spc 2/2/2, dovi P5 bl_compat 0 → 10-bit inferred |
| github.com `test5.mkv` (302 → raw.githubusercontent) | mkv, h264 1024x576 24 fps, 2× aac (default; eng "Commentary"), 8× subrip with languages |
| `http://127.0.0.1:<port>/library/parts/7/1/file.mp4?X-Plex-Token=…` → 302 → jellyfin P8.1 | probed through the hop; the token only ever reached the loopback server |

## Verified on the CX (2026-10-10, debug install)

An AIOStreams 86.4 GB source probed as HEVC 3840×2160, 23.976 fps, DV P8, two audio
tracks and eight embedded subtitles. The native Load declared H265/AC3 with DV P8,
and Starfish reported `hdrType: DolbyVision`. Displayed frames and position advanced.
Pause held the position and resume advanced it. Seeks reopened the CDN range and
returned success. An audio switch loaded AC3 PLUS (EAC3).

The Streams overlay selected a second 4K DV source (HEVC 3832×1600, 23.976 fps,
four audio tracks, three embedded subtitle tracks). That source played and sought.
Selecting an embedded text subtitle returned HTTP 200, followed by nonempty timed
subtitle cues. Native UI screenshots do not include the video plane and are suppressed
while it is bound, so they cannot prove visible subtitle compositing.

The user also confirmed stable Home, 4K Dolby Vision playback, seeking, pause/resume
and visible English subtitles with the physical remote. P7 HDR10 fallback was still
unverified at that snapshot. Fresh follow-up release QR approval reached the local server and
loaded account addons. English audio default behavior was host-tested then; the owner confirmed
both it and the P7 fallback on the 7500PSC on 2026-11-25 (see Current tree below).
See `VALIDATION.md` for the stable install's final checks.

## Current tree

The contracts above still describe the shipped path. The current upstream merge point and its gate
results are recorded in `MERGE-AUDIT.md`; earlier gate counts are dated snapshots in
`VALIDATION.md` and `HANDOFF.md`. The current stable release is v0.1.7. The locally built stable
package carrying these changes was deployed with `make FLAVOR=stable RELEASE=1 deploy`
— `verify-deploy: 47 files match` — and the owner confirmed it works. The three `transcoder.rs`
lossy-gate failures mentioned in older validation notes were fixed by an earlier `make check`
alignment pass. Re-run the gates before treating any older count as current.

Owner device verification (2026-11-25, 7500PSC): the P7 HDR10 fallback, the dedicated
`plx_nuvio_probe` sim-probe comparison, the English audio default on a newly started stream,
visible subtitles, DTS/TrueHD/Opus in-app stereo PCM decode, the Catalogs selector, explicit
addon failures, warm catalog/subtitle caches across relaunch, and the remaining playback and
persistence items listed in `VALIDATION.md` are all confirmed. The cold detail open now meets
≤800 ms. **Still not verified:** replay fixtures — they need `tools/plxnative-rec rerecord` on
a macOS simulator before `make check-replay` is trusted.
