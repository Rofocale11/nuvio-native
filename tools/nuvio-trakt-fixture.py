#!/usr/bin/env python3
"""A hermetic Trakt public-list fixture for the sealed nuviolive host loop.

The fork's Trakt client can be pointed here with
`TRAKT_API_BASE=http://127.0.0.1:PORT` and `TRAKT_IMAGE_BASE=http://127.0.0.1:PORT` (both read
from the runtime environment) plus any non-empty `TRAKT_CLIENT_ID` (the fixture requires the
`trakt-api-key` and `trakt-api-version: 2` headers but does not check the key's value). Every
list, item and image byte is generated locally, so folder pages, pagination and the editor's
list pickers run with no external network at all.

    python3 tools/nuvio-trakt-fixture.py --port 18781
    # TRAKT_API_BASE=http://127.0.0.1:18781 \
    # TRAKT_IMAGE_BASE=http://127.0.0.1:18781 \
    # TRAKT_CLIENT_ID=fixture-key python3 tools/nuvio-sim.py ...

The port is loopback-only. This is a harness fixture, not a product surface.
"""

import argparse
import hashlib
import http.server
import json
import os
import re
import struct
import sys
import urllib.parse
import zlib


def digest(*parts: object) -> str:
    return hashlib.sha256("|".join(str(p) for p in parts).encode()).hexdigest()


def num(*parts: object, mod: int = 900000) -> int:
    return int(digest(*parts)[:12], 16) % mod + 1


def png_chunk(tag: bytes, data: bytes) -> bytes:
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))


def art_png(seed: int, path: str) -> bytes:
    h = bytes.fromhex(digest(seed, "image", path)[:6])
    rgb = bytes(((h[0] & 0x7F) + 40, (h[1] & 0x7F) + 40, (h[2] & 0x7F) + 40))
    width, height = 300, 450
    row = b"\x00" + rgb * width
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + png_chunk(b"IHDR", ihdr)
            + png_chunk(b"IDAT", zlib.compress(row * height, 6)) + png_chunk(b"IEND", b""))


