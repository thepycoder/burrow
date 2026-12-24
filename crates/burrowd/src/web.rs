//! The phone client (SPEC §6.10): a small dependency-free HTML/CSS/JS app in
//! `crates/burrowd/web/`, embedded in the binary and served at `/` unless
//! `--web-root` serves another build. It speaks the same WebSocket protocol
//! as the desktop UI. The page holds no data, so it needs no token; `/ws`
//! does.
//!
//! Responses carry an ETag and `Cache-Control: no-cache`: the browser
//! revalidates every load and gets a 304 while nothing changed, so an updated
//! daemon serves its new client at once. Files are gzipped once, on first
//! use, for browsers that accept it.

use std::fmt::Write;
use std::hash::{DefaultHasher, Hasher};
use std::sync::LazyLock;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use burrow_protocol::palette;

/// A JavaScript module of the client: `app.js` and what it imports.
macro_rules! js {
    ($name:literal) => {
        (
            concat!("/", $name),
            "text/javascript; charset=utf-8",
            include_bytes!(concat!("../web/", $name)),
        )
    };
}

/// The embedded files: (path, content type, bytes).
const FILES: &[(&str, &str, &[u8])] = &[
    (
        "/index.html",
        "text/html; charset=utf-8",
        include_bytes!("../web/index.html"),
    ),
    js!("app.js"),
    js!("model.js"),
    js!("conn.js"),
    js!("conv.js"),
    js!("marks.js"),
    js!("composer.js"),
    js!("drawer.js"),
    js!("navigator.js"),
    js!("tasks.js"),
    js!("context.js"),
    js!("plan.js"),
    js!("trace.js"),
    js!("images.js"),
    js!("util.js"),
    (
        "/app.css",
        "text/css; charset=utf-8",
        include_bytes!("../web/app.css"),
    ),
    (
        "/manifest.webmanifest",
        "application/manifest+json",
        include_bytes!("../web/manifest.webmanifest"),
    ),
    (
        "/icon.svg",
        "image/svg+xml",
        include_bytes!("../web/icon.svg"),
    ),
];

struct Asset {
    path: &'static str,
    mime: &'static str,
    body: Bytes,
    /// The body gzipped, when that is smaller.
    gzip: Option<Bytes>,
    /// Weak, so the plain and gzipped bodies share it.
    etag: HeaderValue,
}

static ASSETS: LazyLock<Vec<Asset>> = LazyLock::new(|| {
    FILES
        .iter()
        .map(|&(path, mime, body)| Asset::new(path, mime, Bytes::from_static(body)))
        .chain([Asset::new(
            "/palette.css",
            "text/css; charset=utf-8",
            Bytes::from(palette_css()),
        )])
        .collect()
});

impl Asset {
    fn new(path: &'static str, mime: &'static str, body: Bytes) -> Self {
        let mut h = DefaultHasher::new();
        h.write(&body);
        let etag = HeaderValue::from_str(&format!("W/\"{:016x}\"", h.finish()))
            .expect("a hex ETag is a valid header");
        let gzip = Some(gzip(&body))
            .filter(|gz| gz.len() < body.len())
            .map(Bytes::from);
        Asset {
            path,
            mime,
            body,
            gzip,
            etag,
        }
    }

    fn respond(&self, req: &HeaderMap) -> Response {
        let mut res = if not_modified(req, &self.etag) {
            StatusCode::NOT_MODIFIED.into_response()
        } else {
            match self.gzip.as_ref().filter(|_| accepts_gzip(req)) {
                Some(gz) => (
                    [
                        (header::CONTENT_TYPE, self.mime),
                        (header::CONTENT_ENCODING, "gzip"),
                    ],
                    gz.clone(),
                )
                    .into_response(),
                None => ([(header::CONTENT_TYPE, self.mime)], self.body.clone()).into_response(),
            }
        };
        let h = res.headers_mut();
        h.insert(header::ETAG, self.etag.clone());
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
        h.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        // The page's URL carries the token: never pass it on.
        h.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        res
    }
}

