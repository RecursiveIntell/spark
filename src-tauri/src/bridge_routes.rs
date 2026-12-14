//! Read routes for the Tailscale web bridge.
//!
//! Every handler here is read-only and goes through the same `Db` the desktop
//! app uses, so there is one database and one writer. API keys are never
//! returned: provider views are built with the key stripped out.

use crate::db::Db;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
pub struct ListQuery {
    pub cluster_id: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Deserialize)]
pub struct SearchQuery {
    pub q: String,
    pub limit: Option<i64>,
}

/// Turn a database failure into a 500 without leaking SQL text to the client.
fn db_error(context: &str, err: impl std::fmt::Display) -> Response {
    eprintln!("spark-bridge: {context}: {err}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "database error" })),
    )
        .into_response()
}

async fn list_clusters(State(db): State<Db>) -> Response {
    match db.list_clusters() {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error("list_clusters", e),
    }
}

async fn list_ideas(State(db): State<Db>, Query(q): Query<ListQuery>) -> Response {
    let limit = q.limit.unwrap_or(200).clamp(1, 500);
    match db.list_ideas(q.cluster_id.as_deref(), limit) {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error("list_ideas", e),
    }
}

async fn get_idea(State(db): State<Db>, Path(id): Path<String>) -> Response {
    match db.get_idea(&id) {
        Ok(Some(idea)) => Json(idea).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response(),
        Err(e) => db_error("get_idea", e),
    }
}

async fn list_summaries(State(db): State<Db>, Path(id): Path<String>) -> Response {
    match db.list_summaries(&id) {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error("list_summaries", e),
    }
}

async fn search(State(db): State<Db>, Query(q): Query<SearchQuery>) -> Response {
    let query = q.q.trim();
    if query.is_empty() {
        return Json(Vec::<serde_json::Value>::new()).into_response();
    }
    let limit = q.limit.unwrap_or(30).clamp(1, 100);
    match db.search(query, limit) {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error("search", e),
    }
}

async fn count_ideas(State(db): State<Db>) -> Response {
    match db.count_ideas() {
        Ok(n) => Json(json!({ "count": n })).into_response(),
        Err(e) => db_error("count_ideas", e),
    }
}

async fn get_settings(State(db): State<Db>) -> Response {
    match db.get_settings() {
        Ok(s) => Json(s).into_response(),
        Err(e) => db_error("get_settings", e),
    }
}

/// Provider list with API keys removed. Reuses the desktop's `ProviderView`
/// conversion, which is the single owner of key stripping.
async fn list_providers(State(db): State<Db>) -> Response {
    match db.list_providers() {
        Ok(providers) => {
            let views: Vec<crate::models::ProviderView> =
                providers.into_iter().map(Into::into).collect();
            Json(views).into_response()
        }
        Err(e) => db_error("list_providers", e),
    }
}

/// Mode list mirrors the desktop command; prompts are not exposed.
async fn list_modes() -> Response {
    Json(crate::commands::list_modes()).into_response()
}

pub fn read_routes() -> Router<Db> {
    Router::new()
        .route("/api/clusters", get(list_clusters))
        .route("/api/ideas", get(list_ideas))
        .route("/api/ideas/{id}", get(get_idea))
        .route("/api/ideas/{id}/summaries", get(list_summaries))
        .route("/api/search", get(search))
        .route("/api/count", get(count_ideas))
        .route("/api/settings", get(get_settings))
        .route("/api/providers", get(list_providers))
        .route("/api/modes", get(list_modes))
}
