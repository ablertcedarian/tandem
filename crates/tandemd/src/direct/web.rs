//! The phone web app (`network.web.*`): while direct connections are on, the daemon also
//! serves the static UI bundle in `<home>/web` over plain HTTP on the same addresses, so a
//! phone on the tailnet opens `http://<address>:<port>/` in its browser, pairs, and connects
//! back over the direct listener. Only files are served; nothing here reads daemon state, and
//! the app still has to pair (Noise against the daemon key the pairing link pins) before it
//! can do anything. Missing files under a path without an extension get `index.html` (the
//! app's client-side routes: `/join`, `/e/<env>/t/<thread>`).

use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode, Uri, header};

/// Settings of the web app: the port, or `None` when it is off.
pub async fn port(daemon: &crate::daemon::Daemon) -> Option<u16> {
    let settings = daemon
        .store()
        .settings(tandem_proto::SettingsScope::Daemon)
        .await
        .ok()?;
    let on = settings
        .get("network.web.enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if !on {
        return None;
    }
    let p = settings
        .get("network.web.port")
        .and_then(|v| v.as_str())
        .unwrap_or("47822");
    p.trim().parse().ok().filter(|p| *p != 0)
}

/// `<home>/web`, when it holds an `index.html`.
pub fn root(daemon: &crate::daemon::Daemon) -> Option<PathBuf> {
    let dir = daemon.home()?.root.join("web");
    dir.join("index.html").is_file().then_some(dir)
}

/// The file a request path names under `root`, or `None` for anything that could leave it
/// (`..`, absolute parts, backslashes, hidden files).
fn resolve(root: &Path, path: &str) -> Option<PathBuf> {
    let rel = path.trim_start_matches('/');
    if rel.contains('\\') || rel.contains('\0') {
        return None;
    }
    let mut out = root.to_path_buf();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(s) if !s.to_string_lossy().starts_with('.') => out.push(s),
            _ => return None,
        }
    }
    Some(out)
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "wasm" => "application/wasm",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "webmanifest" => "application/manifest+json",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// A validator from size and modification time: reloads revalidate instead of downloading
/// the bundle (the 1.6 MB transport) again.
fn etag(meta: &std::fs::Metadata) -> String {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    format!("\"{:x}-{:x}\"", meta.len(), mtime)
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|e| e.trim().split(';').next() == Some("gzip"))
}

/// The web app's frame host (`apps/ui/public/frame-host.html`).
const FRAME_HOST: &str = "frame-host.html";

/// Its policy: inline scripts only, no network, no nested frames, framed by this origin only
/// (the same policy the desktop serves on `tandem-frame:` and the guest web's CDN sets).
const FRAME_HOST_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
img-src data: blob:; font-src data:; media-src data: blob:; connect-src 'none'; frame-src 'none'; \
worker-src 'none'; object-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'";

async fn serve_path(root: &Path, uri: &Uri, headers: &HeaderMap) -> Response<Body> {
    let status = |code: StatusCode| {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = code;
        r
    };
    let Some(mut file) = resolve(root, uri.path()) else {
        return status(StatusCode::NOT_FOUND);
    };
    if file == root || file.is_dir() {
        file = root.join("index.html");
    } else if !file.is_file() {
        // Client-side routes have no extension; a missing asset is a real 404.
        if file.extension().is_some() {
            return status(StatusCode::NOT_FOUND);
        }
        file = root.join("index.html");
    }
    // A precompressed `<file>.gz` next to the file (the deploy writes them) when the client
    // takes gzip.
    let gz = {
        let mut name = file.as_os_str().to_owned();
        name.push(".gz");
        PathBuf::from(name)
    };
    let gzip = accepts_gzip(headers) && gz.is_file();
    let body_path = if gzip { &gz } else { &file };
    let Ok(meta) = tokio::fs::metadata(body_path).await else {
        return status(StatusCode::NOT_FOUND);
    };
    let tag = etag(&meta);
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == tag));
    let mut r = if fresh {
        status(StatusCode::NOT_MODIFIED)
    } else {
        let Ok(bytes) = tokio::fs::read(body_path).await else {
            return status(StatusCode::NOT_FOUND);
        };
        Response::new(Body::from(bytes))
    };
    let h = r.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&tag) {
        h.insert(header::ETAG, v);
    }
    h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    if gzip {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(&file)),
    );
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    if file == root.join(FRAME_HOST) {
        // The frame host for interactive untrusted HTML (SPEC §10.7, artifacts): framed by the
        // app (sandboxed, opaque origin) and under its own policy, never the app's.
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(FRAME_HOST_CSP),
        );
    } else {
        h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    }
    // Hashed assets never change, nor does the WASM transport under the content hash the page
    // asks for it with (`?v=`); the page itself is checked on every load so a new bundle shows
    // up after a deploy.
    let under = |dir: &str| file.starts_with(root.join(dir));
    let versioned = uri.query().is_some_and(|q| q.starts_with("v="));
    let immutable = under("assets") || (under("wasm") && versioned);
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        }),
    );
    r
}

