#!/usr/bin/env node
'use strict';
/*
 * Trailer decipher child (REAL).
 *
 * System Node (/usr/bin/node, floor v16.20.2 on the dev set) runs this as a
 * long-lived child, like the P2P server.js pattern: no bundled runtime, no
 * embedded JS engine in the app. Rust primes it at boot (spawn + visitor
 * token on a background thread, so no trailer click pays either) and
 * keeps it for the process (10 s warm / 20 s cold per-request budget,
 * kill + respawn on expiry; single-flight + cache stay in plx_pmsshim),
 * speaking
 * one JSON line per request/response. stderr is for logs only; stdout
 * carries answers only. Without PLX_TRAILER_PERSISTENT it keeps the old
 * one-shot behaviour (argv/stdin id → one JSON line → exit), which host
 * runs and debugging still use. The prime request is persistent-mode
 * only; one-shot mode has no boot to prime for.
 *
 * Interface:
 *   input : youtubeId as argv[2], or JSON on stdin {"youtubeId":"..."} /
 *           {"videoId":"..."} / {"id":"..."}; persistent mode additionally
 *           takes {"prime":true} and {"search":"<title query>"}
 *   output: {"ok":true,"kind":"muxed","url":"https://…","itag":18,"height":360}
 *            — best MUXED mp4/H264/AAC (the only progressive YouTube still
 *            ships above 144p), or
 *           {"ok":true,"kind":"dash","video":{…},"audio":{…},"durationSec":N}
 *            — HD adaptive pairs (video-only + audio-only) the shim turns
 *            into a static MPEG-DASH manifest. When a ≥720p pair exists it
 *            wins over the 360p muxed file; pairs are ranked by height,
 *            then HDR over SDR, then the codec preference order from
 *            PLX_TRAILER_CODECS (so 2160p HDR AV1 > 2160p SDR AV1 >
 *            2160p SDR VP9 > 1440p … on an AV1 set), limited to
 *            that list + AAC. The best pair is `video`/`audio`; the next
 *            ranked pairs ride along as `alternates` for the shim to walk
 *            when the top pair fails its probe/tail gate, or
 *           {"ok":true,"ids":["…"],"videos":[{"id":"…","title":"…"}]} — the
 *            title search's ids in ranked order (trailers first, music videos
 *            and scene clips last, deduped by title) plus each upload's title,
 *            which names the substituted row (the age-gate fallback; the shim
 *            resolves each id itself), or
 *           {"ok":false,"error":"<short reason>"} — fail soft, never throw.
 *
 * How it resolves (VISIONOS-first, no third-party proxy):
 *   1. POST `youtubei/v1/player` with the **VISIONOS** client. A POST with
 *      no visitor identity answers `LOGIN_REQUIRED` in a few hundred bytes
 *      but its `responseContext` carries a fresh `visitorData`; retrying
 *      with that token (header + client field) returns the full adaptive
 *      list. That token is cached only for VISITOR_TTL_MS (see its
 *      declaration below — a session-lived token degrades to prefix-only
 *      grants without ever answering `LOGIN_REQUIRED`) and refreshed at
 *      once when a POST answers `LOGIN_REQUIRED` again (the homepage
 *      fetch below survives only as the fallback if a response ever stops
 *      carrying one). The POSTs go through the system curl, not Node https
 *      (see httpsPostJson): TV Node 16 mints get prefix-only grants, curl
 *      mints serve to the end. Measured 2026-11-06: VISIONOS is the only client
 *      served a trailer's adaptive tracks to their END. Every other
 *      anonymous client (IOS, ANDROID 20/21, iPad, MWEB) is granted exactly
 *      the first 60.0 s of those tracks and answers `403` past it — which
 *      is why the DASH pair used to die mid-playback on most titles.
 *   2. Pick the DASH pair from `adaptiveFormats`, bounded by what the
 *      TELEVISION can decode: the shim passes the device's own codec table as
 *      `PLX_TRAILER_CODECS` (preference order — av1, then vp9, then h264,
 *      listing only rows the set's table has) and
 *      `PLX_TRAILER_MAXH` (its decoder row height). A set with no VP9/AV1 row
 *      therefore never receives a 2160p track it cannot decode, and one that
 *      has the row gets the best available up to 2160p. Plus the mp4/AAC
 *      audio track. The shim re-probes the winner and asks each track for its
 *      last 64 KiB before publishing the `Media`.
 *   3. Fall back to IOS adaptive, then to the ANDROID muxed file
 *      (`formats[]`, itag 18/360p), which is served in full even when the
 *      adaptive tracks are limited. No client is granted a cipher-only
 *      response that would need the WEB `signatureCipher` + `n` JS decipher,
 *      which is still not run here (brittle on Node 16 builtins alone).
 *
 * Builtins only (`https`, `child_process`), ES2020 syntax for Node 16, no global `fetch`, no
 * npm deps. Read-only fetch to `www.youtube.com`, stdout only. No disk write.
 */
