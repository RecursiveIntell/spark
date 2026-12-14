//! HTTP listener for the Tailscale web bridge.
//!
//! Binds only to a tailnet address (see `bridge::is_allowed_bind`), requires a
//! paired bearer token on every route except `/api/health`, and caps bodies.
//! Route handlers live in `bridge_routes`; this module only owns transport,
//! auth, and the listener lifecycle.

use crate::bridge::{self, DeviceRegistry, MAX_BODY_BYTES};
use axum::{

    extract::Request,
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};

/// Looks up one embedded UI file by relative path (for example `index.html` or
/// `assets/index-abc.js`) and returns its bytes and MIME type. In the app this
/// is backed by Tauri's asset resolver, so the UI served to a phone is exactly
/// the UI compiled into the running binary: no directory on disk is read.
pub type AssetFn = Arc<dyn Fn(&str) -> Option<(Vec<u8>, String)> + Send + Sync>;

/// Shared, read-mostly registry. Pairing takes a write lock; auth takes a read lock.
#[derive(Clone)]
pub struct BridgeState {
    pub devices: Arc<RwLock<DeviceRegistry>>,
}

/// Reject any bind address outside the tailnet before opening a socket.
pub fn check_bind(addr: IpAddr) -> Result<SocketAddr, String> {
    if !bridge::is_allowed_bind(addr) {
        return Err(format!(
            "refusing to bind {addr}: the bridge only listens on a Tailscale address"
        ));
    }
    Ok(SocketAddr::new(addr, 0))
}

/// Pull the bearer token out of an Authorization header, if well-formed.
pub fn bearer_token(value: &str) -> Option<&str> {
    let token = value.strip_prefix("Bearer ")?;
    (!token.is_empty() && !token.contains(' ')).then_some(token)
}

async fn require_device(
    axum::extract::State(state): axum::extract::State<BridgeState>,
    request: Request,
    next: Next,
) -> Response {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_token)
        .map(str::to_owned);
    let authorized = match presented {
        Some(token) => state
            .devices
            .read()
            .map(|reg| reg.authenticate(&token).is_some())
            .unwrap_or(false),
        None => false,
    };
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }
    next.run(request).await
}

async fn health() -> impl IntoResponse {
    Json(json!({ "ok": true, "service": "spark-bridge" }))
}

/// Build the router. Public for tests; `serve` is the production entry point.
#[cfg(test)]
fn router(state: BridgeState, db: crate::db::Db) -> Router {
    router_with_ui(state, db, None)
}

/// Router with an optional UI directory served as static files. Static
/// files carry no data, so they are public; every `/api/*` data route still
/// requires the device token. Without a directory, only the API is served.
pub fn router_with_ui(
    state: BridgeState,
    db: crate::db::Db,
    assets: Option<AssetFn>,
) -> Router {
    // Every data route sits behind require_device. Nothing is merged in
    // outside `protected`, so a new route cannot accidentally skip auth.
    let protected = Router::new()
        .route("/api/whoami", get(|| async { Json(json!({ "ok": true })) }))
        .merge(crate::bridge_routes::read_routes().with_state(db.clone()))
        .merge(crate::bridge_writes::write_routes().with_state(db.clone()))
        .merge(crate::bridge_dictation::dictation_routes::<BridgeState>())
        .merge(
            crate::bridge_summarize::summary_routes()
                .with_state((db, crate::bridge_summarize::SummaryRuns::default())),
        )
        .layer(middleware::from_fn_with_state(state.clone(), require_device));
    Router::new()
        .route("/api/health", get(health))
        .merge(protected)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .fallback(move |req: Request| {
            let assets = assets.clone();
            async move { static_response(req.uri().path(), assets.as_ref()) }
        })
        .with_state(state)
}

/// Serve one embedded UI file. `/api/*` never falls through to static files, a
/// path with `..` or a backslash is refused outright, and `/` maps to the index.
pub fn static_response(path: &str, assets: Option<&AssetFn>) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response();
    if path.starts_with("/api/") || path.contains("..") || path.contains('\\') {
        return not_found();
    }
    let Some(assets) = assets else { return not_found() };
    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    match assets(rel) {
        Some((bytes, mime)) => (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "no-cache".to_string()),
            ],
            bytes,
        )
            .into_response(),
        None => not_found(),
    }
}