class Fixture:
    def __init__(self, seed: int):
        self.seed = seed

    def list_id(self, reference: str) -> int:
        if reference.isdigit():
            return int(reference)
        if reference == "weekend":
            return 770002
        return num(self.seed, "list", reference, mod=880000) + 10000

    def summary(self, list_id: int, name: str | None = None, *,
                item_count: int = 3, likes: int = 12) -> dict:
        return {
            "name": name or f"Fixture Trakt List {list_id}",
            "description": "Deterministic local Trakt public list.",
            "privacy": "public",
            "share_link": "",
            "type": "personal",
            "display_numbers": True,
            "allow_comments": True,
            "sort_by": "rank",
            "sort_how": "asc",
            "created_at": "2026-01-01T00:00:00.000Z",
            "updated_at": "2026-01-02T00:00:00.000Z",
            "item_count": item_count,
            "comment_count": 0,
            "likes": likes,
            "ids": {"trakt": list_id, "slug": f"fixture-list-{list_id}"},
            "user": {"username": "fixture", "name": "Fixture User"},
            "images": {"posters": [f"/media/lists/{list_id}/poster.png"]},
        }

    def list_details(self, reference: str) -> tuple[int, dict | None]:
        if reference in ("missing", "204"):
            return 204, None
        if reference in ("private", "401", "403"):
            return 403 if reference != "401" else 401, None
        list_id = self.list_id(reference)
        name = "Weekend Watchlist" if reference == "weekend" else None
        return 200, self.summary(list_id, name)

    def media(self, media_type: str, list_id: int, rank: int) -> dict:
        series = media_type == "show"
        tmdb_id = list_id + rank
        trakt_id = list_id * 10 + rank
        ids = {"trakt": trakt_id, "slug": f"fixture-{media_type}-{list_id}-{rank}"}
        if rank == 1:
            # First row has no IMDb id so its preview id is `tmdb:<id>` and the detail scene
            # opens the shim's synthetic TMDB detail key.
            ids["tmdb"] = tmdb_id
        else:
            ids["imdb"] = f"tt{trakt_id % 10000000:07d}"
            ids["tmdb"] = tmdb_id
        path_root = f"/media/{'shows' if series else 'movies'}/{list_id}/{rank}"
        media = {
            "title": f"Fixture Trakt {'Show' if series else 'Movie'} {rank}",
            "year": 2024 if rank != 2 else 2023,
            "ids": ids,
            "overview": f"Deterministic local Trakt {'show' if series else 'movie'} synopsis {rank}.",
            "runtime": 40 + rank if series else 100 + rank,
            "country": "us",
            "status": "ended" if series else "released",
            "rating": round(7.5 + rank / 10.0, 2),
            "genres": ["drama"] if rank != 2 else ["comedy", "drama"],
            "certification": "TV-14" if series else "PG-13",
            "languages": ["en"],
            "images": {
                "poster": [f"{path_root}/poster.png"],
                "fanart": [f"{path_root}/fanart.png"],
                "logo": [f"{path_root}/logo.png"],
                "banner": [f"{path_root}/banner.png"],
                "thumb": [f"{path_root}/thumb.png"],
                "clearart": [f"{path_root}/clearart.png"],
            },
        }
        if series:
            media["first_aired"] = "2024-02-01T00:00:00.000Z"
            media["airs"] = {"day": "Thursday"}
        else:
            media["released"] = "2024-01-01"
        return media

    def items(self, list_id: int, media_type: str, page: int) -> tuple[int, dict[str, str], object]:
        if list_id in (401, 403, 404):
            return list_id, {}, {}
        if list_id == 429:
            return 429, {}, {}
        ranks = [rank for rank in (1, 2, 3) if (rank - 1) // 2 + 1 == page]
        key = "show" if media_type == "show" else "movie"
        rows = []
        for rank in ranks:
            rows.append({
                "rank": rank,
                "id": list_id * 100 + rank,
                "listed_at": "2026-01-02T00:00:00.000Z",
                "type": key,
                key: self.media(media_type, list_id, rank),
            })
        headers = {
            "X-Pagination-Page-Count": "2",
            "X-Pagination-Limit": "50",
            "X-Pagination-Page": str(page),
            "X-Pagination-Item-Count": "3",
        }
        return 200, headers, rows


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: object) -> None:
        # Never log headers (the client id) even when tracing.
        if os.environ.get("NUVIOTRAKT_TRACE"):
            sys.stderr.write(format % args + "\n")

    def reply(self, value: object | None, status: int = 200,
              headers: dict[str, str] | None = None) -> None:
        if value is None:
            body = b""
        elif isinstance(value, bytes):
            body = value
        else:
            body = json.dumps(value, separators=(",", ":")).encode()
        self.send_response(status)
        if body or status != 204:
            self.send_header("Content-Type", "image/png" if isinstance(value, bytes) else "application/json")
        self.send_header("Content-Length", str(len(body)))
        for name, header_value in (headers or {}).items():
            self.send_header(name, header_value)
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        if body:
            self.wfile.write(body)

    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler spelling
        parsed = urllib.parse.urlsplit(self.path)
        path = parsed.path
        query = urllib.parse.parse_qs(parsed.query)
        fx = self.server.fixture
        if path.startswith("/media/") and path.endswith(".png"):
            return self.reply(art_png(fx.seed, path))
        if not self.headers.get("trakt-api-key", "").strip() or \
                self.headers.get("trakt-api-version", "").strip() != "2":
            return self.reply({"error": "fixture requires Trakt public-list headers"}, 401)
        if path == "/lists/trending":
            rows = [{"like_count": 72, "comment_count": 0,
                     "list": fx.summary(880001 + i, f"Trending Fixture List {i + 1}", likes=72)}
                    for i in range(2)]
            return self.reply(rows)
        if path == "/lists/popular":
            rows = [{"like_count": 123, "comment_count": 4,
                     "list": fx.summary(880011 + i, f"Popular Fixture List {i + 1}", likes=123)}
                    for i in range(2)]
            return self.reply(rows)
        if path == "/search/list":
            text = (query.get("query", [""])[0] or "fixture").strip()
            rows = [{"score": 100 - i, "type": "list",
                     "list": fx.summary(880021 + i, f"{text} Fixture List {i + 1}")}
                    for i in range(2)]
            return self.reply(rows)
        match = re.match(r"^/lists/([^/]+)/items/(movie|show)$", path)
        if match:
            reference, media_type = match.group(1), match.group(2)
            list_id = fx.list_id(reference)
            page = max(1, int(query.get("page", ["1"])[0] or 1))
            status, headers, body = fx.items(list_id, media_type, page)
            return self.reply(body if status == 200 else {"error": "fixture error"}, status,
                              headers if status == 200 else None)
        match = re.match(r"^/lists/([^/]+)$", path)
        if match:
            status, body = fx.list_details(match.group(1))
            return self.reply(body, status)
        return self.reply({"error": "not found"}, 404)


def main(argv: list[str] | None = None) -> None:
    p = argparse.ArgumentParser(description="Loopback Trakt public-list API + image fixture")
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--seed", type=int, default=11)
    args = p.parse_args(list(sys.argv[1:] if argv is None else argv))
    server = http.server.ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    server.fixture = Fixture(args.seed)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
