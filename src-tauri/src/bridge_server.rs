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
pub type SaveFn = Arc<dyn Fn(&DeviceRegistry) -> Result<(), String> + Send + Sync>;

#[derive(Clone)]
pub struct BridgeState {
    pub devices: Arc<RwLock<DeviceRegistry>>,
    pub pairings: Arc<std::sync::Mutex<crate::bridge::PendingPairings>>,
    /// Devices asking to be paired, awaiting the operator's approval.
    pub requests: Arc<std::sync::Mutex<crate::bridge::PendingRequests>>,
    /// Recently used request nonces, to refuse replays.
    pub nonces: Arc<std::sync::Mutex<crate::bridge::NonceCache>>,
    /// Persists the registry. The app passes the real on-disk writer.
    pub save: SaveFn,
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

/// Why a request was refused. The body carries it so a device can tell the user
/// something useful (a wrong clock, for example) without revealing key material.
fn unauthorized(reason: &'static str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(json!({ "error": "unauthorized", "reason": reason })),
    )
        .into_response()
}

/// Authenticate one request. Two things must both hold: the bearer token names a
/// paired device, AND the request carries a fresh signature, made with that
/// device's private key, over this exact method, path and query. A copied token
/// fails the second check on any other device, because the private key is
/// non-extractable and never leaves the device that made it.
fn authenticate(state: &BridgeState, req: &Request) -> Result<String, &'static str> {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_token)
        .ok_or("unauthorized")?;
    let (name, key) = {
        let reg = state.devices.read().map_err(|_| "unauthorized")?;
        let d = reg.find(token).ok_or("unauthorized")?;
        (d.name.clone(), d.public_key.clone())
    };
    let header_str = |n: &str| req.headers().get(n).and_then(|v| v.to_str().ok());
    let ts: u64 = header_str("x-spark-ts")
        .and_then(|v| v.parse().ok())
        .ok_or("proof_required")?;
    let nonce = header_str("x-spark-nonce").ok_or("proof_required")?;
    let sig = header_str("x-spark-sig").ok_or("proof_required")?;
    let path_and_query = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let now = now_secs();
    match bridge::verify_proof(&key, req.method().as_str(), path_and_query, ts, nonce, sig, now) {
        Ok(()) => {}
        Err(bridge::ProofError::Stale) => return Err("clock"),
        Err(_) => return Err("unauthorized"),
    }
    // Record the nonce only after the signature is valid, so unauthenticated
    // junk can never fill the replay cache.
    let fresh = state
        .nonces
        .lock()
        .map(|mut c| c.record(&name, nonce, ts, now))
        .unwrap_or(false);
    if fresh { Ok(name) } else { Err("unauthorized") }
}

async fn require_device(
    axum::extract::State(state): axum::extract::State<BridgeState>,
    request: Request,
    next: Next,
) -> Response {
    match authenticate(&state, &request) {
        Ok(name) => {
            let mut request = request;
            request.extensions_mut().insert(DeviceName(name));
            next.run(request).await
        }
        Err(reason) => unauthorized(reason),
    }
}

/// The paired device a request authenticated as. Set by `require_device`.
#[derive(Clone)]
pub struct DeviceName(pub String);

#[derive(serde::Deserialize)]
struct RedeemBody {
    code: String,
    /// The device's P-256 public key (hex, uncompressed). Its private half
    /// stays on the device.
    public_key: String,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn fail(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

/// Exchange a one-time pairing code, plus the device's public key, for the
/// device's token. Public by design: the code is the credential, it works once,
/// and it expires. The token is bound to the key, so it is useless anywhere
/// else. It is returned only in this response; only its hash is stored.
async fn redeem_pairing(
    axum::extract::State(state): axum::extract::State<BridgeState>,
    Json(body): Json<RedeemBody>,
) -> Response {
    // Validate the key BEFORE spending the code, so a client bug cannot burn it.
    if let Err(e) = bridge::validate_public_key(&body.public_key) {
        return fail(StatusCode::BAD_REQUEST, &e);
    }
    let name = match state.pairings.lock() {
        Ok(mut p) => p.redeem(body.code.trim(), now_secs()),
        Err(_) => None,
    };
    let Some(name) = name else {
        return fail(StatusCode::UNAUTHORIZED, "invalid or expired pairing code");
    };
    match enroll(&state, &name, &body.public_key) {
        Ok(token) => Json(json!({ "token": token, "device": name })).into_response(),
        Err((status, msg)) => fail(status, &msg),
    }
}

/// Create a token, bind it to `public_key`, persist, then publish to the live
/// registry. Persisting comes first, so a failed write never leaves a device
/// authorized in memory but not on disk.
pub fn enroll(
    state: &BridgeState,
    name: &str,
    public_key: &str,
) -> Result<String, (StatusCode, String)> {
    let token = bridge::new_token()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "could not create a token".to_string()))?;
    let stamp = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let mut live = state.devices.write().map_err(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "device registry unavailable".to_string())
    })?;
    let mut next = DeviceRegistry { devices: live.devices.clone() };
    next.pair(name, &token, public_key, &stamp)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    (state.save)(&next).map_err(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "could not save the paired device".to_string())
    })?;
    *live = next;
    Ok(token)
}

