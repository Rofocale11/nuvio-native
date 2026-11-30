#!/usr/bin/env python3
"""Build the Nuvio Native Homebrew Channel repository from one published release.

Fork-owned (no upstream file of this name). Upstream's ``ci/nightly.py`` is the reference for the
feed shape (``repo.json`` -> manifest -> description), but this tool serves the
fork's STABLE app from the fork's own GitHub Pages URL, never from plxnative.com.
It is deliberately offline: the workflow downloads the release assets and this
file only validates them and writes static files. A manifest that disagrees with
its own IPK, hash or tag is refused rather than served — Homebrew Channel checks
the hash on the television, where a mismatch is invisible until install time.

Usage::

    python3 ci/nuvio_homebrew.py --selftest
    python3 ci/nuvio_homebrew.py --ipk release/com.nuvionative.app_0.1.1_arm.ipk \\
        --manifest release/com.nuvionative.app.manifest.json \\
        --sha release/ipk.sha256 --tag v0.1.1 \\
        --repo Rofocale11/nuvio-native --out _site
"""
from __future__ import annotations

import argparse
import hashlib
import html
import json
import re
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PACKAGE_ID = "com.nuvionative.app"
TITLE = "Nuvio Native"
SHORT_DESCRIPTION = "Fast, unofficial Nuvio client for webOS TVs — native UI, 4K/HDR, no browser."
MANIFEST_NAME = f"{PACKAGE_ID}.manifest.json"
REPO_JSON = "repo.json"
DESCRIPTION_HTML = "description.html"
INDEX_HTML = "index.html"
HEX64 = re.compile(r"^[0-9a-f]{64}$")


def fail(message: str) -> None:
    raise SystemExit(f"::error::{message}")


def site_origin(repo: str) -> str:
    """The stable GitHub Pages URL for this repository, derived from its owner."""
    parts = repo.split("/")
    if len(parts) != 2 or not all(parts):
        fail(f"--repo must be OWNER/REPO, got {repo!r}")
    owner, name = parts
    # github.io hosts are lower-case even when the GitHub owner/repo isn't.
    return f"https://{owner.lower()}.github.io/{name.lower()}"


def release_base(repo: str, tag: str) -> str:
    return f"https://github.com/{repo}/releases/download/{tag}"


def expected_ipk_name(version: str) -> str:
    return f"{PACKAGE_ID}_{version}_arm.ipk"


def checked_manifest(manifest: object, *, ipk: Path, sha_text: str,
                     tag: str, repo: str) -> dict:
    """Validate the release's manifest against its IPK and return it with an absolute ipkUrl.

    The checks mirror what Homebrew Channel enforces on the device: app id, SHA256
    and version. The IPK filename and size are independent witnesses from the
    package itself, so a manifest describing a different file cannot reach a TV.
    """
    if not isinstance(manifest, dict):
        fail("manifest is not a JSON object")
    version = tag[1:] if tag.startswith("v") else tag
    if manifest.get("id") != PACKAGE_ID:
        fail(f"manifest id is {manifest.get('id')!r}, want {PACKAGE_ID!r}")
    if str(manifest.get("version", "")) != version:
        fail(f"manifest version {manifest.get('version')!r} != tag version {version!r}")
    if manifest.get("rootRequired") is not False:
        fail(f"manifest rootRequired is {manifest.get('rootRequired')!r}, want false")

    ipk_hash = manifest.get("ipkHash")
    want = ipk_hash.get("sha256") if isinstance(ipk_hash, dict) else None
    if not isinstance(want, str) or not HEX64.fullmatch(want.lower()):
        fail(f"manifest ipkHash.sha256 is {want!r}, want 64 hex characters")
    have = hashlib.sha256(ipk.read_bytes()).hexdigest()
    if have != want.lower():
        fail(f"manifest sha256 {want} != IPK sha256 {have}")
    sha_file = sha_text.split()[0].lower() if sha_text.split() else ""
    if sha_file != have:
        fail(f"published ipk.sha256 {sha_file!r} != IPK sha256 {have!r}")

    name = expected_ipk_name(version)
    if ipk.name != name:
        fail(f"IPK is {ipk.name!r}, want {name!r}")
    url_name = str(manifest.get("ipkUrl", "")).rsplit("/", 1)[-1]
    if url_name != name:
        fail(f"manifest ipkUrl names {url_name!r}, want {name!r}")
    for key in ("ipkSize", "installedSize"):
        if not isinstance(manifest.get(key), int) or isinstance(manifest.get(key), bool):
            fail(f"manifest {key} is {manifest.get(key)!r}, want an integer")
    if manifest["ipkSize"] != ipk.stat().st_size:
        fail(f"manifest ipkSize {manifest['ipkSize']} != IPK size {ipk.stat().st_size}")
    if not str(manifest.get("iconUri", "")).startswith("https://"):
        fail(f"manifest iconUri {manifest.get('iconUri')!r} is not an https URL")
    if not str(manifest.get("sourceUrl", "")).startswith("https://"):
        fail(f"manifest sourceUrl {manifest.get('sourceUrl')!r} is not an https URL")

    return {**manifest, "ipkUrl": f"{release_base(repo, tag)}/{name}"}


