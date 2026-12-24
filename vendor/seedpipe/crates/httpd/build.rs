//! Build-time work that keeps parsers and plain-text copies out of the binary:
//!
//! - every static asset (the OpenAPI document; with `web-ui` or `api-docs`,
//!   the DaisyUI stylesheet, Datastar and the icon, which the console and the
//!   docs page share; with `web-ui`, the console's own scripts; with
//!   `api-docs`, the docs page's script; with `lampa`, the Lampa plugin, its
//!   version filled in) is stored gzipped, with a content hash for its ETag,
//!   in `$OUT_DIR/assets.rs` (see `src/precompressed.rs`);
//! - with `api-docs`, `docs/openapi.yaml` is parsed and the `/api/docs` page
//!   rendered, Try-it forms included, and stored gzipped like the assets
//!   (`DOCS_HTML`), so no YAML parser ships (WEB-17).

#[cfg(feature = "api-docs")]
#[path = "src/api_docs/render.rs"]
mod render;

use std::{env, fmt::Write as _, fs, path::Path};

const OPENAPI: &str = "../../docs/openapi.yaml";
/// Assets under `src/web_ui/assets` that the console and the docs page share
/// (one copy in the binary): constant name, file, and media type.
#[cfg(any(feature = "web-ui", feature = "api-docs"))]
const SHARED_ASSETS: [(&str, &str, &str); 3] = [
    ("APP_CSS", "app.css", "text/css; charset=utf-8"),
    (
        "DATASTAR_JS",
        "datastar.js",
        "text/javascript; charset=utf-8",
    ),
    ("ICON_SVG", "seedpipe-icon.svg", "image/svg+xml"),
];
/// The console's own scripts, under `src/web_ui/assets`.
#[cfg(feature = "web-ui")]
const WEB_ASSETS: [(&str, &str, &str); 5] = [
    ("CONSOLE_JS", "console.js", "text/javascript; charset=utf-8"),
    ("LOGIN_JS", "login.js", "text/javascript; charset=utf-8"),
    ("PLAYER_JS", "player.js", "text/javascript; charset=utf-8"),
    ("POSTERS_JS", "posters.js", "text/javascript; charset=utf-8"),
    ("PLAYER_CSS", "player.css", "text/css; charset=utf-8"),
];