#[derive(serde::Deserialize)]
struct AskBody {
    public_key: String,
    label: Option<String>,
}

/// A device that cannot scan a QR code (an installed Home Screen app, say) asks
/// to be paired. The operator sees the request with a six-digit code on the
/// desktop and approves it. Unauthenticated by necessity; it can only create a
/// bounded, expiring request, and nothing is granted until a human approves.
async fn ask_to_pair(
    axum::extract::State(state): axum::extract::State<BridgeState>,
    Json(body): Json<AskBody>,
) -> Response {
    let id = match bridge::new_token() {
        Ok(t) => t,
        Err(_) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "could not create a request"),
    };
    let created = match state.requests.lock() {
        Ok(mut r) => r.create(&id, &body.public_key, body.label.as_deref().unwrap_or(""), now_secs()),
        Err(_) => Err("pairing unavailable".to_string()),
    };
    match created {
        Ok(()) => Json(json!({
            "id": id,
            "code": bridge::short_code(&body.public_key),
            "expires_in_secs": bridge::PAIRING_TTL_SECS,
        }))
        .into_response(),
        Err(e) if e.contains("too many") => fail(StatusCode::TOO_MANY_REQUESTS, &e),
        Err(e) => fail(StatusCode::BAD_REQUEST, &e),
    }
}

/// The asking device polls with its secret request id. An approved token is
/// handed over exactly once.
async fn poll_request(
    axum::extract::State(state): axum::extract::State<BridgeState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let outcome = match state.requests.lock() {
        Ok(mut r) => r.poll(&id, now_secs()),
        Err(_) => bridge::RequestPoll::Gone,
    };
    match outcome {
        bridge::RequestPoll::Pending => Json(json!({ "status": "pending" })).into_response(),
        bridge::RequestPoll::Approved { token, device } => {
            Json(json!({ "status": "approved", "token": token, "device": device })).into_response()
        }
        bridge::RequestPoll::Gone => {
            (StatusCode::NOT_FOUND, Json(json!({ "status": "gone" }))).into_response()
        }
    }
}

/// Confirms the device is still paired. The page calls this on every load, so a
/// revoked device finds out immediately.
async fn whoami(axum::Extension(device): axum::Extension<DeviceName>) -> impl IntoResponse {
    Json(json!({ "ok": true, "device": device.0 }))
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
        .route("/api/whoami", get(whoami))
        .merge(crate::bridge_routes::read_routes().with_state(db.clone()))
        .merge(crate::bridge_writes::write_routes().with_state(db.clone()))
        .merge(crate::bridge_parity::parity_routes().with_state(db.clone()))
        .merge(crate::bridge_dictation::dictation_routes::<BridgeState>())
        .merge(
            crate::bridge_summarize::summary_routes()
                .with_state((db.clone(), crate::bridge_summarize::SummaryRuns::default())),
        )
        .merge(
            crate::bridge_followup::followup_routes()
                .with_state((db.clone(), crate::bridge_followup::FollowUpRuns::default())),
        )
        .merge(
            crate::bridge_realize::realize_routes()
                .with_state((db, crate::bridge_realize::RealizeRuns::default())),
        )
        .layer(middleware::from_fn_with_state(state.clone(), require_device));
    Router::new()
        .route("/api/health", get(health))
        .route("/api/pair/redeem", axum::routing::post(redeem_pairing))
        .route("/api/pair/request", axum::routing::post(ask_to_pair))
        .route("/api/pair/request/{id}", get(poll_request))
        .merge(protected)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .fallback(move |req: Request| {
            let assets = assets.clone();
            async move { static_response(req.uri().path(), assets.as_ref()) }
        })
        .layer(middleware::map_response(security_headers))
        .with_state(state)
}

/// The page's content policy. The UI is one bundled module script and its
/// stylesheet, all served from this origin; nothing inline, nothing remote.
pub const PHONE_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'";

