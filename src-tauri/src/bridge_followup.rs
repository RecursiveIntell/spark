//! Follow-up questions over the Tailscale web bridge.
//!
//! Same preparation, request and storage as the desktop command (all in
//! `followup`), streamed as SSE with the desktop's event names. Exactly one
//! terminal event (`spark://followup-done` or `spark://followup-error`) is sent
//! per run before the stream closes.

use crate::db::Db;
use crate::followup::{self, PrepareError};
use crate::llm;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub struct FollowUpRuns(pub Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>);

#[derive(Deserialize)]
pub struct AskBody {
    pub question: String,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub run_id: Option<String>,
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn event(name: &str, data: serde_json::Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

async fn list(State((db, _)): State<(Db, FollowUpRuns)>, Path(id): Path<String>) -> Response {
    match db.list_followups(&id) {
        Ok(v) => Json(v).into_response(),
        Err(e) => {
            eprintln!("spark-bridge: list_followups: {e}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

async fn clear(State((db, _)): State<(Db, FollowUpRuns)>, Path(id): Path<String>) -> Response {
    match db.clear_followups(&id) {
        Ok(n) => Json(json!({ "removed": n })).into_response(),
        Err(e) => {
            eprintln!("spark-bridge: clear_followups: {e}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

async fn ask(
    State((db, runs)): State<(Db, FollowUpRuns)>,
    Path(idea_id): Path<String>,
    Json(body): Json<AskBody>,
) -> Response {
    let prepared = match followup::prepare(&db, &idea_id, &body.question, body.provider_id, body.model) {
        Ok(p) => p,
        Err(PrepareError::BadRequest(m)) => return error_response(StatusCode::BAD_REQUEST, &m),
        Err(PrepareError::NotFound(m)) => return error_response(StatusCode::NOT_FOUND, &m),
        Err(PrepareError::Conflict(m)) => return error_response(StatusCode::CONFLICT, &m),
        Err(PrepareError::Internal(m)) => {
            eprintln!("spark-bridge: followup: {m}");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };
    let run_id = body
        .run_id
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let cancel_flag = Arc::new(AtomicBool::new(false));
    {
        let Ok(mut m) = runs.0.lock() else {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "run registry unavailable");
        };
        if m.contains_key(&run_id) {
            return error_response(StatusCode::CONFLICT, "follow-up run already active");
        }
        if m.len() >= followup::MAX_BRIDGE_RUNS {
            return error_response(StatusCode::TOO_MANY_REQUESTS, "too many follow-up runs in progress");
        }
        m.insert(run_id.clone(), cancel_flag.clone());
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let rid = run_id.clone();
    tokio::spawn(async move {
        let error = |message: &str| event("spark://followup-error", json!({ "run_id": rid, "message": message }));
        let terminal = async {
            let model = match prepared.model.clone() {
                Some(m) => m,
                None => match llm::list_models(&prepared.provider).await.map(|v| v.into_iter().next()) {
                    Ok(Some(m)) => m.id,
                    Ok(None) => return error("no model available — install one in Ollama or set a model"),
                    Err(err) => return error(&err.to_string()),
                },
            };
            let req = prepared.request(model.clone());
            let started = std::time::Instant::now();
            let tx_tokens = tx.clone();
            let token_rid = rid.clone();
            let flag = cancel_flag.clone();
            let result = llm::chat(
                &prepared.provider,
                &req,
                move |delta| {
                    let _ = tx_tokens.send(event("spark://followup-token", json!({ "run_id": token_rid, "delta": delta })));
                },
                || flag.load(Ordering::Relaxed),
            )
            .await;
            if cancel_flag.load(Ordering::Relaxed) {
                return error("cancelled");
            }
            match result {
                Ok(out) => {
                    let latency = started.elapsed().as_millis() as i64;
                    match followup::finish(&db, &prepared, model, out, latency) {
                        Ok(turn) => event("spark://followup-done", json!({ "run_id": rid, "turn": turn })),
                        Err(message) => error(&message),
                    }
                }
                Err(llm::LlmError::Cancelled) => error("cancelled"),
                Err(err) => error(&err.to_string()),
            }
        }
        .await;
        if let Ok(mut m) = runs.0.lock() {
            m.remove(&rid);
        }
        let _ = tx.send(terminal);
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (Ok::<_, Infallible>(event), rx))
    });
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

async fn cancel(State((_db, runs)): State<(Db, FollowUpRuns)>, Path(run_id): Path<String>) -> Response {
    match runs.0.lock().ok().and_then(|m| m.get(&run_id).cloned()) {
        Some(flag) => {
            flag.store(true, Ordering::Relaxed);
            StatusCode::NO_CONTENT.into_response()
        }
        None => error_response(StatusCode::NOT_FOUND, "no such run"),
    }
}

pub fn followup_routes() -> Router<(Db, FollowUpRuns)> {
    Router::new()
        .route("/api/ideas/{id}/followups", get(list).delete(clear))
        .route("/api/ideas/{id}/followups/ask", post(ask))
        .route("/api/followups/{run_id}/cancel", post(cancel))
}