var https = require('https');
var execFile = require('child_process').execFile;
var INNERTUBE_KEY = 'AIzaSyAO_FJ2SlqU8Q4STEHLGCilw_Y9_11qcW8';
// One ANDROID attempt: it only supplies the muxed 360p fallback row now.
var ANDROID_VERSIONS = ['20.10.38'];
// What this television decodes, set by the shim from `devcaps` (the device's
// own codec table). Defaults are the conservative pair a host run gets.
var TRAILER_CODECS = String(process.env.PLX_TRAILER_CODECS || 'h264').toLowerCase().split(',');
var TRAILER_MAXH = parseInt(process.env.PLX_TRAILER_MAXH || '1080', 10);
// Persistent mode (PLX_TRAILER_PERSISTENT=1, set by the shim's resolver):
// stay alive after one answer and serve line-delimited requests on stdin
// ({"id":n,"youtubeId":"..."} → one JSON line per request on stdout), so a
// resolve costs no Node spawn and the visitor token below survives
// between resolves (each curl POST is a fresh handshake). The shim
// primes this child at boot ({"prime":
// true} → handlePrime) and kills/respawns on timeout; see shim_trailer.rs.
var PERSISTENT = !!process.env.PLX_TRAILER_PERSISTENT;
// The visitor token, cached across requests in this process (see step 1
// above) — but only for VISITOR_TTL_MS. On the dev set (2026-12-13) a
// long-lived child's mints degraded to prefix-only grants without ever
// answering LOGIN_REQUIRED — every trailer failed its publish gate with
// 403 while teasers still played, and only a fresh child (app reboot, or
// a fresh one-shot/persistent process from a shell) served full tracks
// again. Token age is the best-supported cause (this file's own warning
// below: a stale id degrades to 60 s), but a fresh child also reset the
// curl candidate latch, so the two session-latched states were
// confounded in that evidence; both are tightened here. Refreshing on
// age — one small probe POST against a multi-second resolve — keeps the
// token near mint time whatever its exact expiry or IP binding is. An
// unparseable or negative TTL falls back to the default; 0 refreshes
// every resolve (all fail-fresh, never fail-stale).
var cachedVisitor = '';
var cachedVisitorAt = 0;
var VISITOR_TTL_MS = (function () {
  var n = parseInt(process.env.PLX_TRAILER_VISITOR_TTL_MS || '30000', 10);
  return (n === n && n >= 0) ? n : 30000;
})();
// Placeholder id for the boot prime's visitor probe: the token rides in
// responseContext regardless of the video's validity (verified
// 2026-12-13: a bogus id answers ERROR but still carries visitorData),
// so the prime needs no real title.
var PRIME_VIDEO_ID = 'AAAAAAAAAAA';
// One keep-alive agent for the homepage fallback fetch and the native
// fallback POSTs (the player POSTs normally go through curl — see
// httpsPostJson): on the television every fresh TLS handshake to
// youtube.com is real time.
var KEEPALIVE = new https.Agent({ keepAlive: true, maxSockets: 4 });
// Per-request age-gate flag: set on the caller's `state` when YouTube tells
// us the id needs a signed-in account (age-restricted / members-only). No
// anonymous client can play it, so the shim must walk to the title's next
// trailer instead of treating it as a transient failure. It is threaded
// through every branch (not a module global) because handleOne no longer
// waits for the fallback branches: a late answer from a PREVIOUS request
// must never flag the current one.
function notePlayability(obj, state) {
  if (state && obj && obj.playabilityStatus && obj.playabilityStatus.status === 'LOGIN_REQUIRED') {
    state.login = true;
  }
}
// The Safari identity youtube.com serves its own page to; the player call must
// look like the same browser for the visitor identity to be accepted.
var SAFARI_UA = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15';
// The client that is granted the whole adaptive track (see the header note).
var VISIONOS_CLIENT = {
  clientName: 'VISIONOS',
  clientVersion: '1.02',
  deviceMake: 'Apple',
  deviceModel: 'RealityDevice17,1',
  osName: 'visionOS',
  osVersion: '26.5.23O471',
  hl: 'en',
  gl: 'US'
};
function fail(reason) {
  try { process.stdout.write(JSON.stringify({ ok: false, error: String(reason).slice(0, 120) }) + '\n'); } catch (e) {}
  process.exit(0);
}
function readStdin() {
  return new Promise(function (resolve) {
    if (process.stdin.isTTY) { resolve(''); return; }
    var chunks = [];
    process.stdin.on('data', function (c) { chunks.push(c); });
    process.stdin.on('end', function () { resolve(Buffer.concat(chunks).toString('utf8')); });
    process.stdin.on('error', function () { resolve(''); });
  });
}
function pickId(argv, stdinText) {
  var id = argv[2] ? String(argv[2]).trim() : '';
  if (id) { return id; }
  if (stdinText) {
    try {
      var obj = JSON.parse(stdinText);
      var v = obj.youtubeId || obj.videoId || obj.id || '';
      if (typeof v === 'string' && v.trim()) { return v.trim(); }
    } catch (e) { /* fall through */ }
  }
  return '';
}
// Innertube POSTs go through the system curl, not Node https. Measured on
// the dev set: URLs minted by TV Node 16's TLS stack receive prefix-only
// grants (heads served, tails 403 from any fetcher), while the same POSTs
// via the TV's curl (OpenSSL 3) mint URLs served to the end — the grant
// keys on the minting TLS fingerprint. Node https remains the fallback
// when no curl binary exists (hosts without one keep working).
// null = undecided (retry the candidates on the next POST), string = the
// path that worked. Deliberately no permanent "no curl" latch: ENOENT/
// EACCES are normally persistent, so retrying usually changes nothing —
// but a latch forgotten at boot would degrade every mint to the native
// prefix-only path for the child's life (see VISITOR_TTL_MS for the
// session-long failure shape that teaches), and retrying costs only two
// fast spawn failures per POST on a host that truly has no curl. A
// known-good path that later ENOENTs is likewise forgotten, so the next
// POST re-runs the full candidate list.
var curlBin = null;
var curlLogged = false;
var curlFailLogged = false;
function curlPost(bin, urlStr, bodyStr, headers, timeoutMs) {
  return new Promise(function (resolve, reject) {
    // The body rides as an argv value, not stdin: execFile's `input` option
    // never delivers EOF to curl's `--data-binary @-` read (measured: the
    // call hangs until killed), while an inline argv body works everywhere.
    // Every body here is JSON.stringify(...) output starting with '{', so
    // curl can never mistake it for an '@file' read. The visitor token in
    // the body rides argv too — visible in /proc cmdline while curl runs,
    // acceptable: it is an unauthenticated per-process visitor id, not a
    // credential. Verified end-to-end (prime + resolve + tail fetch) on
    // host and the dev set; no automated harness exercises this JS yet.
    var args = ['-q', '-s', '--max-time', String(Math.max(1, Math.ceil(timeoutMs / 1000))),
      '-w', '\n__HTTP__%{http_code}', '--data-binary', bodyStr];
    for (var k in headers) {
      if (String(k).toLowerCase() === 'content-length') { continue; } // curl sets it from the body
      args.push('-H', k + ': ' + headers[k]);
    }
    args.push('--', urlStr);
    execFile(bin, args, {
      timeout: timeoutMs + 2000,
      maxBuffer: 16 * 1024 * 1024
    }, function (err, stdout) {
      if (err) { reject(err); return; }
      var idx = stdout.lastIndexOf('\n__HTTP__');
      if (idx < 0) { reject(new Error('curl: no http code')); return; }
      var code = parseInt(stdout.slice(idx + 9), 10); // len('\n__HTTP__') === 9
      if (code !== 200) { reject(new Error('http ' + code)); return; }
      if (!curlLogged) {
        curlLogged = true;
        console.error('trailer-decipher: innertube POSTs via ' + bin);
        // Version class decides the mint grant (see httpsPostJson), and sets
        // differ — name both versions once so a field log is diagnosable.
        execFile(bin, ['--version'], { timeout: 3000 }, function (verErr, verOut) {
          if (!verErr && verOut) {
            console.error('trailer-decipher: ' + String(verOut).split('\n')[0] +
              ' | node ' + process.version);
          }
        });
      }
      resolve(stdout.slice(0, idx));
    });
  });
}
function httpsPostJson(urlStr, bodyStr, headers, timeoutMs) {
  var bins = curlBin ? [curlBin] : ['/usr/bin/curl', 'curl'];
  function attempt(i) {
    if (i >= bins.length) {
      return httpsPostJsonNative(urlStr, bodyStr, headers, timeoutMs);
    }
    return curlPost(bins[i], urlStr, bodyStr, headers, timeoutMs).then(function (text) {
      curlBin = bins[i];
      return text;
    }).catch(function (err) {
      if (err && (err.code === 'ENOENT' || err.code === 'EACCES')) {
        if (i + 1 < bins.length) { return attempt(i + 1); }
        curlBin = null;
        return httpsPostJsonNative(urlStr, bodyStr, headers, timeoutMs);
      }
      // A present-but-failing curl does not fall back (on the TV the native
      // mint would be prefix-only anyway) — but say so once, or a curl CLI
      // breakage reads as generic trailer refusals with no diagnosable line.
      if (!curlFailLogged) {
        curlFailLogged = true;
        var label = err && err.code !== undefined && err.code !== null ? err.code
          : (err && err.signal) || 'error';
        console.error('trailer-decipher: curl POST failed (' + label + '), no native fallback');
      }
      throw err;
    });
  }
  return attempt(0);
}
function httpsPostJsonNative(urlStr, bodyStr, headers, timeoutMs) {
  return new Promise(function (resolve, reject) {
    var u;
    try { u = new URL(urlStr); } catch (e) { reject(e); return; }
    var req = https.request({
      hostname: u.hostname,
      path: u.pathname + u.search,
      port: 443,
      method: 'POST',
      headers: headers,
      agent: KEEPALIVE,
      timeout: timeoutMs
    }, function (res) {
      var chunks = [];
      res.on('data', function (c) { chunks.push(c); });
      res.on('end', function () {
        var text = Buffer.concat(chunks).toString('utf8');
        if (res.statusCode !== 200) { reject(new Error('http ' + res.statusCode)); return; }
        resolve(text);
      });
    });
    req.on('timeout', function () { req.destroy(new Error('timeout')); });
    req.on('error', reject);
    req.write(bodyStr);
    req.end();
  });
}
function pickMuxed(formats) {
  var best = null;
  if (!Array.isArray(formats)) { return null; }
  for (var i = 0; i < formats.length; i++) {
    var f = formats[i];
    if (!f || typeof f.url !== 'string' || !f.url) { continue; }
    if (f.url.indexOf('https://') !== 0) { continue; }
    var mime = String(f.mimeType || '');
    var mimeLow = mime.toLowerCase();
    if (mimeLow.indexOf('video/mp4') === -1) { continue; }
    if (mimeLow.indexOf('avc1') === -1) { continue; }
    if (mimeLow.indexOf('mp4a') === -1) { continue; }
    var h = typeof f.height === 'number' ? f.height : 0;
    if (!h && typeof f.qualityLabel === 'string') {
      var m = f.qualityLabel.match(/(\d+)p/);
      if (m) { h = parseInt(m[1], 10) || 0; }
    }
    var cand = { url: f.url, itag: typeof f.itag === 'number' ? f.itag : 0, height: h };
    if (!best || cand.height > best.height) { best = cand; }
  }
  return best;
}
function rangeOf(f) {
  return {
    init: { start: f.initRange ? Number(f.initRange.start) || 0 : 0, end: f.initRange ? Number(f.initRange.end) || 0 : 0 },
    index: { start: f.indexRange ? Number(f.indexRange.start) || 0 : 0, end: f.indexRange ? Number(f.indexRange.end) || 0 : 0 },
    contentLength: Number(f.contentLength) || 0
  };
}
function fmtDash(f) {
  return {
    url: f.url,
    itag: typeof f.itag === 'number' ? f.itag : 0,
    width: typeof f.width === 'number' ? f.width : 0,
    height: typeof f.height === 'number' ? f.height : 0,
    fps: typeof f.fps === 'number' ? f.fps : 0,
    mime: String(f.mimeType || ''),
    bitrate: typeof f.bitrate === 'number' ? f.bitrate : 0,
    // YouTube marks its HDR renditions in the qualityLabel ("2160p HDR");
    // the shim ranks on it (see pickDashPairs). Absent label = SDR.
    hdr: /HDR/.test(String(f.qualityLabel || '')),
    range: rangeOf(f)
  };
}
// YouTube now returns one audio track per auto-dub (German, Spanish, Hindi, …)
// alongside the original, all with the same itag and bitrate. Taking the
// first one gave every trailer a dubbed soundtrack. Rank the original first:
// `audioIsDefault` is exactly the "English (US) original" entry, and a track
// flagged `isAutoDubbed` must never win over an untagged one.
function codecOf(mimeLow) {
  if (mimeLow.indexOf('avc1') !== -1) { return 'h264'; }
  if (mimeLow.indexOf('vp9') !== -1 || mimeLow.indexOf('vp09') !== -1) { return 'vp9'; }
  if (mimeLow.indexOf('av01') !== -1) { return 'av1'; }
  return '';
}
function audioScore(f) {
  var t = f.audioTrack || {};
  var rank = t.audioIsDefault === true ? 3 : (t.isAutoDubbed === true ? 1 : 2);
  return rank * 1000 + (f.itag === 140 ? 100 : 0);
}
// Ranked DASH pairs, best first: height dominates, then HDR over SDR at
// equal height, then the codec preference order in PLX_TRAILER_CODECS. The
// shim publishes the first pair that passes its probe + tail gate and walks
// the rest on refusal, so a codec-specific failure (a 403 on one itag, a
// codec the feed cannot frame) demotes to the next rendition instead of the
// 360p muxed row. Deduped to the first track the API lists per
// (codec, height, HDR) — the HDR twins (VP9 337 behind SDR 313, say) must
// survive de-dup to be ranked at all — and capped so the shim's walk stays
// bounded, with one guarantee past the cap: the best pair of every listed
// codec is present, so the walk always ends at that codec's best rendition
// (h264 last) before the shim concedes to muxed.
var DASH_PAIR_CAP = 4;
function pickDashPairs(formats) {
  var audio = null;
  var seen = {};
  var ranked = [];
  var pairs = [];
  if (!Array.isArray(formats)) { return pairs; }
  for (var i = 0; i < formats.length; i++) {
    var f = formats[i];
    if (!f || typeof f.url !== 'string' || !f.url) { continue; }
    if (f.url.indexOf('https://') !== 0) { continue; }
    var mime = String(f.mimeType || '');
    var mimeLow = mime.toLowerCase();
    if (mimeLow.indexOf('audio/mp4') !== -1 && mimeLow.indexOf('mp4a') !== -1) {
      if (!audio || audioScore(f) > audioScore(audio)) { audio = f; }
      continue;
    }
    if (mimeLow.indexOf('video/') !== 0) { continue; }
    // Only codecs the television's own table lists, and never above its
    // decoder row. Height dominates; at equal height HDR beats SDR, and
    // remaining ties go to the earlier codec in PLX_TRAILER_CODECS (av1
    // before vp9 before h264 when the shim lists them in that preference
    // order). Score units: 100 per pixel of height, 10 for HDR, 1 per
    // codec step — an HDR bonus can never buy a height step.
    var codec = codecOf(mimeLow);
    var ci = TRAILER_CODECS.indexOf(codec);
    if (!codec || ci === -1) { continue; }
    var h = typeof f.height === 'number' ? f.height : 0;
    if (!h || h > TRAILER_MAXH) { continue; }
    var cand = fmtDash(f);
    var key = codec + '@' + h + '@' + (cand.hdr ? 1 : 0);
    if (seen[key]) { continue; }
    seen[key] = true;
    cand._score = h * 100 - ci + (cand.hdr ? 10 : 0);
    cand._codec = codec;
    ranked.push(cand);
  }
  if (!audio) { return pairs; }
  ranked.sort(function (a, b) { return b._score - a._score; });
  for (var j = 0; j < ranked.length && pairs.length < DASH_PAIR_CAP; j++) {
    var v = ranked[j];
    if (v.height < 720) { continue; } // DASH not worth it below HD
    pairs.push({ video: v, audio: fmtDash(audio) });
  }
  // Best pair per listed codec, even past the cap: with 1440p renditions
  // in the list the top four can crowd h264 out entirely, and then a set
  // whose AV1 and VP9 decoders both refuse would fall to 360p muxed
  // instead of the h264 rendition it can play. Appended last, in codec
  // preference order, only for codecs not already represented.
  var represented = {};
  for (var p = 0; p < pairs.length; p++) { represented[pairs[p].video._codec] = true; }
  for (var c = 0; c < TRAILER_CODECS.length; c++) {
    var want = TRAILER_CODECS[c];
    if (represented[want]) { continue; }
    for (var k = 0; k < ranked.length; k++) {
      var cand2 = ranked[k];
      if (cand2._codec === want && cand2.height >= 720) {
        pairs.push({ video: cand2, audio: fmtDash(audio) });
        represented[want] = true;
        break;
      }
    }
  }
  for (var q = 0; q < pairs.length; q++) {
    delete pairs[q].video._score;
    delete pairs[q].video._codec;
  }
  return pairs;
}
function pickDashPair(formats) {
  var pairs = pickDashPairs(formats);
  if (!pairs.length) { return null; }
  return { video: pairs[0].video, audio: pairs[0].audio, alternates: pairs.slice(1) };
}
// The visitor identity is what makes VISIONOS answer with (rather than refuse
// or truncate) the adaptive tracks. Fetched per child — cheap, and a stale id
// would silently degrade every trailer back to 60 s.
function fetchVisitorData() {
  return new Promise(function (resolve) {
    var req = https.get({
      hostname: 'www.youtube.com',
      path: '/',
      headers: { 'User-Agent': SAFARI_UA, 'Accept-Language': 'en-US,en;q=0.9' },
      // youtube.com's page carries more cookie headers than node's 16 KiB default.
      maxHeaderSize: 131072,
      agent: KEEPALIVE,
      timeout: 3000
    }, function (res) {
      var chunks = [];
      res.on('data', function (c) { chunks.push(c); });
      res.on('end', function () {
        var text = Buffer.concat(chunks).toString('utf8');
        var m = /"visitorData":"([^"]+)"/.exec(text);
        resolve(m ? m[1].replace(/\\u003d/g, '=').replace(/\\u0026/g, '&') : '');
      });
      res.on('error', function () { resolve(''); });
    });
    req.on('timeout', function () { req.destroy(); resolve(''); });
    req.on('error', function () { resolve(''); });
  });
}
// One VISIONOS attempt, answered as soon as the pair is picked. There is
// deliberately no JS tail check here: the shim's publish gate head-probes
// and tail-reaches every ranked pair before serving it, so tailing the
// pair here too only duplicated that gate on the critical path of every
// resolve. Its old remint-retry changed the winner only when the first
// mint's tails were dead — the gate now demotes those pairs and evicts
// the dead answer, and the next click remints.
function resolveViaVisionos(videoId, state) {
  return visionosAttempt(videoId, state);
}
// Boot prime: mint the visitor token now, while the viewer is still
// browsing Home, so the first trailer click never pays spawn + probe.
// The shim sends {"prime":true} once at startup and marks the child
// token-primed on a primed answer; a resolve arriving mid-prime queues
// behind the shim's gate and then rides the minted token.
function handlePrime() {
  if (cachedVisitor && Date.now() - cachedVisitorAt <= VISITOR_TTL_MS) { return Promise.resolve({ ok: true, primed: true }); }
  return refreshVisitor(PRIME_VIDEO_ID).then(function (tok) {
    return tok ? { ok: true, primed: true } : { ok: false, error: 'prime failed', primed: false };
  }).catch(function () { return { ok: false, error: 'prime failed', primed: false }; });
}
// One VISIONOS player POST. `visitor` empty = the no-identity probe whose
// LOGIN_REQUIRED answer still hands back a fresh token (see refreshVisitor).
// Resolves to the parsed object, or null on any transport/parse failure.
function postVisionos(videoId, visitor) {
  var client = {};
  for (var k in VISIONOS_CLIENT) { client[k] = VISIONOS_CLIENT[k]; }
  if (visitor) { client.visitorData = visitor; }
  var url = 'https://www.youtube.com/youtubei/v1/player?key=' + INNERTUBE_KEY + '&prettyPrint=false';
  var body = JSON.stringify({
    context: {
      client: client,
      user: { lockedSafetyMode: false },
      request: { useSsl: true }
    },
    videoId: videoId,
    contentCheckOk: true,
    racyCheckOk: true
  });
  var headers = {
    'Content-Type': 'application/json',
    'Content-Length': Buffer.byteLength(body),
    'User-Agent': SAFARI_UA
  };
  if (visitor) { headers['X-Goog-Visitor-Id'] = visitor; }
  return httpsPostJson(url, body, headers, 5000).then(function (text) {
    try { return JSON.parse(text); } catch (e) { return null; }
  }).catch(function () { return null; });
}
// Refresh the cached visitor token. The no-identity probe is one small POST
// (its LOGIN_REQUIRED body is ~741 bytes) whose `responseContext` carries the
// token — the ~960 KB homepage fetch survives only as the fallback for a
// response that ever stops carrying one. The probe's playability is NOT
// noted: every normal video answers LOGIN_REQUIRED to it, and the flag is
// the age-gate signal for the retry that follows.
function refreshVisitor(videoId) {
  return postVisionos(videoId, '').then(function (obj) {
    var tok = obj && obj.responseContext ? String(obj.responseContext.visitorData || '') : '';
    if (tok) { cachedVisitor = tok; cachedVisitorAt = Date.now(); console.error('trailer-decipher: visitor token refreshed'); return tok; }
    return fetchVisitorData().then(function (t) { cachedVisitor = t || ''; cachedVisitorAt = Date.now(); console.error('trailer-decipher: visitor token refreshed'); return cachedVisitor; });
  }).catch(function () {
    return fetchVisitorData().then(function (t) { cachedVisitor = t || ''; cachedVisitorAt = Date.now(); console.error('trailer-decipher: visitor token refreshed'); return cachedVisitor; });
  });
}
function extractDashPair(obj) {
  var sd = obj.streamingData || {};
  var pair = pickDashPair(sd.adaptiveFormats);
  if (!pair) { return null; }
  var len = 0;
  if (obj.videoDetails && obj.videoDetails.lengthSeconds) { len = Number(obj.videoDetails.lengthSeconds) || 0; }
  return { video: pair.video, audio: pair.audio, alternates: pair.alternates || [], durationSec: len };
}
function visionosAttempt(videoId, state) {
  function attempt(visitor) {
    return postVisionos(videoId, visitor).then(function (obj) {
      if (!obj) { return null; }
      // Noted into a sub-state first: a LOGIN_REQUIRED here may mean only
      // that the cached token went stale, and noting it into `state` would
      // age-gate this id for 6h even when the refreshed retry succeeds but
      // yields no pair. The retry's playability is the real signal; only a
      // refresh that cannot mint a different token promotes the sub-state.
      var sub = { login: false };
      notePlayability(obj, sub);
      if (obj.playabilityStatus && obj.playabilityStatus.status === 'LOGIN_REQUIRED') {
        // The cached token no longer passes (expired or never set in this
        // process): refresh once and retry with the new one. An age-gated
        // id stays LOGIN_REQUIRED through the retry and keeps its flag.
        var stale = visitor;
        return refreshVisitor(videoId).then(function (tok) {
          if (!tok || tok === stale) {
            if (sub.login) { state.login = true; }
            return null;
          }
          return postVisionos(videoId, tok).then(function (obj2) {
            if (!obj2) { return null; }
            notePlayability(obj2, state);
            return extractDashPair(obj2);
          });
        });
      }
      if (sub.login) { state.login = true; }
      return extractDashPair(obj);
    }).catch(function () { return null; });
  }
  if (cachedVisitor && Date.now() - cachedVisitorAt <= VISITOR_TTL_MS) { return attempt(cachedVisitor); }
  return refreshVisitor(videoId).then(function (tok) {
    if (!tok) { return null; }
    return attempt(tok);
  });
}
function resolveViaIos(videoId, state) {
  var url = 'https://www.youtube.com/youtubei/v1/player?key=' + INNERTUBE_KEY + '&prettyPrint=false';
  var body = JSON.stringify({
    context: { client: { clientName: 'IOS', clientVersion: '21.03.36', hl: 'en', gl: 'US', deviceModel: 'iPhone16,2' } },
    videoId: videoId
  });
  var headers = {
    'Content-Type': 'application/json',
    'Content-Length': Buffer.byteLength(body),
    'User-Agent': 'com.google.ios.youtube/21.03.36(iPhone16,2; U; CPU iPhone OS 18_0 like Mac OS X)'
  };
  return httpsPostJson(url, body, headers, 4500).then(function (text) {
    var obj;
    try { obj = JSON.parse(text); } catch (e) { return null; }
    notePlayability(obj, state);
    var sd = obj.streamingData || {};
    var pair = pickDashPair(sd.adaptiveFormats);
    if (!pair) { return null; }
    var len = 0;
    if (obj.videoDetails && obj.videoDetails.lengthSeconds) { len = Number(obj.videoDetails.lengthSeconds) || 0; }
    return { video: pair.video, audio: pair.audio, alternates: pair.alternates || [], durationSec: len };
  }).catch(function () { return null; });
}
function resolveViaAndroid(videoId, state) {
  var lastErr = 'no muxed mp4';
  var chain = Promise.resolve();
  var tried = 0;
  function attempt(version) {
    return function () {
      tried += 1;
      var url = 'https://www.youtube.com/youtubei/v1/player?key=' + INNERTUBE_KEY + '&prettyPrint=false';
      var body = JSON.stringify({
        context: { client: { clientName: 'ANDROID', clientVersion: version, androidVersion: 16, hl: 'en', gl: 'US' } },
        videoId: videoId
      });
      var headers = {
        'Content-Type': 'application/json',
        'Content-Length': Buffer.byteLength(body),
        'User-Agent': 'com.google.android.youtube/' + version + '(Linux; U; Android 16; en_US; SM-S908E Build/TP1A.220624.014) gzip'
      };
      return httpsPostJson(url, body, headers, 4500).then(function (text) {
        var obj;
        try { obj = JSON.parse(text); } catch (e) { lastErr = 'player json parse failed'; return null; }
        notePlayability(obj, state);
        var sd = obj.streamingData || {};
        var best = pickMuxed(sd.formats);
        if (best) { return best; }
        var hasCipher = false;
        var fmts = sd.formats || [];
        for (var i = 0; i < fmts.length; i++) {
          if (fmts[i] && fmts[i].signatureCipher) { hasCipher = true; break; }
        }
        lastErr = hasCipher ? 'signatureCipher only (decipher fallback not run)' : 'no muxed mp4 (formats=' + fmts.length + ')';
        return null;
      }).catch(function (e) {
        // Numeric execFile codes are curl exit statuses: name the code, never
        // the message (Node's execFile message embeds the full command line,
        // body included, and this string reaches the device log via Rust).
        lastErr = e && typeof e.code === 'number' ? 'curl exit ' + e.code
          : String(e && e.message || e).slice(0, 80);
        return null;
      });
    };
  }
  for (var i = 0; i < ANDROID_VERSIONS.length; i++) {
    (function (ver) {
      chain = chain.then(function (prev) {
        if (prev) { return prev; }
        return attempt(ver)();
      });
    })(ANDROID_VERSIONS[i]);
  }
  return chain.then(function (best) {
    return { best: best, err: lastErr };
  });
}
// Title search: the age-gate fallback. Some ids are refused to every
// anonymous client permanently, and the metadata sources only name a handful
// of trailers, so a title whose whole list is gated has nothing left to play.
// A search is the one source that is both anonymous and unbounded, and its
// results are ordinary uploads that usually are not gated. Only the id list
// crosses the wire: the shim resolves each id through the normal path, so the
// block map, the decipher cache and the quality scan all apply unchanged.
var SEARCH_IDS = 12;
// A search answer is ranked by relevance, and relevance happily puts a fan
// music video above a gated official trailer — measured on the set, Showgirls'
// substitute was "Venus Blake - Groupies [Showgirls - 1995 Movie] Visualizer
// Music Video 2025". The walk takes the first few ids, so the ranking here IS
// the quality of the substitute. Trailers first, then anything neutral, and
// the likes of music videos and scene clips last (never dropped: a title whose
// every hit is noise still needs something to play).
var TRAILER_WORDS = /(trailer|teaser|bande[- ]annonce|tráiler|trailer oficial|official trailer)/;
var NOISE_WORDS = /(music video|visualizer|lyrics|lyric video|\bsong\b|soundtrack|\bost\b|remix|reaction|\breview\b|recap|behind the scenes|interview|commentary|explained|breakdown|analysis|\bscene\b|podcast|\bedit\b|best movie|why .* is)/;
var QUALITY_WORDS = /(official|\bhd\b|\b4k\b|\b2160p?\b|\b1080p?\b|remaster|restaur(?:é|e|ed|ation)|restored)/;
// Ranking is by TIER first, then by quality:
//   named + trailer  >  named  >  trailer  >  neutral  >  noise
// Naming the film has to outrank "is a trailer", because a documentary ABOUT
// the film ("You Don't Nomi OFFICIAL TRAILER" for Showgirls) is a trailer that
// is not the film's, and it used to tie with the real ones and win by document
// order. The query names the film, so a hit that never mentions it is a tangent.
function searchScore(title, query) {
  var t = String(title || '').toLowerCase();
  var words = String(query || '').toLowerCase().split(/\s+/).filter(function (w) {
    // A bare year is not a name: every 2017 upload would "name" the 2017 film.
    return w.length >= 3 && !/^\d{4}$/.test(w)
      && !/^(trailer|teaser|the|and|official|movie)$/.test(w);
  });
  var named = 0;
  for (var i = 0; i < words.length; i++) {
    if (t.indexOf(words[i]) >= 0) { named++; }
  }
  var score = 0;
  if (named > 0) { score += 4000 + Math.min(30, named * 15); }
  if (TRAILER_WORDS.test(t)) { score += 1000; }
  // One point, not two hundred: "Official/HD/4K" only breaks a tie between two
  // hits of the same tier, it never promotes a hit past a better-named one.
  if (QUALITY_WORDS.test(t)) { score += 1; }
  // Noise loses to everything, including a neutral hit: "Official Trailer |
  // Reaction" is a reaction, and a music video is not a trailer at all.
  if (NOISE_WORDS.test(t)) { score -= 5000; }
  return score;
}
function handleSearch(query) {
  var q = String(query || '').replace(/[\u0000-\u001f\u007f]/g, ' ').replace(/\s+/g, ' ').trim().slice(0, 120);
  if (!q) { return Promise.resolve({ ok: false, error: 'missing searchQuery' }); }
  var url = 'https://www.youtube.com/youtubei/v1/search?key=' + INNERTUBE_KEY + '&prettyPrint=false';
  var body = JSON.stringify({ context: { client: VISIONOS_CLIENT }, query: q });
  var headers = {
    'Content-Type': 'application/json',
    'Content-Length': Buffer.byteLength(body),
    'User-Agent': SAFARI_UA
  };
  return httpsPostJson(url, body, headers, 5000).then(function (text) {
    var obj;
    try { obj = JSON.parse(text); } catch (e) { return { ok: false, error: 'search unparseable' }; }
    // Walk in document order and keep the renderers that carry a video id, with
    // the title that decides their rank. A playlist or channel id never appears
    // as `videoId`, so no filter beyond the id shape is needed.
    var found = [];
    var seen = Object.create(null);
    var FULL = 200;
    (function walk(node) {
      if (!node || typeof node !== 'object' || found.length >= FULL) { return; }
      if (Array.isArray(node)) { for (var i = 0; i < node.length; i++) { walk(node[i]); } return; }
      var id = node.videoId;
      var title = node.title && (node.title.simpleText
        || (node.title.runs || []).map(function (r) { return r.text; }).join(''));
      // Only a video RENDERER carries a title beside its id. A bare
      // `watchEndpoint.videoId` (a playlist's first item, a channel's featured
      // video) has none; taking it would rank it above real hits and, via
      // `seen`, could even hide the same id's titled copy later in the answer.
      if (typeof id === 'string' && /^[A-Za-z0-9_-]{11}$/.test(id) && title && !seen[id]) {
        seen[id] = 1;
        found.push({ id: id, title: title, score: searchScore(title, q) });
      }
      for (var k in node) {
        if (k !== 'videoId' && found.length < FULL) { walk(node[k]); }
      }
    })(obj);
    // Stable sort: equal scores keep the answer's own relevance order.
    found.sort(function (a, b) { return b.score - a.score; });
    // One id per TITLE. A popular trailer appears many times as reuploads with
    // the same title, and handing those to different tiles plays one video on
    // every chip — Jigsaw's three trailer chips did exactly that. Keeping the
    // best-scoring copy of each title leaves the genuinely different trailers
    // (teaser, TV spot, trailer 2) for the next tile.
    var seenTitle = Object.create(null);
    var ids = [];
    var videos = [];
    for (var i = 0; i < found.length && ids.length < SEARCH_IDS; i++) {
      var key = String(found[i].title || '').toLowerCase().replace(/[^a-z0-9]+/g, ' ').trim();
      if (key) {
        if (seenTitle[key]) { continue; }
        seenTitle[key] = 1;
      }
      ids.push(found[i].id);
      videos.push({ id: found[i].id, title: String(found[i].title || '') });
    }
    if (!ids.length) { return { ok: false, error: 'search returned no videos' }; }
    // `videos` carries the upload's own title: the shim names the substituted
    // row with it, so two chips that land on the same trailer read as the same
    // upload instead of pretending to be different trailers.
    return { ok: true, ids: ids, videos: videos };
  }).catch(function (e) {
    return { ok: false, error: 'search failed: ' + String(e && e.message || e).slice(0, 60) };
  });
}
// Resolve one id to its output object (never throws). VISIONOS adaptive
// first (the only client served the whole track), then IOS adaptive, then
// the ANDROID muxed file — run together, as before. Best available wins:
// DASH HD where it is granted, the 360p muxed file always plays.
function handleOne(id) {
  if (!(id && id.length >= 6 && id.length <= 64 && /^[A-Za-z0-9_-]+$/.test(id))) {
    return Promise.resolve({ ok: false, error: id ? 'invalid youtubeId' : 'missing youtubeId' });
  }
  // Entry stamp for the Android grace below: the attach budget is measured
  // from here, not from the VISIONOS answer.
  var enteredAt = Date.now();
  // Per-request state (age-gate flag): threaded through every branch so an
  // abandoned branch settling late cannot flag a later request.
  var state = { login: false };
  function finish(dash, android) {
    if (dash) {
      var out = { ok: true, kind: 'dash', video: dash.video, audio: dash.audio, durationSec: dash.durationSec };
      if (dash.alternates && dash.alternates.length) { out.alternates = dash.alternates; }
      if (android && android.best) {
        out.muxed = { url: android.best.url, itag: android.best.itag, height: android.best.height };
      }
      return out;
    }
    if (android && android.best) {
      return {
        ok: true, kind: 'muxed',
        url: android.best.url,
        itag: android.best.itag,
        height: android.best.height,
        container: 'mp4'
      };
    }
    // Age-gated is permanent for anonymous playback: report it as its own
    // reason so the shim can skip this id and take the title's next trailer
    // instead of re-asking for the same refusal.
    return { ok: false, error: state.login && !(android && android.best) ? 'login_required' : ((android && android.err) || 'no dash and no muxed mp4') };
  }
  var visionosP = resolveViaVisionos(id, state).catch(function () { return null; });
  var iosP = resolveViaIos(id, state).catch(function () { return null; });
  var androidP = resolveViaAndroid(id, state).catch(function () { return null; });
  // Settle-tagged Android: lets the grace race below tell "answered" from
  // "still pending" without ever rejecting.
  var androidSettled = androidP.then(function (v) { return { done: true, v: v }; });
  return visionosP.then(function (dashV) {
    if (dashV) {
      // A ready VISIONOS dash is the answer. The old Promise.all made a slow
      // IOS/ANDROID branch (each POST carries a 4.5 s timeout) gate it — on
      // the television that residual measured up to 3.3 s (2026-12-11 log).
      // Give Android a short grace to attach its muxed fallback, then answer
      // without waiting the branches out; only the every-pair-refused path
      // loses its 360p floor in that case. The budget is measured from
      // handleOne entry (~1.5 s total, 400 ms minimum after this answer),
      // not from this answer alone: the deleted
      // JS tail checks used to pad the window by seconds, and a grace that
      // starts only now would usually lose the attach the shim's muxed
      // fallback depends on. IOS is not raced at all: with a VISIONOS dash
      // in hand it has nothing to add.
      var graceMs = Math.max(400, enteredAt + 1500 - Date.now());
      var grace = new Promise(function (res) { setTimeout(function () { res({ done: false }); }, graceMs); });
      return Promise.race([androidSettled, grace]).then(function (r) {
        return finish(dashV, r.done ? r.v : null);
      });
    }
    // VISIONOS gave nothing: the fallbacks are the answer, wait for both.
    return Promise.all([iosP, androidSettled]).then(function (results) {
      return finish(results[0], results[1].v);
    });
  }).catch(function () { return { ok: false, error: 'resolve failed' }; });
}
if (PERSISTENT) {
  // Line protocol: one JSON request per stdin line, one JSON answer per
  // stdout line, strictly sequential (the shim sends one at a time; the
  // chain keeps that true even if lines ever arrive back-to-back). The
  // request `id` is echoed so the shim can prove answers line up.
  var readline = require('readline');
  var rl = readline.createInterface({ input: process.stdin });
  // Lifetime is bounded by this pipe (the shim drops PR_SET_PDEATHSIG — it
  // fires on spawning-thread death): EOF means the app is gone, so exit at
  // once instead of draining around keep-alive sockets.
  rl.on('close', function () { process.exit(0); });
  var chain = Promise.resolve();
  rl.on('line', function (line) {
    chain = chain.then(function () {
      var req = {};
      try { req = JSON.parse(line) || {}; } catch (e) { req = { youtubeId: String(line || '').trim() }; }
      var pending = req.prime ? handlePrime() : req.search ? handleSearch(req.search) : handleOne(req.youtubeId || req.videoId || '');
      return pending.then(function (out) {
        out.id = req.id;
        process.stdout.write(JSON.stringify(out) + '\n');
      }).catch(function () {
        process.stdout.write(JSON.stringify({ ok: false, error: 'resolve failed', id: req.id }) + '\n');
      });
    });
  });
} else {
  readStdin().then(function (stdinText) {
    var id = pickId(process.argv, stdinText);
    handleOne(id).then(function (out) {
      if (out.ok) {
        process.stdout.write(JSON.stringify(out) + '\n');
        process.exit(0);
      } else {
        fail(out.error || 'resolve failed');
      }
    }).catch(function () { fail('resolve failed'); });
  }).catch(function () { fail('resolve failed'); });
}
