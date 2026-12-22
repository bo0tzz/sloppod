//! The UI's `Content-Security-Policy`, a second line behind the markdown sanitizer (`ui/src/lib/markdown.ts`): what an
//! agent writes is rendered in the user's browser, so the page itself refuses remote images, other origins' scripts,
//! forms that post elsewhere and framing, even if a tag slips through.
//!
//! Scripts are allowed by hash rather than `'unsafe-inline'`. The built `index.html` has inline scripts (the theme
//! class and SvelteKit's bootstrap) whose content changes with each build, so the hashes are read from the file being
//! served. Styles need `'unsafe-inline'`: the component library and Svelte write `style` attributes.
//!
//! WebAssembly compiles under `'wasm-unsafe-eval'`, which allows that and no `eval` of scripts: the sealers' browser
//! modules are WebAssembly (ADR 36). A file built with a gzipped copy beside it (`sops.wasm.gz`) is served that way
//! to a browser that takes it.

use std::path::Path;

use axum::Router;
use axum::http::header::{CONTENT_SECURITY_POLICY, HeaderValue};
use axum::middleware::map_response;
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};
use tower_http::services::{ServeDir, ServeFile};

/// The UI's static files, every response carrying the policy.
pub fn ui(dir: &Path, preview_domain: Option<&str>) -> Router {
    let policy = HeaderValue::from_str(&policy(
        &std::fs::read_to_string(dir.join("index.html")).unwrap_or_default(),
        preview_domain,
    ))
    .expect("the policy is ASCII");
    // Only page routes fall back to `index.html`. In a rolling deploy a page asks the replicas for its build's chunks,
    // and one from the other build answered with `index.html` fails as a module and lands on SvelteKit's error page;
    // a 404 fails as an import, which the page reloads for (`ui/src/app.html`).
    let assets = ServeDir::new(dir.join("_app")).precompressed_gzip();
    let files = ServeDir::new(dir)
        .precompressed_gzip()
        .fallback(ServeFile::new(dir.join("index.html")));
    Router::new()
        .nest_service("/_app", assets)
        .fallback_service(files)
        .layer(map_response(move |mut response: Response| {
            let policy = policy.clone();
            async move {
                response
                    .headers_mut()
                    .insert(CONTENT_SECURITY_POLICY, policy);
                response
            }
        }))
}

fn policy(index_html: &str, preview_domain: Option<&str>) -> String {
    let hashes: String = inline_scripts(index_html)
        .map(|script| format!(" 'sha256-{}'", STANDARD.encode(Sha256::digest(script))))
        .collect();
    // Previews are framed from their own hosts (ADR 34); `'self'` is for the Mermaid frame.
    let frames = preview_domain
        .map(|domain| format!("; frame-src 'self' https://*.{domain}"))
        .unwrap_or_default();
    format!(
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'{hashes}; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob:; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; \
         base-uri 'self'; object-src 'none'{frames}"
    )
}

/// The contents of the `<script>` elements without a `src`, exactly as the browser hashes them.
fn inline_scripts(html: &str) -> impl Iterator<Item = &str> {
    html.split("<script").skip(1).filter_map(|rest| {
        let (attributes, rest) = rest.split_once('>')?;
        if attributes.contains("src=") {
            return None;
        }
        rest.split_once("</script>").map(|(body, _)| body)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_scripts_are_allowed_by_hash() {
        let html = "<script>a()</script><script src=\"/x.js\"></script><script type=\"module\">b()</script>";
        let policy = policy(html, None);
        let hash = |s: &str| format!("'sha256-{}'", STANDARD.encode(Sha256::digest(s)));
        assert!(policy.contains(&hash("a()")));
        assert!(policy.contains(&hash("b()")));
        assert_eq!(policy.matches("sha256-").count(), 2);
        assert!(!policy.contains("frame-src"));
    }

    #[test]
    fn previews_may_be_framed_only_when_they_are_on() {
        let policy = policy("", Some("preview.sloppod.example"));
        assert!(
            policy.contains("frame-src 'self' https://*.preview.sloppod.example"),
            "{policy}"
        );
        assert!(!policy.contains("script-src 'self' 'unsafe-inline'"));
    }

    #[tokio::test]
    async fn ui_responses_carry_the_policy() {
        let dir = std::env::temp_dir().join(format!("sloppod-csp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), "<script>boot()</script>").unwrap();
        std::fs::write(dir.join("icon.svg"), "<svg/>").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = ui(&dir, None);
        tokio::spawn(async move { axum::serve(listener, app).await });
        // A file, a route the single page app handles, and a missing file all fall to the same policy.
        for path in ["/icon.svg", "/sessions/abc", "/"] {
            let response = reqwest::get(format!("http://{addr}{path}")).await.unwrap();
            let csp = response
                .headers()
                .get("content-security-policy")
                .unwrap_or_else(|| panic!("{path} has no policy"))
                .to_str()
                .unwrap();
            assert!(csp.contains("img-src 'self' data: blob:"), "{csp}");
            assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
            assert!(csp.contains("sha256-"), "{csp}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_missing_build_file_is_not_found_rather_than_the_page() {
        let dir = std::env::temp_dir().join(format!("sloppod-ui-files-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("_app/immutable")).unwrap();
        std::fs::write(dir.join("index.html"), "<p>page</p>").unwrap();
        std::fs::write(dir.join("_app/immutable/here.js"), "export {}").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = ui(&dir, None);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let get = |path: &str| reqwest::get(format!("http://{addr}{path}"));

        let missing = get("/_app/immutable/gone.js").await.unwrap();
        assert_eq!(missing.status(), 404);
        assert!(missing.headers().contains_key("content-security-policy"));
        assert!(!missing.text().await.unwrap().contains("page"));

        let present = get("/_app/immutable/here.js").await.unwrap();
        assert_eq!(present.status(), 200);
        assert_eq!(present.text().await.unwrap(), "export {}");

        let route = get("/sessions/abc").await.unwrap();
        assert_eq!(route.status(), 200);
        assert_eq!(route.text().await.unwrap(), "<p>page</p>");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