/// Sockets still being sorted (first bytes not yet read) at once; more are closed.
const MAX_SORTING: usize = 64;

/// The web port's sockets after sorting: everything that is not a `/v1/connect` upgrade.
struct Sorted {
    rx: tokio::sync::mpsc::Receiver<(tokio::net::TcpStream, SocketAddr)>,
    local: SocketAddr,
}

impl axum::serve::Listener for Sorted {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(x) => x,
            // The accept loop is gone (the task is being aborted): wait for the abort.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local)
    }
}

/// Whether a socket's first bytes are the direct listener's upgrade (`GET /v1/connect`).
fn is_connect(head: &[u8]) -> bool {
    let want = format!("GET {}", tandem_proto::relay::CONNECT_PATH);
    head.starts_with(want.as_bytes()) && matches!(head.get(want.len()), Some(b'?' | b' '))
}

/// The page's own daemon (`/tandem-web.json`): the app adds its origin as the first route
/// when a link or enrollment is for this daemon, so it connects over the origin it was loaded
/// from (browsers may refuse a plain-http page's connections to other ports or hosts).
fn about(daemon_id: &str) -> Response<Body> {
    let body = serde_json::json!({ "daemon_id": daemon_id }).to_string();
    let mut r = Response::new(Body::from(body));
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    r
}

/// Serves `root` on `listener` until the task is aborted. `/v1/connect` upgrades go to the
/// direct listener's accept path (same pre-auth limits, same handshake).
pub async fn serve(
    daemon: crate::daemon::Daemon,
    state: std::sync::Arc<super::DirectState>,
    limits: std::sync::Arc<super::listener::Limits>,
    listener: tokio::net::TcpListener,
    root: PathBuf,
    unbound: tokio::sync::watch::Receiver<()>,
) {
    let local = match listener.local_addr() {
        Ok(a) => a,
        Err(_) => return,
    };
    let (tx, rx) = tokio::sync::mpsc::channel(MAX_SORTING);
    let sorting = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_SORTING));
    let daemon_id = daemon.config().daemon_id.clone();
    let sorter = async move {
        loop {
            let (tcp, peer) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            };
            let Ok(slot) = sorting.clone().try_acquire_owned() else {
                continue;
            };
            let (tx, daemon, state, limits, unbound) = (
                tx.clone(),
                daemon.clone(),
                state.clone(),
                limits.clone(),
                unbound.clone(),
            );
            tokio::spawn(async move {
                let mut head = [0u8; 24];
                let deadline = tokio::time::Instant::now() + super::listener::OPEN_TIMEOUT;
                // Wait until enough of the request line is here to tell (or it ends).
                let n = loop {
                    let n = match tokio::time::timeout_at(deadline, tcp.peek(&mut head)).await {
                        Ok(Ok(n)) => n,
                        _ => return,
                    };
                    if n == 0 || n == head.len() || head[..n].contains(&b'\n') {
                        break n;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                };
                drop(slot);
                if is_connect(&head[..n]) {
                    super::listener::spawn_peer(&daemon, &state, &limits, tcp, peer, &unbound);
                } else {
                    let _ = tx.send((tcp, peer)).await;
                }
            });
        }
    };
    let app = Router::new()
        .route(
            "/tandem-web.json",
            axum::routing::get(move || {
                let id = daemon_id.clone();
                async move { about(&id) }
            }),
        )
        .fallback(move |uri: Uri, headers: HeaderMap| {
            let root = root.clone();
            async move { serve_path(&root, &uri, &headers).await }
        });
    let server = async move {
        if let Err(e) = axum::serve(Sorted { rx, local }, app).await {
            tracing::warn!(error = %e, "phone web app server stopped");
        }
    };
    tokio::join!(sorter, server);
}