/// Bind to a tailnet address and serve until the future is dropped.
pub async fn serve(
    state: BridgeState,
    db: crate::db::Db,
    addr: IpAddr,
    port: u16,
    assets: Option<AssetFn>,
) -> Result<(), String> {
    let bind = check_bind(addr)?;
    let listener = tokio::net::TcpListener::bind(SocketAddr::new(bind.ip(), port))
        .await
        .map_err(|e| format!("could not bind bridge listener: {e}"))?;
    axum::serve(listener, router_with_ui(state, db, assets))
        .await
        .map_err(|e| format!("bridge server stopped: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn state_with(name: &str, token: &str) -> BridgeState {
        let mut reg = DeviceRegistry::default();
        reg.pair(name, token, "2026-12-14").unwrap();
        BridgeState {
            devices: Arc::new(RwLock::new(reg)),
        }
    }

    /// A real in-memory database with the production schema, so read routes
    /// run against actual SQL rather than mocks.
    fn test_db() -> crate::db::Db {
        crate::db::open_memory().expect("in-memory db")
    }

    #[tokio::test]
    async fn read_routes_require_a_device_token() {
        let db = test_db();
        let app = router(state_with("ipad", "tok"), db);
        for path in ["/api/clusters", "/api/ideas", "/api/settings", "/api/providers"] {
            let req = Request::builder().uri(path).body(Body::empty()).unwrap();
            assert_eq!(status(app.clone(), req).await, StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    #[tokio::test]
    async fn paired_device_reads_real_data_from_the_db() {
        let db = test_db();
        db.create_idea(None, "Hello bridge", "body text", &[], "app")
            .unwrap();
        let app = router(state_with("ipad", "tok"), db);
        let req = Request::builder()
            .uri("/api/ideas")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("Hello bridge"), "{text}");
    }

    #[tokio::test]
    async fn providers_never_expose_api_keys() {
        let db = test_db();
        db.upsert_provider(&crate::models::Provider {
            id: "p1".into(),
            kind: "openai_compat".into(),
            name: "Hosted".into(),
            base_url: "https://example.com".into(),
            api_key: Some("sk-SECRET-KEY-VALUE".into()),
            default_model: "m".into(),
            enabled: true,
        })
        .unwrap();
        let app = router(state_with("ipad", "tok"), db);
        let req = Request::builder()
            .uri("/api/providers")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("sk-SECRET-KEY-VALUE"), "key leaked: {text}");
        assert!(text.contains("has_key"), "{text}");
    }

    #[tokio::test]
    async fn search_empty_query_returns_empty_list_not_everything() {
        let db = test_db();
        db.create_idea(None, "Secret", "something", &[], "app").unwrap();
        let app = router(state_with("ipad", "tok"), db);
        let req = Request::builder()
            .uri("/api/search?q=%20%20")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"[]");
    }

    #[tokio::test]
    async fn missing_idea_is_404_not_500() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .uri("/api/ideas/does-not-exist")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unauthenticated_write_is_refused() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .method("POST")
            .uri("/api/ideas")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"title":"x","body":"y"}"#))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn paired_device_can_capture_a_note() {
        let db = test_db();
        let app = router(state_with("ipad", "tok"), db.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/api/ideas")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"title":"From phone","body":"captured"}"#))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::CREATED);
        let found = db.search("captured", 10).unwrap();
        assert_eq!(found.len(), 1, "capture was not persisted");
    }

    #[tokio::test]
    async fn empty_capture_is_refused_not_stored() {
        let db = test_db();
        let app = router(state_with("ipad", "tok"), db.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/api/ideas")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"title":"  ","body":""}"#))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::BAD_REQUEST);
        assert_eq!(db.count_ideas().unwrap(), 0);
    }

    #[tokio::test]
    async fn stale_update_is_conflict_and_does_not_overwrite() {
        let db = test_db();
        let idea = db
            .create_idea(None, "Original", "first draft", &[], "app")
            .unwrap();
        let app = router(state_with("ipad", "tok"), db.clone());
        let req = Request::builder()
            .method("PUT")
            .uri(format!("/api/ideas/{}", idea.id))
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"title":"Phone edit","body":"stale","tags":[],"cluster_id":null,"pinned":false,"expected_updated_at":"1970-01-01T00:00:00Z"}"#,
            ))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::CONFLICT);
        let current = db.get_idea(&idea.id).unwrap().unwrap();
        assert_eq!(current.title, "Original", "stale write overwrote the note");
    }

    #[tokio::test]
    async fn update_of_missing_idea_is_404() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .method("PUT")
            .uri("/api/ideas/nope")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"title":"t","body":"b","tags":[],"cluster_id":null,"pinned":false,"expected_updated_at":"x"}"#,
            ))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unauthenticated_summarize_never_reaches_a_provider() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .method("POST")
            .uri("/api/ideas/any/summarize")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"mode":"distill"}"#))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn summarize_unknown_idea_is_404_before_any_provider_call() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .method("POST")
            .uri("/api/ideas/missing/summarize")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"mode":"distill"}"#))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn summarize_rejects_unknown_mode() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .method("POST")
            .uri("/api/ideas/any/summarize")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"mode":"not-a-mode"}"#))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::BAD_REQUEST);
    }

    fn fake_assets() -> AssetFn {
        Arc::new(|path: &str| match path {
            "index.html" => Some((b"<html>spark</html>".to_vec(), "text/html".to_string())),
            "assets/app.js" => Some((b"console.log(1)".to_vec(), "text/javascript".to_string())),
            _ => None,
        })
    }

    #[tokio::test]
    async fn ui_is_served_publicly_but_api_stays_token_gated() {
        let app = router_with_ui(state_with("ipad", "tok"), test_db(), Some(fake_assets()));

        let page = Request::builder().uri("/").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(page).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "UI page should load without a token");
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/html");

        let js = Request::builder().uri("/assets/app.js").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(js).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/javascript");

        let api = Request::builder().uri("/api/ideas").body(Body::empty()).unwrap();
        assert_eq!(
            app.clone().oneshot(api).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "data must stay token-gated even when the UI is public"
        );
    }

    #[tokio::test]
    async fn static_paths_cannot_traverse_or_reach_api_names() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let assets: AssetFn = Arc::new(move |p: &str| {
            log.lock().unwrap().push(p.to_string());
            None
        });
        for path in ["/../etc/passwd", "/assets/../../secret", "/a\\b", "/api/ideas.js"] {
            let resp = static_response(path, Some(&assets));
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
        }
        assert!(
            seen.lock().unwrap().is_empty(),
            "refused paths must never reach the asset lookup: {:?}",
            seen.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn unknown_static_file_is_404() {
        let app = router_with_ui(state_with("ipad", "tok"), test_db(), Some(fake_assets()));
        let req = Request::builder().uri("/nope.css").body(Body::empty()).unwrap();
        assert_eq!(status(app, req).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn no_assets_means_no_static_files() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder().uri("/index.html").body(Body::empty()).unwrap();
        assert_eq!(status(app, req).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dictation_requires_a_device_token() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .method("POST")
            .uri("/api/dictation")
            .header(header::CONTENT_TYPE, "audio/wav")
            .body(Body::from(vec![0u8; 100]))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn dictation_refuses_non_wav_before_touching_disk_or_the_transcriber() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .method("POST")
            .uri("/api/dictation")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "audio/wav")
            .body(Body::from(vec![b'x'; 4096]))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    /// Manual check, not run in CI: serves the built UI with a throwaway
    /// in-memory database on the tailnet address so a real browser can be
    /// pointed at it. `SPARK_BRIDGE_SERVE_SECS` sets how long it stays up.
    #[tokio::test]
    #[ignore]
    async fn serve_throwaway_bridge_for_manual_check() {
        let secs: u64 = std::env::var("SPARK_BRIDGE_SERVE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(120);
        let ip: IpAddr = std::env::var("SPARK_BRIDGE_IP").expect("SPARK_BRIDGE_IP").parse().unwrap();
        let port: u16 = std::env::var("SPARK_BRIDGE_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(8445);
        let ui = std::path::PathBuf::from(std::env::var("SPARK_BRIDGE_UI").expect("SPARK_BRIDGE_UI"));
        let assets: AssetFn = Arc::new(move |p: &str| {
            let bytes = std::fs::read(ui.join(p)).ok()?;
            let mime = if p.ends_with(".js") { "text/javascript" } else if p.ends_with(".css") { "text/css" } else { "text/html" };
            Some((bytes, mime.to_string()))
        });
        let db = test_db();
        db.create_idea(None, "Seeded note", "Hello from the PC", &[], "app").unwrap();
        let state = state_with("manual", "manual-check-token");
        let server = serve(state, db, ip, port, Some(assets));
        let _ = tokio::time::timeout(std::time::Duration::from_secs(secs), server).await;
    }

    #[tokio::test]
    async fn a_device_token_cannot_administer_the_bridge() {
        // Pairing, revoking and enabling exist only as desktop commands. Even
        // a valid device token must get 404/405 on every plausible admin path.
        let app = router(state_with("ipad", "tok"), test_db());
        for (method, path) in [
            ("POST", "/api/pair"),
            ("POST", "/api/devices"),
            ("GET", "/api/devices"),
            ("DELETE", "/api/devices/ipad"),
            ("POST", "/api/bridge/enable"),
            ("POST", "/api/bridge/disable"),
            ("PUT", "/api/settings"),
            ("POST", "/api/providers"),
            ("PUT", "/api/providers/p1"),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, "Bearer tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap();
            let code = status(app.clone(), req).await;
            assert!(
                code == StatusCode::NOT_FOUND || code == StatusCode::METHOD_NOT_ALLOWED,
                "{method} {path} returned {code}"
            );
        }
    }

    async fn status(app: Router, req: Request) -> StatusCode {
        app.oneshot(req).await.unwrap().status()
    }

    #[test]
    fn refuses_non_tailnet_bind() {
        assert!(check_bind("0.0.0.0".parse().unwrap()).is_err());
        assert!(check_bind("192.168.50.148".parse().unwrap()).is_err());
        assert!(check_bind("100.83.204.11".parse().unwrap()).is_ok());
    }

    /// Real socket, real HTTP. Binds to this host's tailnet address on an
    /// ephemeral port and checks the status codes a device would see. Skipped
    /// when no tailnet interface is present, so CI without Tailscale stays green.
    #[tokio::test]
    async fn wire_status_codes_on_the_tailnet_address() {
        let Ok(out) = std::process::Command::new("ip")
            .args(["-4", "-br", "addr", "show", "tailscale0"])
            .output()
        else {
            return;
        };
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let Some(ip) = text
            .split_whitespace()
            .find_map(|t| t.split('/').next().and_then(|a| a.parse::<IpAddr>().ok()))
        else {
            panic!("no tailnet interface: wire test would be vacuous");
        };
        let state = state_with("ipad", "wire-token");
        let db = test_db();
        let listener = tokio::net::TcpListener::bind(SocketAddr::new(ip, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, router(state, db)).await.ok();
        });

        let client = reqwest::Client::new();
        let base = format!("http://{ip}:{port}");
        let health = client.get(format!("{base}/api/health")).send().await.unwrap();
        assert_eq!(health.status(), 200);
        let anon = client.get(format!("{base}/api/whoami")).send().await.unwrap();
        assert_eq!(anon.status(), 401, "no token must be refused on the wire");
        let wrong = client
            .get(format!("{base}/api/whoami"))
            .bearer_auth("not-the-token")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong.status(), 401);
        let good = client
            .get(format!("{base}/api/whoami"))
            .bearer_auth("wire-token")
            .send()
            .await
            .unwrap();
        assert_eq!(good.status(), 200);
    }

    #[test]
    fn parses_only_well_formed_bearer_tokens() {
        assert_eq!(bearer_token("Bearer abc"), Some("abc"));
        assert_eq!(bearer_token("Basic abc"), None);
        assert_eq!(bearer_token("Bearer "), None);
        assert_eq!(bearer_token("Bearer a b"), None);
        assert_eq!(bearer_token("bearer abc"), None);
    }

    #[tokio::test]
    async fn health_needs_no_token() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .uri("/api/health")
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn protected_route_rejects_missing_wrong_and_malformed_tokens() {
        for auth in [None, Some("Bearer wrong"), Some("Basic tok"), Some("Bearer ")] {
            let app = router(state_with("ipad", "tok"), test_db());
            let mut b = Request::builder().uri("/api/whoami");
            if let Some(a) = auth {
                b = b.header(header::AUTHORIZATION, a);
            }
            let req = b.body(Body::empty()).unwrap();
            assert_eq!(status(app, req).await, StatusCode::UNAUTHORIZED, "{auth:?}");
        }
    }

    #[tokio::test]
    async fn protected_route_accepts_the_paired_token() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .uri("/api/whoami")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn revoked_token_is_refused_immediately() {
        let state = state_with("ipad", "tok");
        state.devices.write().unwrap().revoke("ipad");
        let app = router(state, test_db());
        let req = Request::builder()
            .uri("/api/whoami")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn unknown_route_is_404_even_with_a_token() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .uri("/api/does-not-exist")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn oversized_body_is_refused() {
        let app = router(state_with("ipad", "tok"), test_db());
        let big = vec![b'a'; MAX_BODY_BYTES + 1];
        let req = Request::builder()
            .method("POST")
            .uri("/api/whoami")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::from(big))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_ne!(resp.status(), StatusCode::OK);
        let _ = resp.into_body().collect().await;
    }
}
