//! Fixed public assets only. The embedded directory is never a URL fallback.
use axum::{
    Router,
    body::Bytes,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use flate2::read::GzDecoder;
use rust_embed::RustEmbed;
use std::io::Read;

#[derive(RustEmbed)]
#[folder = "../../web/public/"]
struct Web;

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; media-src 'self' blob:; worker-src 'self'; manifest-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

pub(crate) fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    let mut routes = Router::new();
    for (path, name, mime) in [
        ("/", "index.html", "text/html; charset=utf-8"),
        ("/live.js", "live.js.gz", "text/javascript"),
        ("/live.css", "live.css.gz", "text/css"),
        ("/sw.js", "sw.js", "text/javascript"),
        (
            "/app.webmanifest",
            "app.webmanifest",
            "application/manifest+json",
        ),
        ("/icon-192.png", "icon-192.png", "image/png"),
        ("/icon-512.png", "icon-512.png", "image/png"),
    ] {
        routes = routes.route(
            path,
            get(move |headers: HeaderMap| async move { asset(name, mime, &headers) }),
        );
    }
    routes
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    // Send identity for qualified/ambiguous entries, in particular gzip;q=0.
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|line| line.split(','))
        .any(|item| item.trim().eq_ignore_ascii_case("gzip"))
}

fn asset(name: &str, mime: &'static str, headers: &HeaderMap) -> Result<Response, StatusCode> {
    let file = Web::get(name).ok_or(StatusCode::NOT_FOUND)?;
    let mut data = Bytes::from_owner(file.data);
    let mut encoding = "identity";
    if name.ends_with(".gz") {
        if accepts_gzip(headers) {
            encoding = "gzip";
        } else {
            let mut out = Vec::new();
            GzDecoder::new(data.as_ref())
                .read_to_end(&mut out)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            data = out.into();
        }
    }
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::CONTENT_ENCODING, encoding),
            (header::VARY, "Accept-Encoding"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::CONTENT_SECURITY_POLICY, CSP),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        data,
    )
        .into_response())
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    // @REQ-UI-003
    #[tokio::test]
    async fn embedded_bundles_negotiate_gzip_without_changing_content() {
        for file in ["live.js.gz", "live.css.gz"] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::ACCEPT_ENCODING,
                "br, GZip, deflate".parse().expect("header"),
            );
            let compressed = asset(file, "text/plain", &headers).expect("asset");
            assert_eq!(compressed.headers()[header::CONTENT_ENCODING], "gzip");
            assert_eq!(compressed.headers()[header::VARY], "Accept-Encoding");
            let bytes = to_bytes(compressed.into_body(), 1_000_000)
                .await
                .expect("body");
            let mut expected = Vec::new();
            GzDecoder::new(bytes.as_ref())
                .read_to_end(&mut expected)
                .expect("gzip");
            assert!(!expected.is_empty());
            headers.insert(
                header::ACCEPT_ENCODING,
                "br, gzip;q=0".parse().expect("header"),
            );
            let plain = asset(file, "text/plain", &headers).expect("identity");
            assert_eq!(plain.headers()[header::CONTENT_ENCODING], "identity");
            assert_eq!(
                to_bytes(plain.into_body(), 1_000_000).await.expect("body"),
                expected
            );
        }
    }
}
