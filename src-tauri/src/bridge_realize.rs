//! Realizations over the Tailscale web bridge.
//!
//! Mirrors the desktop `realize` command: same scope, same input builder, same
//! prompt, same truncation rule, and the same `realization` row in the same
//! database. Streams Server-Sent Events with the desktop's event names
//! (`spark://realize-token`, `spark://realize-done`, `spark://realize-error`)
//! so the browser UI handles both transports with one code path.

use crate::db::Db;
use crate::llm::{self, ChatRequest};
use crate::models::{RealizeDone, RealizeScope};
use crate::realize::{self, Generation};
use crate::prompts;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{delete, get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Cancel flags for in-flight realization runs, keyed by run id. Separate from
/// the summary runs so the two streams never collide.
#[derive(Clone, Default)]
pub struct RealizeRuns(pub Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>);

#[derive(Deserialize)]
pub struct RealizeBody {
    #[serde(default)]
    pub scope: RealizeScope,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    /// Client-chosen id so the UI can match stream events to its request.
    pub run_id: Option<String>,
}

#[derive(Serialize)]
struct TokenEvent<'a> {
    run_id: &'a str,
    delta: &'a str,
}

#[derive(Serialize)]
struct ErrorEvent<'a> {
    run_id: &'a str,
    message: &'a str,
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

async fn list(State((db, _runs)): State<(Db, RealizeRuns)>) -> Response {
    match db.list_realizations() {
        Ok(items) => Json(items).into_response(),
        Err(e) => {
            eprintln!("spark-bridge: list_realizations: {e}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

async fn remove(State((db, _runs)): State<(Db, RealizeRuns)>, Path(id): Path<String>) -> Response {
    match db.delete_realization(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            eprintln!("spark-bridge: delete_realization: {e}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

async fn preview(
    State((db, _runs)): State<(Db, RealizeRuns)>,
    Json(scope): Json<RealizeScope>,
) -> Response {
    match realize::build_input(&db, &scope) {
        Ok(input) => Json(input.preview()).into_response(),
        Err(e) => error_response(StatusCode::BAD_REQUEST, &e),
    }
}

async fn run(
    State((db, runs)): State<(Db, RealizeRuns)>,
    Json(body): Json<RealizeBody>,
) -> Response {
    let settings = match db.get_settings() {
        Ok(s) => s,
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "database error"),
    };
    let provider_id = body
        .provider_id
        .clone()
        .unwrap_or_else(|| settings.active_provider_id.clone());
    let provider = match db.get_provider(&provider_id) {
        Ok(Some(p)) if p.enabled => p,
        Ok(Some(_)) => return error_response(StatusCode::CONFLICT, "provider is disabled"),
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "provider not found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "database error"),
    };
    let built = match realize::build_input(&db, &body.scope) {
        Ok(i) => i,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, &e),
    };
    if built.idea_count == 0 {
        return error_response(StatusCode::BAD_REQUEST, "no notes to read in that scope");
    }
    let Some(model) = crate::bridge_summarize::choose_model(body.model.clone(), &provider, &settings) else {
        return error_response(StatusCode::BAD_REQUEST, "no model selected");
    };

    let run_id = body
        .run_id
        .clone()
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let cancel_flag = Arc::new(AtomicBool::new(false));
    {
        let Ok(mut m) = runs.0.lock() else {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "run registry unavailable");
        };
        if m.contains_key(&run_id) {
            return error_response(StatusCode::CONFLICT, "notebook run already active");
        }
        if m.len() >= crate::bridge_summarize::MAX_CONCURRENT_RUNS {
            return error_response(StatusCode::TOO_MANY_REQUESTS, "too many notebook runs in progress");
        }
        m.insert(run_id.clone(), cancel_flag.clone());
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let scope = body.scope.clone();
    let req = ChatRequest {
        system: prompts::notebook_prompt(scope.question.is_some()),
        history: Vec::new(),
        user: realize::request_text(&built, &scope),
        model: model.clone(),
        temperature: 0.4,
    };
    let runs_for_task = runs.clone();
    let run_for_task = run_id.clone();
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let tx_tokens = tx.clone();
        let rid = run_for_task.clone();
        let flag = cancel_flag.clone();
        let result = llm::chat(
            &provider,
            &req,
            move |delta| {
                let data = serde_json::to_string(&TokenEvent { run_id: &rid, delta }).unwrap_or_default();
                let _ = tx_tokens.send(Event::default().event("spark://realize-token").data(data));
            },
            || flag.load(Ordering::Relaxed),
        )
        .await;
        match result {
            Ok(out) if !cancel_flag.load(Ordering::Relaxed) => {
                if out.content.trim().is_empty() {
                    let data = serde_json::to_string(&ErrorEvent {
                        run_id: &run_for_task,
                        message: "Model returned no realizations; nothing was saved",
                    })
                    .unwrap_or_default();
                    let _ = tx.send(Event::default().event("spark://realize-error").data(data));
                } else {
                    let latency = started.elapsed().as_millis() as i64;
                    let realization = realize::build_realization(
                        &provider,
                        model,
                        &scope,
                        &built,
                        Generation {
                            content: out.content,
                            tokens_in: out.tokens_in,
                            tokens_out: out.tokens_out,
                            latency_ms: latency,
                            truncated: out.truncated,
                        },
                    );
                    match db.insert_realization(&realization) {
                        Ok(()) => {
                            let done = RealizeDone { run_id: run_for_task.clone(), realization };
                            let data = serde_json::to_string(&done).unwrap_or_default();
                            let _ = tx.send(Event::default().event("spark://realize-done").data(data));
                        }
                        Err(_) => {
                            let data = serde_json::to_string(&ErrorEvent {
                                run_id: &run_for_task,
                                message: "could not save realization",
                            })
                            .unwrap_or_default();
                            let _ = tx.send(Event::default().event("spark://realize-error").data(data));
                        }
                    }
                }
            }
            Ok(_) => {
                let data = serde_json::to_string(&ErrorEvent { run_id: &run_for_task, message: "cancelled" })
                    .unwrap_or_default();
                let _ = tx.send(Event::default().event("spark://realize-error").data(data));
            }
            Err(err) => {
                let data = serde_json::to_string(&ErrorEvent {
                    run_id: &run_for_task,
                    message: &err.to_string(),
                })
                .unwrap_or_default();
                let _ = tx.send(Event::default().event("spark://realize-error").data(data));
            }
        }
        if let Ok(mut m) = runs_for_task.0.lock() {
            m.remove(&run_for_task);
        }
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (Ok::<_, Infallible>(event), rx))
    });
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

async fn cancel(
    State((_db, runs)): State<(Db, RealizeRuns)>,
    Path(run_id): Path<String>,
) -> Response {
    let flag = runs.0.lock().ok().and_then(|m| m.get(&run_id).cloned());
    match flag {
        Some(flag) => {
            flag.store(true, Ordering::Relaxed);
            StatusCode::NO_CONTENT.into_response()
        }
        None => error_response(StatusCode::NOT_FOUND, "no such run"),
    }
}

pub fn realize_routes() -> Router<(Db, RealizeRuns)> {
    Router::new()
        .route("/api/realizations", get(list))
        .route("/api/realizations/preview", post(preview))
        .route("/api/realizations/run", post(run))
        .route("/api/realizations/{id}", delete(remove))
        .route("/api/realizations/{run_id}/cancel", post(cancel))
}