def repo_index(manifest: dict, *, origin: str) -> dict:
    """The document a user pastes into Homebrew Channel's Add repository dialog."""
    return {"packages": [{
        "id": PACKAGE_ID,
        "title": TITLE,
        "shortDescription": SHORT_DESCRIPTION,
        "fullDescriptionUrl": f"{origin}/{DESCRIPTION_HTML}",
        "iconUri": manifest["iconUri"],
        "manifestUrl": f"{origin}/{MANIFEST_NAME}",
    }]}


def description_html(*, version: str, tag: str, repo: str) -> str:
    """Homebrew Channel renders this as a sanitised HTML fragment, not a page."""
    esc = html.escape
    release = f"https://github.com/{esc(repo, quote=True)}/releases/tag/{esc(tag, quote=True)}"
    source = f"https://github.com/{esc(repo, quote=True)}"
    issues = f"https://github.com/{esc(repo, quote=True)}/issues/new"
    upstream = "https://github.com/plxnative/plx-native/blob/main/README.md"
    return "\n".join([
        "<p><strong>Nuvio Native</strong> — fast, unofficial Nuvio client for LG webOS TVs. "
        "Native 60 fps GPU UI, 4K HEVC and Dolby Vision where the TV supports it, no Chromium "
        "or WebView.</p>",
        "<p><strong>What you get</strong></p>",
        "<p>Addon-powered library — movies, shows, catalogs and search from the addons you install.</p>",
        "<p>Native torrent playback — an in-process C engine with a bounded 32 MiB window; no Node "
        "server and no companion service.</p>",
        "<p>Rich detail pages — cast &amp; crew, trailers, collections and person pages from TMDB, "
        "with artwork from BetterPosters.</p>",
        "<p>Streams picker — choose the addon, then the stream, with resolution, codec, HDR, size "
        "and bitrate shown up front.</p>",
        "<p>Account features — Watchlist sync, watch progress, up to six profiles with local TV "
        "PINs, resume and Up Next.</p>",
        "<p>Real diagnostics — live peers, delivery rate, buffer and engine statistics in one panel.</p>",
        "<p><strong>Attribution</strong></p>",
        "<p>Nuvio Native — a fork of PlxNative (GPL-3.0-or-later); upstream © Gleb Linnik and "
        "contributors.</p>",
        "<p>This product uses the TMDB API but is not endorsed or certified by TMDB. · "
        "www.themoviedb.org</p>",
        "<p>Posters by BetterPosters (btttr.cc); Rotten Tomatoes scores come from that addon.</p>",
        "<p>Torrent playback is powered by Nuvio Engine (GPL-3.0-or-later), built on libtorrent; "
        "its third-party notices ship with each release.</p>",
        "<p>Independent and unofficial; not affiliated with Plex, Inc., LG Electronics Inc., The "
        "Movie Database, Stremio or the Nuvio web app and account service. Nuvio Native uses "
        "Nuvio or Stremio-compatible addons and the Nuvio account; their owners do not endorse "
        "or sponsor it.</p>",
        f"<p>Upstream project: <a href=\"{esc(upstream, quote=True)}\">PlxNative README</a>.</p>",
        f"<p>Version {esc(version)} · <a href=\"{release}\">release notes</a> · "
        f"<a href=\"{source}\">source</a> · "
        f"<a href=\"{esc(issues, quote=True)}\">report a problem</a> (include the version).</p>",
    ]) + "\n"


def index_html(*, origin: str) -> str:
    """A small human-facing landing page; Homebrew Channel only needs repo.json."""
    return "\n".join([
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">",
        f"<title>{html.escape(TITLE)} Homebrew Channel repository</title>",
        f"<h1>{html.escape(TITLE)}</h1>",
        "<p>In Homebrew Channel: Settings → Add repository, then enter the URL of "
        f"<a href=\"{html.escape(origin, quote=True)}/{REPO_JSON}\">repo.json</a>.</p>",
        "</html>",
    ]) + "\n"


def build_files(manifest: dict, *, tag: str, repo: str, origin: str) -> dict:
    version = tag[1:] if tag.startswith("v") else tag
    return {
        REPO_JSON: json.dumps(repo_index(manifest, origin=origin), indent=2) + "\n",
        MANIFEST_NAME: json.dumps(manifest, indent=2) + "\n",
        DESCRIPTION_HTML: description_html(version=version, tag=tag, repo=repo),
        INDEX_HTML: index_html(origin=origin),
    }


def write_files(out_dir: Path, files: dict) -> None:
    out_dir.mkdir(parents=True, exist_ok=True)
    for name, text in files.items():
        (out_dir / name).write_text(text, encoding="utf-8")
        print(f"wrote {out_dir / name}")


