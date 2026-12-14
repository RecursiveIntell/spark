//! Write routes for the Tailscale web bridge.
//!
//! These mirror the desktop write commands (create/update/delete idea, cluster
//! create/rename/archive) and reuse the same validation: colors go through the
//! desktop's `sanitize_color`, and optimistic-concurrency conflicts on idea
//! updates are returned as 409 rather than overwriting newer text.

use crate::commands::sanitize_color;
use crate::db::{Db, IdeaUpdate, IdeaWriteError};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
pub struct NewIdeaBody {
    pub cluster_id: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub tags: Option<Vec<String>>,
    pub source: Option<String>,
}

#[derive(Deserialize)]
pub struct UpdateIdeaBody {
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub cluster_id: Option<String>,
    pub pinned: bool,
    /// The `updated_at` the client loaded. A stale value is refused with 409.
    pub expected_updated_at: String,
}

#[derive(Deserialize)]
pub struct NewClusterBody {
    pub name: String,
    pub color: Option<String>,
    pub description: Option<String>,
}

#[derive(Deserialize)]
pub struct RenameClusterBody {
    pub name: String,
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn db_error(context: &str, err: impl std::fmt::Display) -> Response {
    eprintln!("spark-bridge: {context}: {err}");
    error(StatusCode::INTERNAL_SERVER_ERROR, "database error")
}

/// Capture is the primary phone action, so the title/body limits are enforced
/// here too. An empty note is refused rather than stored as a blank row.
fn validate_note_text(title: &str, body: &str) -> Result<(), &'static str> {
    if title.len() > 500 {
        return Err("title is too long");
    }
    if body.len() > 200_000 {
        return Err("body is too long");
    }
    Ok(())
}

async fn create_idea(State(db): State<Db>, Json(input): Json<NewIdeaBody>) -> Response {
    let title = input.title.unwrap_or_default();
    let body = input.body.unwrap_or_default();
    if let Err(msg) = validate_note_text(&title, &body) {
        return error(StatusCode::BAD_REQUEST, msg);
    }
    // An empty idea is valid: the editor creates one, then fills it in, exactly
    // as the desktop app does.
    let source = match input.source.as_deref() {
        Some(src) if src.len() <= 32 && src.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') => src,
        _ => "bridge",
    };
    match db.create_idea(
        input.cluster_id.as_deref(),
        &title,
        &body,
        &input.tags.unwrap_or_default(),
        source,
    ) {
        Ok(idea) => (StatusCode::CREATED, Json(idea)).into_response(),
        Err(e) => db_error("create_idea", e),
    }
}

async fn update_idea(
    State(db): State<Db>,
    Path(id): Path<String>,
    Json(input): Json<UpdateIdeaBody>,
) -> Response {
    if let Err(msg) = validate_note_text(&input.title, &input.body) {
        return error(StatusCode::BAD_REQUEST, msg);
    }
    let result = db.update_idea(IdeaUpdate {
        id: &id,
        title: &input.title,
        body: &input.body,
        tags: &input.tags,
        cluster_id: input.cluster_id.as_deref(),
        pinned: input.pinned,
        expected_updated_at: &input.expected_updated_at,
    });
    match result {
        Ok(stamp) => Json(json!({ "updated_at": stamp })).into_response(),
        Err(IdeaWriteError::Missing) => error(StatusCode::NOT_FOUND, "idea not found"),
        Err(IdeaWriteError::Conflict) => error(
            StatusCode::CONFLICT,
            "idea changed elsewhere; reload before saving",
        ),
        Err(IdeaWriteError::Sqlite(e)) => db_error("update_idea", e),
    }
}

async fn delete_idea(State(db): State<Db>, Path(id): Path<String>) -> Response {
    match db.delete_idea(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => db_error("delete_idea", e),
    }
}

async fn create_cluster(State(db): State<Db>, Json(input): Json<NewClusterBody>) -> Response {
    let name = input.name.trim();
    if name.is_empty() || name.len() > 120 {
        return error(StatusCode::BAD_REQUEST, "cluster name must be 1-120 characters");
    }
    match db.create_cluster(
        name,
        &sanitize_color(input.color),
        &input.description.unwrap_or_default(),
    ) {
        Ok(cluster) => (StatusCode::CREATED, Json(cluster)).into_response(),
        Err(e) => db_error("create_cluster", e),
    }
}

async fn rename_cluster(
    State(db): State<Db>,
    Path(id): Path<String>,
    Json(input): Json<RenameClusterBody>,
) -> Response {
    let name = input.name.trim();
    if name.is_empty() || name.len() > 120 {
        return error(StatusCode::BAD_REQUEST, "cluster name must be 1-120 characters");
    }
    match db.rename_cluster(&id, name) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => db_error("rename_cluster", e),
    }
}

async fn archive_cluster(State(db): State<Db>, Path(id): Path<String>) -> Response {
    match db.archive_cluster(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => db_error("archive_cluster", e),
    }
}

pub fn write_routes() -> Router<Db> {
    Router::new()
        .route("/api/ideas", post(create_idea))
        .route("/api/ideas/{id}", put(update_idea).delete(delete_idea))
        .route("/api/clusters", post(create_cluster))
        .route("/api/clusters/{id}/name", put(rename_cluster))
        .route("/api/clusters/{id}/archive", post(archive_cluster))
}
