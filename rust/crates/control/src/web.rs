//! Static console hosting and the root route.
//!
//! Port of `src/app.ts`: without `TOOLHOME_WEB_DIR` the root answers with a JSON
//! banner; with it, `/assets/*` and any non-API path serve the built console, a
//! directory-less path falls back to `index.html` only when the client asks for
//! HTML, and everything else stays a plain-text 404.

use std::path::{Component, Path, PathBuf};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::{AppState, not_found};

/// Paths owned by an API or protocol surface; the console never shadows them.
const RESERVED: [&str; 5] = ["/api", "/mcp", "/cli", "/manage", "/oauth"];

fn is_reserved(path: &str) -> bool {
    if path == "/healthz" || path == "/readyz" {
        return true;
    }
    RESERVED
        .iter()
        .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")))
}

/// `GET /` — the console's entry document when one is configured, otherwise the
/// JSON banner the TypeScript server returns.
pub async fn index(State(state): State<AppState>) -> Response {
    if let Some(web_dir) = &state.config.web_dir {
        // A configured console that is missing its entry document is a 404, not
        // a silent fallback to the API banner.
        return match static_file(web_dir, "index.html").await {
            Some(response) => response,
            None => not_found().await,
        };
    }
    axum::Json(serde_json::json!({
        "name": "ToolHome",
        "version": env!("CARGO_PKG_VERSION"),
        "message": "ToolHome is running. Manage it with the toolhome CLI.",
        "endpoints": {
            "mcp": "/mcp",
            "controlApi": "/api/v1",
            "openapi": "/api/v1/openapi.json",
        },
    }))
    .into_response()
}

/// Catch-all for unmatched paths: serves the console, or the plain-text 404.
pub async fn fallback(State(state): State<AppState>, request: Request) -> Response {
    let path = request.uri().path().to_string();
    if request.method() != Method::GET || is_reserved(&path) {
        return not_found().await;
    }
    let Some(web_dir) = state.config.web_dir.clone() else {
        return not_found().await;
    };
    // A navigation asks for HTML and gets the single-page shell; an asset
    // request gets the file it names, or a 404.
    let wants_html = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"));
    let target = if wants_html {
        "index.html"
    } else {
        path.trim_start_matches('/')
    };
    match static_file(&web_dir, target).await {
        Some(response) => response,
        None => not_found().await,
    }
}

/// Reads one file from the console directory, refusing anything that escapes it.
async fn static_file(root: &Path, relative: &str) -> Option<Response> {
    let candidate = safe_join(root, relative)?;
    let canonical_root = tokio::fs::canonicalize(root).await.ok()?;
    let canonical = tokio::fs::canonicalize(&candidate).await.ok()?;
    if !canonical.starts_with(&canonical_root) {
        return None;
    }
    let metadata = tokio::fs::metadata(&canonical).await.ok()?;
    if !metadata.is_file() {
        return None;
    }
    let bytes = tokio::fs::read(&canonical).await.ok()?;
    let mime = mime_guess::from_path(&canonical).first_or_octet_stream();
    let mut response = (StatusCode::OK, Body::from(bytes.clone())).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_str(mime.as_ref()).ok()?,
    );
    headers.insert(
        header::CONTENT_LENGTH,
        axum::http::HeaderValue::from_str(&bytes.len().to_string()).ok()?,
    );
    Some(response)
}

/// Joins a URL path onto the console root, rejecting traversal and absolute
/// segments before the filesystem is touched.
pub fn safe_join(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = PathBuf::from(root);
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(segment) => path.push(segment),
            Component::CurDir => {}
            // RootDir, ParentDir and Windows prefixes never belong in a URL path.
            _ => return None,
        }
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traversal_segments_are_refused_before_the_filesystem() {
        let root = Path::new("/srv/console");
        assert!(safe_join(root, "assets/app.js").is_some());
        assert!(safe_join(root, "./assets/app.js").is_some());
        assert!(safe_join(root, "../etc/passwd").is_none());
        assert!(safe_join(root, "assets/../../etc/passwd").is_none());
        assert!(safe_join(root, "/etc/passwd").is_none());
    }

    #[test]
    fn api_surfaces_are_never_shadowed_by_the_console() {
        for path in [
            "/api",
            "/api/v1/servers",
            "/mcp",
            "/mcp/fixture",
            "/cli/tool/exec",
            "/manage/mcp",
            "/oauth/token",
            "/healthz",
            "/readyz",
        ] {
            assert!(is_reserved(path), "{path} must stay reserved");
        }
        assert!(!is_reserved("/"));
        assert!(!is_reserved("/dashboard"));
        assert!(!is_reserved("/assets/app.js"));
    }
}