fn main() {
    let out = env::var("OUT_DIR").unwrap_or_else(|_| fail("OUT_DIR is not set"));
    let out = Path::new(&out);
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed={OPENAPI}");
    let openapi = read(OPENAPI);
    let mut consts = String::new();
    precompress(
        out,
        &mut consts,
        "OPENAPI_YAML",
        "openapi.yaml",
        "application/yaml; charset=utf-8",
        &openapi,
    );
    // The shared assets, and the docs page's URL for each (the page serves
    // them itself, so it works without the console).
    #[cfg(any(feature = "web-ui", feature = "api-docs"))]
    let shared: Vec<String> = SHARED_ASSETS
        .iter()
        .map(|(name, file, media)| {
            let path = format!("src/web_ui/assets/{file}");
            println!("cargo::rerun-if-changed={path}");
            let bytes = read(&path);
            precompress(out, &mut consts, name, file, media, &bytes);
            let served = if *file == "seedpipe-icon.svg" {
                "icon.svg"
            } else {
                file
            };
            format!("/api/docs/{served}?v={:016x}", fnv1a(&bytes))
        })
        .collect();
    #[cfg(feature = "api-docs")]
    {
        println!("cargo::rerun-if-changed=src/api_docs/render.rs");
        let path = "src/api_docs/assets/try.js";
        println!("cargo::rerun-if-changed={path}");
        let bytes = read(path);
        let media = "text/javascript; charset=utf-8";
        precompress(out, &mut consts, "TRY_JS", "try.js", media, &bytes);
        let js = format!("/api/docs/try.js?v={:016x}", fnv1a(&bytes));
        let urls = render::Urls {
            css: &shared[0],
            datastar: &shared[1],
            icon: &shared[2],
            js: &js,
        };
        println!("cargo::rerun-if-changed=src/api_docs/assets/page.html");
        let spec: serde_json::Value = yaml_serde::from_slice(&openapi)
            .unwrap_or_else(|e| fail(&format!("docs/openapi.yaml does not parse: {e}")));
        let page = render::render(&spec, &urls);
        let forms = page.matches("<form data-try ").count();
        if forms != render::operation_count(&spec) {
            fail("the docs page lacks a Try-it form for some operation");
        }
        precompress(
            out,
            &mut consts,
            "DOCS_HTML",
            "docs.html",
            "text/html; charset=utf-8",
            page.as_bytes(),
        );
    }
    #[cfg(feature = "lampa")]
    {
        // The plugin shows the version of the server it came from.
        const PLACEHOLDER: &str = "'@SEEDPIPE_VERSION@'";
        let path = "../../integrations/lampa/seedpipe.js";
        println!("cargo::rerun-if-changed={path}");
        let source =
            String::from_utf8(read(path)).unwrap_or_else(|_| fail("seedpipe.js is not UTF-8"));
        if source.matches(PLACEHOLDER).count() != 1 {
            fail("seedpipe.js must hold the version placeholder exactly once");
        }
        let script = source.replace(PLACEHOLDER, &format!("'{}'", env!("CARGO_PKG_VERSION")));
        precompress(
            out,
            &mut consts,
            "LAMPA_JS",
            "seedpipe.js",
            "text/javascript; charset=utf-8",
            script.as_bytes(),
        );
    }
    #[cfg(feature = "web-ui")]
    for (name, file, media) in WEB_ASSETS {
        let path = format!("src/web_ui/assets/{file}");
        println!("cargo::rerun-if-changed={path}");
        precompress(out, &mut consts, name, file, media, &read(&path));
    }
    #[cfg(feature = "web-ui")]
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        let path = "src/web_ui/assets/hls.min.js";
        println!("cargo::rerun-if-changed={path}");
        precompress(
            out,
            &mut consts,
            "HLS_MIN_JS",
            "hls.min.js",
            "text/javascript; charset=utf-8",
            &read(path),
        );
    }
    write(&out.join("assets.rs"), consts.as_bytes());
}

/// Write `bytes` gzipped to `$OUT_DIR/{file}.gz` and a
/// `Precompressed` constant `name` for it to `consts`.
fn precompress(out: &Path, consts: &mut String, name: &str, file: &str, media: &str, bytes: &[u8]) {
    write(&out.join(format!("{file}.gz")), &gzip(bytes));
    let _ = writeln!(
        consts,
        "/// `{file}`, gzipped at build time.\n\
         pub(crate) const {name}: crate::precompressed::Precompressed = crate::precompressed::Precompressed {{\n    \
             gz: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{file}.gz\")),\n    \
             len: {len},\n    \
             tag: \"{tag:016x}\",\n    \
             media: \"{media}\",\n\
         }};",
        len = bytes.len(),
        tag = fnv1a(bytes),
    );
}

/// A gzip member (RFC 1952) of `data`: no name, no mtime, so the output
/// depends only on the input.
fn gzip(data: &[u8]) -> Vec<u8> {
    let deflated = miniz_oxide::deflate::compress_to_vec(data, 10);
    let mut out = Vec::with_capacity(deflated.len() + 18);
    // Magic, deflate, no flags, mtime 0, maximum compression, unknown OS.
    out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 2, 255]);
    out.extend_from_slice(&deflated);
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// 64-bit FNV-1a: the ETag and cache-busting version of an asset.
fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn read(path: &str) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|e| fail(&format!("cannot read {path}: {e}")))
}

fn write(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes)
        .unwrap_or_else(|e| fail(&format!("cannot write {}: {e}", path.display())));
}

fn fail(message: &str) -> ! {
    panic!("{message}")
}