/// Serves an embedded file (the router's fallback when there is no
/// `--web-root`).
pub async fn asset(uri: Uri, req: HeaderMap) -> Response {
    let path = match uri.path() {
        "/" => "/index.html",
        p => p,
    };
    match ASSETS.iter().find(|a| a.path == path) {
        Some(a) => a.respond(&req),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The thread colours as CSS custom properties: `--c-<palette key>`, plus
/// `--c-pending` (running and needs-input highlights) and `--c-error`. Dark
/// values on `:root`, light ones under `:root[data-theme="light"]`.
fn palette_css() -> String {
    let mut css = String::from("/* Thread colours (burrow_protocol::palette), from burrowd. */\n");
    for (selector, dark) in [(":root", true), (":root[data-theme=\"light\"]", false)] {
        let pick = |d: u32, l: u32| if dark { d } else { l };
        let _ = writeln!(css, "{selector} {{");
        for s in palette::PALETTE {
            let _ = writeln!(css, "  --c-{}: #{:06x};", s.key, pick(s.dark, s.light));
        }
        let pending = pick(palette::PENDING_DARK, palette::PENDING_LIGHT);
        let error = pick(palette::ERROR_DARK, palette::ERROR_LIGHT);
        let _ = writeln!(
            css,
            "  --c-pending: #{pending:06x};\n  --c-error: #{error:06x};\n}}"
        );
    }
    css
}

/// The request's `If-None-Match` lists `etag` (weak comparison) or `*`.
fn not_modified(req: &HeaderMap, etag: &HeaderValue) -> bool {
    let ours = etag.to_str().unwrap_or_default().trim_start_matches("W/");
    req.get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|t| t == "*" || t.trim_start_matches("W/") == ours)
}

/// The request's `Accept-Encoding` takes gzip (with a non-zero q).
fn accepts_gzip(req: &HeaderMap) -> bool {
    req.get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|coding| {
            let mut parts = coding.split(';').map(str::trim);
            parts.next().is_some_and(|c| c.eq_ignore_ascii_case("gzip"))
                && !parts.any(|p| {
                    p.strip_prefix("q=")
                        .and_then(|q| q.parse::<f32>().ok())
                        .is_some_and(|q| q <= 0.0)
                })
        })
}

/// A gzip member (RFC 1952) holding `data`, compressed at the best level.
fn gzip(data: &[u8]) -> Vec<u8> {
    // Magic, deflate, no flags, no mtime, best compression, unknown OS.
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 2, 0xff];
    out.extend(miniz_oxide::deflate::compress_to_vec(data, 9));
    out.extend(crc32(data).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

/// CRC-32 (IEEE), bit by bit: it runs once per file, at first use.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `not_modified` and `accepts_gzip` for one request header.
    fn with(check: fn(&HeaderMap) -> bool, name: header::HeaderName, value: &'static str) -> bool {
        let mut req = HeaderMap::new();
        req.insert(name, HeaderValue::from_static(value));
        check(&req)
    }

    #[test]
    fn gzip_round_trips() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        let data = palette_css();
        let gz = gzip(data.as_bytes());
        assert!(gz.len() < data.len());
        let n = gz.len();
        let plain = miniz_oxide::inflate::decompress_to_vec(&gz[10..n - 8]).unwrap();
        assert_eq!(plain, data.as_bytes());
        assert_eq!(gz[n - 8..n - 4], crc32(data.as_bytes()).to_le_bytes());
        assert_eq!(gz[n - 4..], (data.len() as u32).to_le_bytes());
    }

    #[test]
    fn conditional_and_encoding_headers() {
        fn fresh(req: &HeaderMap) -> bool {
            not_modified(req, &HeaderValue::from_static("W/\"00ff\""))
        }
        let inm = || header::IF_NONE_MATCH;
        assert!(with(fresh, inm(), "W/\"00ff\""));
        assert!(with(fresh, inm(), "\"a\", \"00ff\""));
        assert!(with(fresh, inm(), "*"));
        assert!(!with(fresh, inm(), "\"00fe\""));
        assert!(!fresh(&HeaderMap::new()));

        let ae = || header::ACCEPT_ENCODING;
        assert!(with(accepts_gzip, ae(), "gzip, deflate, br"));
        assert!(with(accepts_gzip, ae(), "br;q=1.0, GZIP;q=0.5"));
        assert!(!with(accepts_gzip, ae(), "gzip;q=0"));
        assert!(!with(accepts_gzip, ae(), "br, identity"));
        assert!(!accepts_gzip(&HeaderMap::new()));
    }

    /// Every module a script imports (`from "./x.js"`) is embedded: a
    /// missing one would leave the page blank.
    #[test]
    fn imported_modules_are_embedded() {
        let served = |p: &str| FILES.iter().any(|(path, ..)| *path == p);
        for (path, mime, body) in FILES.iter().filter(|f| f.1.starts_with("text/javascript")) {
            let src = std::str::from_utf8(body).unwrap();
            for import in src.split("from \"./").skip(1) {
                let name = import.split('"').next().unwrap();
                assert!(served(&format!("/{name}")), "{path} imports {name}");
            }
            assert_eq!(*mime, "text/javascript; charset=utf-8");
        }
        assert!(served("/app.js") && served("/index.html"));
    }

    #[test]
    fn palette_has_both_themes() {
        let css = palette_css();
        let (dark, light) = css.split_once(":root[data-theme=\"light\"]").unwrap();
        for s in palette::PALETTE {
            assert!(dark.contains(&format!("--c-{}: #{:06x};", s.key, s.dark)));
            assert!(light.contains(&format!("--c-{}: #{:06x};", s.key, s.light)));
        }
        assert!(dark.contains("--c-pending: #8a8f98;") && light.contains("--c-error: #c93c37;"));
    }
}