/// `http://<host>:<port>` for a bound address (IPv6 in brackets).
pub fn url(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(a) => format!("http://{}:{}", a.ip(), a.port()),
        SocketAddr::V6(a) => format!("http://[{}]:{}", a.ip(), a.port()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_upgrades_are_told_apart() {
        assert!(is_connect(b"GET /v1/connect?d=0H6P HTTP/1.1"));
        assert!(is_connect(b"GET /v1/connect HTTP/1.1"));
        assert!(!is_connect(b"GET /v1/connectx HTTP/1.1"));
        assert!(!is_connect(b"GET / HTTP/1.1"));
        assert!(!is_connect(b"POST /v1/connect HTTP/1.1"));
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let root = Path::new("/srv/web");
        assert_eq!(resolve(root, "/").unwrap(), root);
        assert_eq!(
            resolve(root, "/assets/a.js").unwrap(),
            root.join("assets/a.js")
        );
        assert_eq!(resolve(root, "/join").unwrap(), root.join("join"));
        assert!(resolve(root, "/../etc/passwd").is_none());
        assert!(resolve(root, "/assets/../../x").is_none());
        assert!(resolve(root, "/.env").is_none());
        assert!(resolve(root, "/a\\..\\b").is_none());
    }

    #[tokio::test]
    async fn serves_files_and_falls_back_to_the_app() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<html>app</html>").unwrap();
        std::fs::create_dir(dir.path().join("assets")).unwrap();
        std::fs::write(dir.path().join("assets/x.js"), "1").unwrap();
        let get = |p: &str| {
            let root = dir.path().to_path_buf();
            let uri: Uri = p.parse().unwrap();
            async move { serve_path(&root, &uri, &HeaderMap::new()).await }
        };
        let r = get("/join").await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        let r = get("/assets/x.js").await;
        assert_eq!(
            r.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        std::fs::create_dir(dir.path().join("wasm")).unwrap();
        std::fs::write(dir.path().join("wasm/t.wasm"), "w").unwrap();
        for (path, want) in [
            ("/wasm/t.wasm?v=abc", "public, max-age=31536000, immutable"),
            ("/wasm/t.wasm", "no-cache"),
            ("/join?v=abc", "no-cache"),
        ] {
            assert_eq!(get(path).await.headers()[header::CACHE_CONTROL], want);
        }
        assert_eq!(
            get("/assets/missing.js").await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(get("/../secret").await.status(), StatusCode::NOT_FOUND);

        // Revalidation and precompressed files.
        let tag = r.headers()[header::ETAG].clone();
        let mut h = HeaderMap::new();
        h.insert(header::IF_NONE_MATCH, tag);
        let uri: Uri = "/assets/x.js".parse().unwrap();
        let r = serve_path(dir.path(), &uri, &h).await;
        assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
        std::fs::write(dir.path().join("assets/x.js.gz"), "gz").unwrap();
        let mut h = HeaderMap::new();
        h.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, gzip;q=1"),
        );
        let r = serve_path(dir.path(), &uri, &h).await;
        assert_eq!(r.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        let r = serve_path(dir.path(), &uri, &HeaderMap::new()).await;
        assert!(r.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(r.headers()["x-frame-options"], "DENY");
    }

    #[tokio::test]
    async fn frame_host_gets_its_own_policy_and_may_be_framed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<html>app</html>").unwrap();
        std::fs::write(dir.path().join(FRAME_HOST), "<script>1</script>").unwrap();
        let uri: Uri = "/frame-host.html".parse().unwrap();
        let r = serve_path(dir.path(), &uri, &HeaderMap::new()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers().get("x-frame-options").is_none());
        let csp = r.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.contains("connect-src 'none'"));
        assert!(csp.ends_with("frame-ancestors 'self'"));
        let app: Uri = "/".parse().unwrap();
        let r = serve_path(dir.path(), &app, &HeaderMap::new()).await;
        assert_eq!(r.headers()["x-frame-options"], "DENY");
        assert!(r.headers().get(header::CONTENT_SECURITY_POLICY).is_none());
    }
}