def selftest() -> None:
    """Pure tests with a synthetic IPK; no network and no fixed scratch paths."""
    def check(condition: bool, message: str) -> None:
        if not condition:
            raise AssertionError(message)

    check(len(SHORT_DESCRIPTION) <= 80, "shortDescription exceeds Homebrew Channel's 80 chars")

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        ipk = root / expected_ipk_name("0.1.1")
        ipk.write_bytes(b"x" * 64)
        digest = hashlib.sha256(ipk.read_bytes()).hexdigest()
        good = {
            "id": PACKAGE_ID,
            "title": TITLE,
            "version": "0.1.1",
            "type": "web",
            "rootRequired": False,
            "ipkUrl": ipk.name,
            "ipkHash": {"sha256": digest},
            "ipkSize": 64,
            "installedSize": 128,
            "iconUri": "https://example.invalid/icon160.png",
            "sourceUrl": "https://github.com/Rofocale11/nuvio-native",
        }
        sha_text = f"{digest}  {ipk.name}\n"

        def refused(mutate) -> bool:
            candidate = json.loads(json.dumps(good))
            mutate(candidate)
            try:
                checked_manifest(candidate, ipk=ipk, sha_text=sha_text,
                                 tag="v0.1.1", repo="Rofocale11/nuvio-native")
            except SystemExit:
                return True
            return False

        manifest = checked_manifest(good, ipk=ipk, sha_text=sha_text,
                                    tag="v0.1.1", repo="Rofocale11/nuvio-native")
        check(manifest["ipkUrl"] ==
              f"https://github.com/Rofocale11/nuvio-native/releases/download/v0.1.1/{ipk.name}",
              "ipkUrl was not made absolute against the release")
        check(manifest["ipkHash"]["sha256"] == digest, "good manifest was modified")

        check(refused(lambda m: m.update(id="com.beb.plxnative")), "wrong id accepted")
        check(refused(lambda m: m.update(version="0.1.0")), "wrong version accepted")
        check(refused(lambda m: m["ipkHash"].update(sha256="ab" * 32)), "wrong hash accepted")
        check(refused(lambda m: m.update(ipkSize=65)), "wrong size accepted")
        check(refused(lambda m: m.update(rootRequired=True)), "rootRequired=true accepted")
        check(refused(lambda m: m.update(iconUri="http://example.invalid/i.png")),
              "non-https icon accepted")
        check(refused(lambda m: m.pop("installedSize")), "missing installedSize accepted")
        try:
            checked_manifest(good, ipk=ipk, sha_text="00 " + ipk.name,
                             tag="v0.1.1", repo="Rofocale11/nuvio-native")
        except SystemExit:
            pass
        else:
            raise AssertionError("published sha256 disagreement accepted")

        files = build_files(manifest, tag="v0.1.1", repo="Rofocale11/nuvio-native",
                            origin=site_origin("Rofocale11/nuvio-native"))
        check(set(files) == {REPO_JSON, MANIFEST_NAME, DESCRIPTION_HTML, INDEX_HTML},
              "unexpected feed file set")
        origin = site_origin("Rofocale11/nuvio-native")
        check(origin == "https://rofocale11.github.io/nuvio-native",
              "the derived Pages URL is not the fork's github.io URL")
        index = json.loads(files[REPO_JSON])
        check(len(index["packages"]) == 1 and
              index["packages"][0]["manifestUrl"] == origin + "/" + MANIFEST_NAME,
              "repo.json does not point at the fork's manifest")
        check("&lt;" in description_html(version="<x>", tag="v0.1.1",
                                         repo="Rofocale11/nuvio-native"),
              "description does not escape interpolated values")
        out = root / "site"
        write_files(out, files)
        check(all((out / name).is_file() for name in files), "feed files were not written")


def main(argv: "list[str] | None" = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--selftest", action="store_true", help="run the pure checks and exit")
    parser.add_argument("--ipk", help="downloaded .ipk from the release")
    parser.add_argument("--manifest", help="downloaded <id>.manifest.json from the release")
    parser.add_argument("--sha", help="downloaded ipk.sha256 from the release")
    parser.add_argument("--tag", help="release tag, e.g. v0.1.1")
    parser.add_argument("--repo", help="OWNER/REPO that published the release")
    parser.add_argument("--site-origin", help="override the derived GitHub Pages origin")
    parser.add_argument("--out", help="directory to write the static feed into")
    args = parser.parse_args(argv)

    if args.selftest:
        selftest()
        print("ok")
        return 0

    missing = [flag for flag in ("ipk", "manifest", "sha", "tag", "repo", "out")
               if not getattr(args, flag)]
    if missing:
        fail("missing required arguments: " + ", ".join("--" + flag for flag in missing))

    ipk = Path(args.ipk)
    if not ipk.is_file():
        fail(f"IPK {ipk} does not exist")
    manifest = json.loads(Path(args.manifest).read_text(encoding="utf-8"))
    checked = checked_manifest(manifest, ipk=ipk, sha_text=Path(args.sha).read_text(),
                               tag=args.tag, repo=args.repo)
    origin = args.site_origin or site_origin(args.repo)
    files = build_files(checked, tag=args.tag, repo=args.repo, origin=origin)
    write_files(Path(args.out), files)
    print(f"served {PACKAGE_ID} {args.tag} from {origin}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
