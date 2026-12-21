//! The `tandem-frame:` scheme (SPEC §10.7): serves the frame host for interactive untrusted HTML
//! (`html_render`, MCP Apps) from an origin that is not the app's, with its own CSP header.
//! The app's CSP (Tauri injects it into every asset it serves) would refuse the content's inline
//! scripts, and relaxing it is not an option. The frame loads sandboxed without
//! `allow-same-origin` (`apps/ui/src/lib/isolation/frame.ts`), so its origin is opaque anyway;
//! the scheme only exists so the document arrives with this header and nothing else from the
//! app. It serves one file; every other path is 404. No Tauri IPC is reachable from it: the
//! capability file grants the main window's own origin only.
//!
//! URL: `tandem-frame://localhost/frame-host.html` (macOS, iOS, Linux) or
//! `http://tandem-frame.localhost/frame-host.html` (Windows, Android).
//!
//! Shared with the phone app (`#[path]`).

use tauri::http::{Request, Response, StatusCode, header};

pub const SCHEME: &str = "tandem-frame";

const FRAME_HOST: &[u8] = include_bytes!("../../../ui/public/frame-host.html");

/// The frame host's policy: inline scripts only (the content), no network, no nested frames,
/// framed only by the app (`tauri://localhost`, `http://tauri.localhost`, the dev server).
pub const CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
img-src data: blob:; font-src data:; media-src data: blob:; connect-src 'none'; frame-src 'none'; \
worker-src 'none'; object-src 'none'; form-action 'none'; base-uri 'none'; \
frame-ancestors tauri://localhost http://tauri.localhost https://tauri.localhost http://localhost:5173";

pub fn respond(req: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let path = req.uri().path();
    let builder = Response::builder()
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::CACHE_CONTROL, "no-store");
    if req.method() != tauri::http::Method::GET || path != "/frame-host.html" {
        return builder
            .status(StatusCode::NOT_FOUND)
            .body(Vec::new())
            .unwrap_or_default();
    }
    builder
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_SECURITY_POLICY, CSP)
        .body(FRAME_HOST.to_vec())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(uri: &str) -> Response<Vec<u8>> {
        respond(&Request::get(uri).body(Vec::new()).unwrap())
    }

    #[test]
    fn serves_only_the_frame_host_with_its_policy() {
        let ok = get("tandem-frame://localhost/frame-host.html");
        assert_eq!(ok.status(), StatusCode::OK);
        let csp = ok.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.contains("connect-src 'none'"));
        assert!(csp.contains("frame-ancestors tauri://localhost"));
        assert!(!csp.contains("'self'"));
        assert!(String::from_utf8_lossy(ok.body()).contains("tandem:render"));
        for bad in [
            "tandem-frame://localhost/",
            "tandem-frame://localhost/../index.html",
            "tandem-frame://localhost/frame-host.html/x",
        ] {
            assert_eq!(get(bad).status(), StatusCode::NOT_FOUND, "{bad}");
        }
    }
}
