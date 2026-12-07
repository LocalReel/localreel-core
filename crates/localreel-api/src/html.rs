//! HTML documents and the CSP nonce they carry.
//!
//! The UI is a client-side app, but several of the component libraries it uses
//! insert `<style>` elements while it runs (scroll locking, toasts, overlays).
//! A `style-src 'self'` policy blocks those, and widening it to `'unsafe-inline'`
//! would also allow an injected style attribute. A per-document nonce allows
//! exactly the styles this document's own code created.
//!
//! The web build therefore leaves [`NONCE_PLACEHOLDER`] where a nonce belongs
//! (on every `<script>`, `<link>` and `<style>` tag and on the `csp-nonce` meta
//! tag), and every HTML response swaps it for a nonce minted for that request.
//! The nonce reaches the policy through [`CSP_NONCE_HEADER`], which
//! [`crate::guard::security_headers`] folds into `style-src` and removes.
//!
//! HTML responses are `no-store`: a cached document would replay a nonce the
//! next response no longer honours.

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine as _;

use crate::guard::CSP_NONCE_HEADER;

/// The token `localreel-web` writes into `index.html`, produced by Vite's
/// `html.cspNonce` option.
pub const NONCE_PLACEHOLDER: &str = "__CSP_NONCE__";

/// Length of the random part. 128 bits is what a nonce needs to be
/// unguessable for the lifetime of one document.
const NONCE_BYTES: usize = 16;

/// A fresh nonce: 128 bits from the operating system, base64url encoded so it
/// is safe inside both an HTML attribute and a CSP header without escaping.
pub fn new_nonce() -> String {
    let mut bytes = [0_u8; NONCE_BYTES];
    getrandom::getrandom(&mut bytes).expect("the operating system random source is unavailable");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// An HTML document response with its own nonce and `no-store`.
pub fn document(markup: &str) -> Response {
    document_with(markup, &new_nonce())
}

/// The same for the embedded `index.html`, which lives in the binary as bytes.
pub fn document_bytes(markup: &[u8]) -> Response {
    document(&String::from_utf8_lossy(markup))
}

fn document_with(markup: &str, nonce: &str) -> Response {
    let mut response = Response::new(Body::from(markup.replace(NONCE_PLACEHOLDER, nonce)));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        CSP_NONCE_HEADER,
        HeaderValue::try_from(nonce).expect("a base64 nonce is a valid header value"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn render(response: Response) -> (String, axum::http::HeaderMap) {
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (String::from_utf8(bytes.to_vec()).unwrap(), parts.headers)
    }

    #[tokio::test]
    async fn every_placeholder_becomes_the_same_nonce() {
        let markup = "<meta property=\"csp-nonce\" nonce=\"__CSP_NONCE__\">\
                      <link rel=\"stylesheet\" nonce=\"__CSP_NONCE__\" href=\"/a.css\">\
                      <script nonce=\"__CSP_NONCE__\" src=\"/a.js\"></script>";
        let response = document(markup);
        let nonce = response
            .headers()
            .get(CSP_NONCE_HEADER)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let (rendered, _) = render(response).await;
        assert!(!rendered.contains(NONCE_PLACEHOLDER));
        assert_eq!(rendered.matches(&nonce).count(), 3);
        assert_eq!(nonce.len(), 22, "16 bytes base64url, unpadded");
        assert!(nonce
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn each_document_gets_its_own_nonce() {
        assert_ne!(new_nonce(), new_nonce());
    }

    #[tokio::test]
    async fn documents_are_not_cacheable() {
        let (_, headers) = render(document("<html></html>")).await;
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(
            headers.get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
    }

    #[tokio::test]
    async fn a_document_without_a_placeholder_still_announces_its_nonce() {
        // The placeholder page and any HTML built before the web build learned
        // to emit the placeholder take this path.
        let (rendered, headers) = render(document("<html><body>ok</body></html>")).await;
        assert!(rendered.contains("ok"));
        assert!(headers.get(CSP_NONCE_HEADER).is_some());
    }

    #[test]
    fn the_nonce_reaches_the_policy_without_widening_scripts() {
        let nonce = new_nonce();
        let policy = crate::guard::policy_for(Some(&nonce))
            .to_str()
            .unwrap()
            .to_owned();
        assert!(policy.contains(&format!("style-src 'self' 'nonce-{nonce}'")));
        assert!(policy.contains("script-src 'self';"));
        assert!(!policy.contains("unsafe-inline"));
        assert!(!policy.contains("unsafe-eval"));
    }

    #[test]
    fn a_response_without_a_nonce_keeps_the_narrow_policy() {
        let policy = crate::guard::policy_for(None).to_str().unwrap().to_owned();
        assert!(policy.contains("style-src 'self';"));
        assert!(!policy.contains("nonce-"));
    }
}