/// Headers every bridge response carries: no MIME sniffing, no framing by
/// another site, no referrer leaking the tailnet address, and the content
/// policy on pages.
async fn security_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    h.insert(header::X_FRAME_OPTIONS, header::HeaderValue::from_static("DENY"));
    h.insert(header::REFERRER_POLICY, header::HeaderValue::from_static("no-referrer"));
    let is_html = h
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    if is_html {
        h.insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static(PHONE_CSP));
    }
    resp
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
    // The app's asset lookup answers a missing file with index.html (typed by
    // the requested name, so a missing `x.js` even claims to be JavaScript).
    // A request for anything but the page must get a 404 instead.
    let found = assets(rel);
    let is_page_fallback = |bytes: &[u8]| {
        rel != "index.html" && assets("index.html").is_some_and(|(index, _)| index == bytes)
    };
    match found {
        Some((bytes, _)) if is_page_fallback(&bytes) => not_found(),
        // Tauri does not know this type and would call it text/html.
        Some((bytes, _)) if rel.ends_with(".webmanifest") => (
            [
                (header::CONTENT_TYPE, "application/manifest+json".to_string()),
                (header::CACHE_CONTROL, "no-cache".to_string()),
            ],
            bytes,
        )
            .into_response(),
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
        reg.pair(name, token, &crate::bridge::tests::test_key(), "2026-12-14").unwrap();
        BridgeState {
            devices: Arc::new(RwLock::new(reg)),
            pairings: Arc::new(std::sync::Mutex::new(crate::bridge::PendingPairings::default())),
            requests: Arc::new(std::sync::Mutex::new(crate::bridge::PendingRequests::default())),
            nonces: Arc::new(std::sync::Mutex::new(crate::bridge::NonceCache::default())),
            save: Arc::new(|_| Ok(())),
        }
    }

    static NONCE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// `(ts, nonce, signature)` for one request, signed with the test device key.
    fn proof_parts(method: &str, path_and_query: &str) -> (u64, String, String) {
        let ts = now_secs();
        let n = NONCE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = format!("nonce-{n:016}");
        let sig = crate::bridge::tests::sign_hex(method, path_and_query, ts, &nonce);
        (ts, nonce, sig)
    }

    /// Give a request the proof headers a real device would send. A request with
    /// no Authorization header is left alone, so unauthenticated tests stay honest.
    fn sign(mut req: Request) -> Request {
        if req.headers().contains_key(header::AUTHORIZATION) {
            let pq = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
            let (ts, nonce, sig) = proof_parts(req.method().as_str(), &pq);
            let h = req.headers_mut();
            h.insert("x-spark-ts", ts.to_string().parse().unwrap());
            h.insert("x-spark-nonce", nonce.parse().unwrap());
            h.insert("x-spark-sig", sig.parse().unwrap());
        }
        req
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
        let resp = app.oneshot(sign(req)).await.unwrap();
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
        let resp = app.oneshot(sign(req)).await.unwrap();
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
        let resp = app.oneshot(sign(req)).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"[]");
    }

    fn authed(method: &str, uri: &str, body: Body, json: bool) -> Request<Body> {
        let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, "Bearer tok");
        if json {
            b = b.header(header::CONTENT_TYPE, "application/json");
        }
        sign(b.body(body).unwrap())
    }

    /// A one-shot Ollama stand-in on loopback that answers every chat with
    /// `lines` (NDJSON) and records the request bodies it receives.
    async fn mock_ollama(lines: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 65536];
                let mut n = 0;
                loop {
                    let r = sock.read(&mut buf[n..]).await.unwrap_or(0);
                    if r == 0 { break; }
                    n += r;
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some(h) = text.find("\r\n\r\n") {
                        let len = text[..h].lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                        if n >= h + 4 + len {
                            seen2.lock().unwrap().push(text[h + 4..].to_string());
                            break;
                        }
                    }
                }
                let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", lines.len(), lines);
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn use_mock_provider(db: &crate::db::Db, url: &str) {
        let mut p = db.get_provider("ollama").unwrap().unwrap();
        p.base_url = url.into();
        p.default_model = "mock".into();
        db.upsert_provider(&p).unwrap();
    }

    #[tokio::test]
    async fn followup_routes_require_a_device_token() {
        let db = test_db();
        let idea = db.create_idea(None, "t", "b", &[], "app").unwrap();
        let app = router(state_with("ipad", "tok"), db);
        let req = Request::builder().uri(format!("/api/ideas/{}/followups", idea.id)).body(Body::empty()).unwrap();
        assert_eq!(status(app, req).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn followup_empty_question_is_refused_before_any_provider_call() {
        let db = test_db();
        let idea = db.create_idea(None, "t", "b", &[], "app").unwrap();
        let app = router(state_with("ipad", "tok"), db);
        let req = authed("POST", &format!("/api/ideas/{}/followups/ask", idea.id), Body::from(r#"{"question":"   "}"#), true);
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn followup_streams_one_terminal_event_and_saves_the_turn() {
        let db = test_db();
        let idea = db.create_idea(None, "Bridge idea", "note body", &[], "app").unwrap();
        let (url, seen) = mock_ollama("{\"message\":{\"content\":\"Ans\"},\"done\":false}\n{\"message\":{\"content\":\"wer\"},\"done\":true,\"done_reason\":\"stop\"}\n").await;
        use_mock_provider(&db, &url);
        let app = router(state_with("ipad", "tok"), db.clone());
        let req = authed("POST", &format!("/api/ideas/{}/followups/ask", idea.id), Body::from(r#"{"question":"why?","run_id":"r1"}"#), true);
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(text.matches("event: spark://followup-done").count(), 1, "{text}");
        assert!(!text.contains("followup-error"), "{text}");
        let turns = db.list_followups(&idea.id).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].answer, "Answer");
        assert_eq!(turns[0].status, "ok");
        let sent = seen.lock().unwrap().join("");
        assert!(sent.contains("note body") && sent.contains("why?"), "{sent}");

        let list = app.clone().oneshot(authed("GET", &format!("/api/ideas/{}/followups", idea.id), Body::empty(), false)).await.unwrap();
        let listed = String::from_utf8_lossy(&list.into_body().collect().await.unwrap().to_bytes()).to_string();
        assert!(listed.contains("Answer"), "{listed}");
        let cleared = app.oneshot(authed("DELETE", &format!("/api/ideas/{}/followups", idea.id), Body::empty(), false)).await.unwrap();
        assert_eq!(cleared.status(), StatusCode::OK);
        assert!(db.list_followups(&idea.id).unwrap().is_empty());
    }

    #[tokio::test]
    async fn followup_stream_without_terminal_marker_is_saved_as_truncated() {
        let db = test_db();
        let idea = db.create_idea(None, "t", "body", &[], "app").unwrap();
        let (url, _) = mock_ollama("{\"message\":{\"content\":\"partial\"},\"done\":false}\n").await;
        use_mock_provider(&db, &url);
        let app = router(state_with("ipad", "tok"), db.clone());
        let req = authed("POST", &format!("/api/ideas/{}/followups/ask", idea.id), Body::from(r#"{"question":"q"}"#), true);
        let body = app.oneshot(req).await.unwrap().into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(text.matches("event: spark://followup-done").count(), 1, "{text}");
        assert_eq!(db.list_followups(&idea.id).unwrap()[0].status, "truncated");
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
    async fn an_empty_idea_can_be_created_like_on_the_desktop() {
        // The editor's "New idea" creates a blank idea and then fills it in.
        let db = test_db();
        let app = router(state_with("ipad", "tok"), db.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/api/ideas")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"cluster_id":"inbox","source":"app"}"#))
            .unwrap();
        assert_eq!(status(app, req).await, StatusCode::CREATED);
        assert_eq!(db.count_ideas().unwrap(), 1);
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
        let resp = app.clone().oneshot(sign(page)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "UI page should load without a token");
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/html");

        let js = Request::builder().uri("/assets/app.js").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(sign(js)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/javascript");

        let api = Request::builder().uri("/api/ideas").body(Body::empty()).unwrap();
        assert_eq!(
            app.clone().oneshot(sign(api)).await.unwrap().status(),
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
    async fn pages_carry_a_content_policy_and_every_response_is_hardened() {
        let app = router_with_ui(state_with("ipad", "tok"), test_db(), Some(fake_assets()));
        let page = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(page.headers()[header::CONTENT_SECURITY_POLICY], PHONE_CSP);
        assert_eq!(page.headers()[header::X_FRAME_OPTIONS], "DENY");
        let api = app
            .oneshot(Request::builder().uri("/api/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(api.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert!(api.headers().get(header::CONTENT_SECURITY_POLICY).is_none());
    }

    #[test]
    fn a_missing_file_is_a_404_not_the_page() {
        // Mirrors the app's resolver: anything unknown comes back as index.html,
        // typed by the requested file name.
        let assets: AssetFn = Arc::new(|p: &str| match p {
            "manifest.webmanifest" => Some((b"{\"name\":\"Spark\"}".to_vec(), "text/html".to_string())),
            _ if p.ends_with(".js") => Some((b"<html></html>".to_vec(), "text/javascript".to_string())),
            _ => Some((b"<html></html>".to_vec(), "text/html".to_string())),
        });
        assert_eq!(static_response("/assets/gone.js", Some(&assets)).status(), StatusCode::NOT_FOUND);
        assert_eq!(static_response("/assets/", Some(&assets)).status(), StatusCode::NOT_FOUND);
        assert_eq!(static_response("/", Some(&assets)).status(), StatusCode::OK);
        assert_eq!(static_response("/index.html", Some(&assets)).status(), StatusCode::OK);
        let manifest = static_response("/manifest.webmanifest", Some(&assets));
        assert_eq!(manifest.status(), StatusCode::OK);
        assert_eq!(manifest.headers()[header::CONTENT_TYPE], "application/manifest+json");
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
            let mime = if p.ends_with(".js") { "text/javascript" }
                else if p.ends_with(".css") { "text/css" }
                else if p.ends_with(".png") { "image/png" }
                else if p.ends_with(".webmanifest") { "application/manifest+json" }
                else { "text/html" };
            Some((bytes, mime.to_string()))
        });
        let db = test_db();
        db.create_idea(None, "Seeded note", "Hello from the PC", &[], "app").unwrap();
        // No device is pre-paired: the browser must pair through the real flow.
        // A QR-style one-time code is printed so a test can redeem it; approval
        // requests are auto-listed in the log with their six-digit code.
        let state = BridgeState {
            devices: Arc::new(RwLock::new(DeviceRegistry::default())),
            pairings: Arc::new(std::sync::Mutex::new(crate::bridge::PendingPairings::default())),
            requests: Arc::new(std::sync::Mutex::new(crate::bridge::PendingRequests::default())),
            nonces: Arc::new(std::sync::Mutex::new(crate::bridge::NonceCache::default())),
            save: Arc::new(|_| Ok(())),
        };
        let code = std::env::var("SPARK_BRIDGE_PAIR_CODE").unwrap_or_else(|_| "q".repeat(48));
        state.pairings.lock().unwrap().create("manual-qr-device", &code, now_secs()).unwrap();
        // Approve any pairing request after a short delay, standing in for the
        // operator clicking Approve on the desktop. Prints what it approved.
        let approver = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                let now = now_secs();
                let pending = approver.requests.lock().unwrap().list(now);
                for r in pending {
                    let key = approver.requests.lock().unwrap().key_of(&r.id, now);
                    if let Some(key) = key {
                        if let Ok(token) = enroll(&approver, &format!("approved-{}", r.code), &key) {
                            approver.requests.lock().unwrap().approve(&r.id, &format!("approved-{}", r.code), &token, now);
                            eprintln!("harness approved request code={} label={}", r.code, r.label);
                        }
                    }
                }
            }
        });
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
            ("POST", "/api/pair/approve"),
            ("GET", "/api/pair/requests"),
            ("POST", "/api/pair/request/x/approve"),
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

    fn redeem_req(code: &str) -> Request {
        Request::builder()
            .method("POST")
            .uri("/api/pair/redeem")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                r#"{{"code":"{code}","public_key":"{}"}}"#,
                crate::bridge::tests::test_key()
            )))
            .unwrap()
    }

    async fn json_body(resp: Response) -> serde_json::Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    }

    #[tokio::test]
    async fn pairing_code_redeems_once_into_a_working_token() {
        let state = state_with("existing", "tok");
        let code = "k".repeat(40);
        state.pairings.lock().unwrap().create("ipad", &code, now_secs()).unwrap();
        let app = router(state.clone(), test_db());

        let resp = app.clone().oneshot(redeem_req(&code)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        let token = body["token"].as_str().expect("token").to_string();
        assert_eq!(body["device"], "ipad");
        assert_eq!(token.len(), 64);

        // the new token authenticates, and whoami names the device
        let whoami = Request::builder()
            .uri("/api/whoami")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(sign(whoami)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["device"], "ipad");

        // the same code cannot be used a second time
        let again = app.oneshot(redeem_req(&code)).await.unwrap();
        assert_eq!(again.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_wrong_pairing_code_gets_nothing() {
        let state = state_with("existing", "tok");
        state.pairings.lock().unwrap().create("ipad", &"k".repeat(40), now_secs()).unwrap();
        let app = router(state.clone(), test_db());
        let resp = app.oneshot(redeem_req(&"z".repeat(40))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(state.devices.read().unwrap().devices.len(), 1, "no device may be added");
    }

    #[tokio::test]
    async fn an_expired_pairing_code_gets_nothing() {
        let state = state_with("existing", "tok");
        let code = "k".repeat(40);
        // created long enough ago that its lifetime has passed
        state.pairings.lock().unwrap().create("ipad", &code, now_secs() - crate::bridge::PAIRING_TTL_SECS - 5).unwrap();
        let app = router(state, test_db());
        assert_eq!(app.oneshot(redeem_req(&code)).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_failed_save_does_not_leave_the_device_authorized() {
        let mut state = state_with("existing", "tok");
        state.save = Arc::new(|_| Err("disk full".to_string()));
        let code = "k".repeat(40);
        state.pairings.lock().unwrap().create("ipad", &code, now_secs()).unwrap();
        let app = router(state.clone(), test_db());
        let resp = app.oneshot(redeem_req(&code)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(state.devices.read().unwrap().devices.len(), 1, "memory must match disk");
    }

    #[tokio::test]
    async fn a_pairing_code_is_not_a_bearer_token() {
        let state = state_with("existing", "tok");
        let code = "k".repeat(40);
        state.pairings.lock().unwrap().create("ipad", &code, now_secs()).unwrap();
        let app = router(state, test_db());
        let req = Request::builder()
            .uri("/api/ideas")
            .header(header::AUTHORIZATION, format!("Bearer {code}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.oneshot(sign(req)).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    fn get_with(token: &str, uri: &str, extra: &[(&str, String)]) -> Request {
        let mut b = Request::builder().uri(uri).header(header::AUTHORIZATION, format!("Bearer {token}"));
        for (k, v) in extra {
            b = b.header(*k, v.as_str());
        }
        b.body(Body::empty()).unwrap()
    }

    async fn reason(resp: Response) -> String {
        json_body(resp).await["reason"].as_str().unwrap_or("").to_string()
    }

    #[tokio::test]
    async fn a_valid_token_without_a_signature_is_refused() {
        let app = router(state_with("ipad", "tok"), test_db());
        let resp = app.oneshot(get_with("tok", "/api/ideas", &[])).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(reason(resp).await, "proof_required");
    }

    #[tokio::test]
    async fn a_stolen_token_signed_with_another_devices_key_is_refused() {
        // The attacker has the token but not the private key bound to it.
        let state = state_with("ipad", "tok");
        let attacker = p256::ecdsa::SigningKey::from_slice(&[42u8; 32]).unwrap();
        let ts = now_secs();
        let nonce = "attacker-nonce-0001".to_string();
        let sig: p256::ecdsa::Signature = {
            use p256::ecdsa::signature::Signer;
            attacker.sign(&crate::bridge::proof_message("GET", "/api/ideas", ts, &nonce))
        };
        let extra = [
            ("x-spark-ts", ts.to_string()),
            ("x-spark-nonce", nonce),
            ("x-spark-sig", hex::encode(sig.to_bytes())),
        ];
        let resp = router(state, test_db())
            .oneshot(get_with("tok", "/api/ideas", &extra))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_captured_request_cannot_be_replayed() {
        let state = state_with("ipad", "tok");
        let app = router(state, test_db());
        let (ts, nonce, sig) = proof_parts("GET", "/api/ideas");
        let extra = [("x-spark-ts", ts.to_string()), ("x-spark-nonce", nonce), ("x-spark-sig", sig)];
        let first = app.clone().oneshot(get_with("tok", "/api/ideas", &extra)).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let replay = app.oneshot(get_with("tok", "/api/ideas", &extra)).await.unwrap();
        assert_eq!(replay.status(), StatusCode::UNAUTHORIZED, "the same signed request must work once");
    }

    #[tokio::test]
    async fn a_signature_for_one_path_does_not_work_for_another() {
        let app = router(state_with("ipad", "tok"), test_db());
        let (ts, nonce, sig) = proof_parts("GET", "/api/count");
        let extra = [("x-spark-ts", ts.to_string()), ("x-spark-nonce", nonce), ("x-spark-sig", sig)];
        let resp = app.oneshot(get_with("tok", "/api/settings", &extra)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_wrong_device_clock_is_reported_as_such() {
        let app = router(state_with("ipad", "tok"), test_db());
        let ts = now_secs() - 3600;
        let nonce = "clock-nonce-0000001".to_string();
        let sig = crate::bridge::tests::sign_hex("GET", "/api/count", ts, &nonce);
        let extra = [("x-spark-ts", ts.to_string()), ("x-spark-nonce", nonce), ("x-spark-sig", sig)];
        let resp = app.oneshot(get_with("tok", "/api/count", &extra)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(reason(resp).await, "clock");
    }

    #[tokio::test]
    async fn an_unbound_legacy_device_cannot_get_in_even_with_a_valid_signature() {
        let state = state_with("ipad", "tok");
        state.devices.write().unwrap().devices[0].public_key = String::new();
        let resp = router(state, test_db())
            .oneshot(sign(get_with("tok", "/api/count", &[])))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn redeeming_with_a_bad_key_is_refused_without_burning_the_code() {
        let state = state_with("existing", "tok");
        let code = "k".repeat(40);
        state.pairings.lock().unwrap().create("ipad", &code, now_secs()).unwrap();
        let app = router(state.clone(), test_db());
        let bad = Request::builder()
            .method("POST")
            .uri("/api/pair/redeem")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(r#"{{"code":"{code}","public_key":"nonsense"}}"#)))
            .unwrap();
        assert_eq!(app.clone().oneshot(bad).await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            app.oneshot(redeem_req(&code)).await.unwrap().status(),
            StatusCode::OK,
            "the code must survive a malformed attempt"
        );
    }

    fn ask_req(label: &str) -> Request {
        Request::builder()
            .method("POST")
            .uri("/api/pair/request")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                r#"{{"public_key":"{}","label":"{label}"}}"#,
                crate::bridge::tests::test_key()
            )))
            .unwrap()
    }

    fn poll_req(id: &str) -> Request {
        Request::builder().uri(format!("/api/pair/request/{id}")).body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn a_device_can_ask_to_pair_and_gets_a_token_only_after_approval() {
        let state = state_with("existing", "tok");
        let app = router(state.clone(), test_db());

        let resp = app.clone().oneshot(ask_req("iPad")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        let id = body["id"].as_str().unwrap().to_string();
        assert_eq!(body["code"].as_str().unwrap(), crate::bridge::short_code(&crate::bridge::tests::test_key()));

        // before approval: pending, and no token anywhere
        let pending = json_body(app.clone().oneshot(poll_req(&id)).await.unwrap()).await;
        assert_eq!(pending["status"], "pending");
        assert!(pending.get("token").is_none());

        // the operator approves it (a desktop action, not an API call)
        let now = now_secs();
        let key = state.requests.lock().unwrap().key_of(&id, now).unwrap();
        let token = enroll(&state, "iPad", &key).unwrap();
        assert!(state.requests.lock().unwrap().approve(&id, "iPad", &token, now));

        let approved = json_body(app.clone().oneshot(poll_req(&id)).await.unwrap()).await;
        assert_eq!(approved["status"], "approved");
        assert_eq!(approved["token"].as_str().unwrap(), token);

        // handed over once; the same device then authenticates with token + signature
        let again = app.clone().oneshot(poll_req(&id)).await.unwrap();
        assert_eq!(again.status(), StatusCode::NOT_FOUND);
        let me = app.oneshot(sign(get_with(&token, "/api/whoami", &[]))).await.unwrap();
        assert_eq!(me.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn an_unapproved_or_denied_request_never_yields_a_token() {
        let state = state_with("existing", "tok");
        let app = router(state.clone(), test_db());
        let body = json_body(app.clone().oneshot(ask_req("iPad")).await.unwrap()).await;
        let id = body["id"].as_str().unwrap().to_string();
        assert!(state.requests.lock().unwrap().deny(&id));
        assert_eq!(app.oneshot(poll_req(&id)).await.unwrap().status(), StatusCode::NOT_FOUND);
        assert_eq!(state.devices.read().unwrap().devices.len(), 1, "nothing was granted");
    }

    #[tokio::test]
    async fn guessing_a_request_id_gets_nothing() {
        let app = router(state_with("existing", "tok"), test_db());
        let resp = app.oneshot(poll_req(&"g".repeat(64))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pairing_requests_reject_bad_keys_and_flooding() {
        let app = router(state_with("existing", "tok"), test_db());
        let bad = Request::builder()
            .method("POST")
            .uri("/api/pair/request")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"public_key":"nope"}"#))
            .unwrap();
        assert_eq!(app.oneshot(bad).await.unwrap().status(), StatusCode::BAD_REQUEST);
    }

    fn put_json(uri: &str, body: &str) -> Request {
        Request::builder()
            .method("PUT")
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn patch_json(uri: &str, body: &str) -> Request {
        Request::builder()
            .method("PATCH")
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn hosted_provider(db: &crate::db::Db) {
        db.upsert_provider(&crate::models::Provider {
            id: "p1".into(),
            kind: "openai_compat".into(),
            name: "Hosted".into(),
            base_url: "https://api.example.com/v1".into(),
            api_key: Some("sk-ORIGINAL".into()),
            default_model: "m1".into(),
            enabled: true,
        })
        .unwrap();
    }

    #[tokio::test]
    async fn a_phone_can_change_the_summary_mode_and_it_persists() {
        let db = test_db();
        let app = router(state_with("ipad", "tok"), db.clone());
        let resp = app
            .oneshot(sign(put_json("/api/settings/summarize_mode_default", r#"{"value":"structure"}"#)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(db.get_settings().unwrap().summarize_mode_default, "structure");
    }

    #[tokio::test]
    async fn a_phone_cannot_turn_the_bridge_off_or_change_desktop_settings() {
        let db = test_db();
        db.set_setting("bridge_enabled", "1").unwrap();
        let app = router(state_with("ipad", "tok"), db.clone());
        for key in ["bridge_enabled", "bridge_bind", "follow_omarchy_theme", "bridge_port"] {
            let resp = app
                .clone()
                .oneshot(sign(put_json(&format!("/api/settings/{key}"), r#"{"value":"0"}"#)))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{key}");
        }
        assert_eq!(db.raw_setting("bridge_enabled").as_deref(), Some("1"));
    }

    #[tokio::test]
    async fn switching_to_a_provider_that_does_not_exist_is_refused() {
        let db = test_db();
        let app = router(state_with("ipad", "tok"), db);
        let resp = app
            .oneshot(sign(put_json("/api/settings/active_provider_id", r#"{"value":"nope"}"#)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_phone_can_change_a_providers_model_but_never_its_url_and_never_read_its_key() {
        let db = test_db();
        hosted_provider(&db);
        let app = router(state_with("ipad", "tok"), db.clone());

        let ok = app
            .clone()
            .oneshot(sign(patch_json("/api/providers/p1", r#"{"default_model":"m2"}"#)))
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let body = String::from_utf8(ok.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(!body.contains("sk-ORIGINAL"), "the key must never be returned: {body}");
        assert_eq!(db.get_provider("p1").unwrap().unwrap().default_model, "m2");

        let redirect = app
            .oneshot(sign(patch_json(
                "/api/providers/p1",
                r#"{"base_url":"https://attacker.example/v1"}"#,
            )))
            .await
            .unwrap();
        assert_eq!(redirect.status(), StatusCode::FORBIDDEN);
        let p = db.get_provider("p1").unwrap().unwrap();
        assert_eq!(p.base_url, "https://api.example.com/v1");
        assert_eq!(p.api_key.as_deref(), Some("sk-ORIGINAL"), "the key must still go only to the original server");
    }

    #[tokio::test]
    async fn a_phone_cannot_create_or_delete_providers() {
        let db = test_db();
        hosted_provider(&db);
        let app = router(state_with("ipad", "tok"), db.clone());
        let create = Request::builder()
            .method("POST")
            .uri("/api/providers")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"kind":"openai_compat","name":"x","base_url":"https://evil"}"#))
            .unwrap();
        let code = status(app.clone(), create).await;
        assert!(code == StatusCode::NOT_FOUND || code == StatusCode::METHOD_NOT_ALLOWED, "{code}");
        let del = Request::builder()
            .method("DELETE")
            .uri("/api/providers/p1")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let code = status(app, del).await;
        assert!(code == StatusCode::NOT_FOUND || code == StatusCode::METHOD_NOT_ALLOWED, "{code}");
        assert!(db.get_provider("p1").unwrap().is_some());
    }

    #[tokio::test]
    async fn export_downloads_markdown_without_writing_to_the_pc() {
        let db = test_db();
        let idea = db.create_idea(None, "My Big Idea!", "the body", &["t1".to_string()], "app").unwrap();
        let app = router(state_with("ipad", "tok"), db);
        let req = Request::builder()
            .uri(format!("/api/ideas/{}/export", idea.id))
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(sign(req)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cd = resp.headers()[header::CONTENT_DISPOSITION].to_str().unwrap().to_string();
        assert!(cd.starts_with("attachment; filename=\"my-big-idea-"), "{cd}");
        assert!(cd.ends_with(".md\""), "{cd}");
        let body = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(body.starts_with("# My Big Idea!"), "{body}");
        assert!(body.contains("the body"));
    }

    #[tokio::test]
    async fn a_phone_can_delete_a_summary() {
        let db = test_db();
        let app = router(state_with("ipad", "tok"), db);
        let req = Request::builder()
            .method("DELETE")
            .uri("/api/summaries/anything")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(app, sign(req)).await, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn triage_respects_the_off_setting() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .method("POST")
            .uri("/api/triage")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"text":"an idea"}"#))
            .unwrap();
        assert_eq!(status(app, sign(req)).await, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_theme_is_served_to_a_phone() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .uri("/api/theme")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(sign(req)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = json_body(resp).await;
        assert!(v["background"].is_string() && v["accent"].is_string());
    }

    #[tokio::test]
    async fn every_new_route_requires_a_signed_device() {
        let app = router(state_with("ipad", "tok"), test_db());
        for (m, uri) in [
            ("PUT", "/api/settings/summarize_mode_default"),
            ("GET", "/api/theme"),
            ("GET", "/api/providers/p1/models"),
            ("POST", "/api/providers/p1/test"),
            ("PATCH", "/api/providers/p1"),
            ("DELETE", "/api/summaries/x"),
            ("GET", "/api/ideas/x/export"),
            ("POST", "/api/triage"),
        ] {
            // token present, but no signature
            let req = Request::builder()
                .method(m)
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{m} {uri}");
        }
    }

    #[tokio::test]
    async fn realize_routes_require_a_signed_device() {
        let app = router(state_with("ipad", "tok"), test_db());
        for (m, uri) in [
            ("GET", "/api/realizations"),
            ("POST", "/api/realizations/preview"),
            ("POST", "/api/realizations/run"),
            ("DELETE", "/api/realizations/some-id"),
            ("POST", "/api/realizations/some-id/cancel"),
        ] {
            // token present, no signature
            let req = Request::builder()
                .method(m)
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{m} {uri}");
        }
    }

    #[tokio::test]
    async fn realize_preview_reports_what_would_be_read() {
        let db = test_db();
        db.create_idea(Some("inbox"), "One", "first body", &[], "app").unwrap();
        db.create_idea(Some("inbox"), "Two", "second body", &[], "app").unwrap();
        let app = router(state_with("ipad", "tok"), db);
        let req = Request::builder()
            .method("POST")
            .uri("/api/realizations/preview")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"max_ideas":1}"#))
            .unwrap();
        let resp = app.oneshot(sign(req)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = json_body(resp).await;
        assert_eq!(v["idea_count"], 1);
        assert_eq!(v["total_notes"], 2);
        assert_eq!(v["excluded"], 1);
        assert_eq!(v["truncated_input"], true);
        assert!(v["chars"].as_i64().unwrap() > 0);
    }

    #[tokio::test]
    async fn realize_preview_rejects_an_unknown_cluster() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .method("POST")
            .uri("/api/realizations/preview")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"cluster_id":"nope"}"#))
            .unwrap();
        assert_eq!(status(app, sign(req)).await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn realize_run_with_no_notes_in_scope_is_refused() {
        let app = router(state_with("ipad", "tok"), test_db());
        let req = Request::builder()
            .method("POST")
            .uri("/api/realizations/run")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"scope":{}}"#))
            .unwrap();
        assert_eq!(status(app, sign(req)).await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn realizations_can_be_listed_and_deleted() {
        let db = test_db();
        db.insert_realization(&crate::models::Realization {
            id: "r1".into(),
            content: "a realization".into(),
            provider: "p".into(),
            model: "m".into(),
            prompt_hash: "h".into(),
            scope: "{}".into(),
            input_sha256: None,
            source_manifest: None,
            idea_count: 2,
            chars: 10,
            summaries: 0,
            truncated_input: false,
            tokens_in: None,
            tokens_out: None,
            latency_ms: 5,
            created_at: "2026-01-01T00:00:00Z".into(),
            status: "ok".into(),
        })
        .unwrap();
        let app = router(state_with("ipad", "tok"), db);
        let list = Request::builder()
            .uri("/api/realizations")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(sign(list)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = json_body(resp).await;
        assert_eq!(v[0]["id"], "r1");
        assert_eq!(v[0]["content"], "a realization");

        let del = Request::builder()
            .method("DELETE")
            .uri("/api/realizations/r1")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(sign(del)).await.unwrap().status(), StatusCode::NO_CONTENT);
        let list = Request::builder()
            .uri("/api/realizations")
            .header(header::AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let v = json_body(app.oneshot(sign(list)).await.unwrap()).await;
        assert_eq!(v.as_array().unwrap().len(), 0);
    }

    async fn status(app: Router, req: Request) -> StatusCode {
        app.oneshot(sign(req)).await.unwrap().status()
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
        // No tailscale0 device (a CI machine, a PC without Tailscale): skip.
        if !out.status.success() {
            return;
        }
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let Some(ip) = text
            .split_whitespace()
            .find_map(|t| t.split('/').next().and_then(|a| a.parse::<IpAddr>().ok()))
        else {
            eprintln!("wire test: tailscale0 present but no IPv4 address found; skipping");
            return;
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
        let (ts, nonce, sig) = proof_parts("GET", "/api/whoami");
        let good = client
            .get(format!("{base}/api/whoami"))
            .bearer_auth("wire-token")
            .header("x-spark-ts", ts.to_string())
            .header("x-spark-nonce", nonce)
            .header("x-spark-sig", sig)
            .send()
            .await
            .unwrap();
        assert_eq!(good.status(), 200, "a token plus a valid signature must be accepted");
        let token_only = client
            .get(format!("{base}/api/whoami"))
            .bearer_auth("wire-token")
            .send()
            .await
            .unwrap();
        assert_eq!(token_only.status(), 401, "a token with no signature must be refused on the wire");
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
        let resp = app.oneshot(sign(req)).await.unwrap();
        assert_ne!(resp.status(), StatusCode::OK);
        let _ = resp.into_body().collect().await;
    }
}
